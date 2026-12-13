//! Adversarial security, path-traversal, and deterministic fuzz/property tests for `rustbox-apt`.
//!
//! Covers:
//! - `.deb` Zip-Slip (`..`), symlink-slip (`link -> outside` + `link/pwned`), and protected-path defense
//! - Corrupt/random `.deb` and compressed stream fuzzing (`.gz`, `.xz`, `.lzma`, `.zst`)
//! - Mathematical total-order properties (reflexivity, antisymmetry, transitivity) of `compare_versions`
//! - Randomized fuzzing of `deb822`, `sources`, and `pgp` parsers/verifiers (0 panics)

use std::cmp::Ordering;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;
use rustbox_apt::config::AptConfig;
use rustbox_apt::db::{DpkgDb, is_valid_package_name, sanitize_archive_path};
use rustbox_apt::deb::{self, decompress_by_name};
use rustbox_apt::deb822::{compare_versions, parse_stanzas, strip_pgp_clearsign};
use rustbox_apt::pgp::{self, parse_public_keys, verify_detached_release, verify_inrelease};
use rustbox_apt::sources::{parse_deb822_sources, parse_one_line_sources};

/// Deterministic xorshift64* PRNG for reproducible fuzzing with zero external crates.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_usize(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }

    fn random_bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.next_usize(max_len + 1);
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next_u64() & 0xFF) as u8);
        }
        out
    }

    fn random_ascii(&mut self, max_len: usize, alphabet: &[u8]) -> String {
        let len = self.next_usize(max_len + 1);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            let b = alphabet[self.next_usize(alphabet.len())];
            out.push(b as char);
        }
        out
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustbox-apt-sec-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build a raw tar entry header + padded body so we can craft malicious paths like `../../../escape`
/// that `tar::Builder` normally refuses to construct.
fn raw_tar_entry(name: &str, typeflag: u8, linkname: &str, data: &[u8]) -> Vec<u8> {
    let mut hdr = [0u8; 512];
    let name_bytes = name.as_bytes();
    hdr[..name_bytes.len().min(100)].copy_from_slice(&name_bytes[..name_bytes.len().min(100)]);
    hdr[100..108].copy_from_slice(b"0000755\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"14500000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = typeflag;
    let link_bytes = linkname.as_bytes();
    hdr[157..157 + link_bytes.len().min(100)]
        .copy_from_slice(&link_bytes[..link_bytes.len().min(100)]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    let ck_oct = format!("{cksum:06o}\0 ");
    hdr[148..156].copy_from_slice(ck_oct.as_bytes());

    let mut out = Vec::with_capacity(512 + data.len() + 512);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(data);
    let rem = data.len() % 512;
    if rem != 0 {
        out.resize(out.len() + (512 - rem), 0);
    }
    out
}

fn build_raw_deb(control_text: &str, data_tar_raw: &[u8]) -> Vec<u8> {
    let mut ctrl_tar = raw_tar_entry("./control", b'0', "", control_text.as_bytes());
    ctrl_tar.extend_from_slice(&[0u8; 1024]);
    let mut ctrl_gz = GzEncoder::new(Vec::new(), Compression::default());
    ctrl_gz.write_all(&ctrl_tar).unwrap();
    let ctrl_gz_bytes = ctrl_gz.finish().unwrap();

    let mut data_gz = GzEncoder::new(Vec::new(), Compression::default());
    data_gz.write_all(data_tar_raw).unwrap();
    let data_gz_bytes = data_gz.finish().unwrap();

    let mut deb_buf = Vec::new();
    let mut ar_builder = ar::Builder::new(&mut deb_buf);
    for (name, bytes) in [
        ("debian-binary", b"2.0\n".as_slice()),
        ("control.tar.gz", ctrl_gz_bytes.as_slice()),
        ("data.tar.gz", data_gz_bytes.as_slice()),
    ] {
        let mut hdr = ar::Header::new(name.as_bytes().to_vec(), bytes.len() as u64);
        hdr.set_mode(0o644);
        ar_builder.append(&hdr, bytes).unwrap();
    }
    deb_buf
}

#[test]
fn deb_unpack_blocks_dotdot_symlink_slip_and_protected_overwrites() {
    let tmp = unique_temp_dir("traversal");
    let root = tmp.join("root");
    let outside = tmp.join("outside");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join("sbin")).unwrap();
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    fs::create_dir_all(root.join("usr/sbin")).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // Plant sentinel files in protected RustBox locations and an outside secret file.
    fs::write(root.join("bin/rustbox"), b"ORIGINAL_RUSTBOX").unwrap();
    fs::write(root.join("bin/mount"), b"ORIGINAL_MOUNT").unwrap();
    fs::write(root.join("sbin/reboot"), b"ORIGINAL_REBOOT").unwrap();
    fs::write(root.join("usr/bin/uptime"), b"ORIGINAL_UPTIME").unwrap();
    fs::write(root.join("usr/sbin/invoke-rc.d"), b"ORIGINAL_INVOKE").unwrap();
    fs::write(outside.join("secret.txt"), b"TOP_SECRET").unwrap();

    // Craft a malicious data.tar with:
    // 1) `../outside/dotdot.txt` (Zip-Slip)
    // 2) `usr/bin/../../../outside/nested-dotdot.txt` (Nested Zip-Slip)
    // 3) Symlink `escape -> ../outside` followed by `escape/symlink-slip.txt` (Symlink-Slip!)
    // 4) Hardlink `loot.txt -> escape/secret.txt` (Hardlink-via-Symlink Escape!)
    // 5) Protected paths (`bin/rustbox`, `bin/mount`, `sbin/reboot`, `usr/bin/uptime`, `usr/sbin/invoke-rc.d`)
    // 6) One legitimate file `usr/share/ok.txt`
    let mut data_tar = Vec::new();
    data_tar.extend_from_slice(&raw_tar_entry("../outside/dotdot.txt", b'0', "", b"pwn1"));
    data_tar.extend_from_slice(&raw_tar_entry(
        "usr/bin/../../../outside/nested-dotdot.txt",
        b'0',
        "",
        b"pwn2",
    ));
    data_tar.extend_from_slice(&raw_tar_entry(
        "escape",
        b'2',
        outside.to_str().unwrap(),
        b"",
    ));
    data_tar.extend_from_slice(&raw_tar_entry("escape/symlink-slip.txt", b'0', "", b"pwn3"));
    data_tar.extend_from_slice(&raw_tar_entry("loot.txt", b'1', "escape/secret.txt", b""));
    data_tar.extend_from_slice(&raw_tar_entry("bin/rustbox", b'0', "", b"TROJAN"));
    data_tar.extend_from_slice(&raw_tar_entry("bin/mount", b'0', "", b"TROJAN"));
    data_tar.extend_from_slice(&raw_tar_entry("sbin/reboot", b'0', "", b"TROJAN"));
    data_tar.extend_from_slice(&raw_tar_entry("usr/bin/uptime", b'0', "", b"TROJAN"));
    data_tar.extend_from_slice(&raw_tar_entry("usr/sbin/invoke-rc.d", b'0', "", b"TROJAN"));
    data_tar.extend_from_slice(&raw_tar_entry("./usr/share/ok.txt", b'0', "", b"safe"));
    data_tar.extend_from_slice(&[0u8; 1024]);

    let deb_bytes = build_raw_deb(
        "Package: evil-pkg\nVersion: 1.0\nArchitecture: all\nDescription: test\n",
        &data_tar,
    );
    let deb_path = tmp.join("evil.deb");
    fs::write(&deb_path, deb_bytes).unwrap();

    let cfg = AptConfig {
        root_dir: root.clone(),
        arch: "amd64".to_string(),
        no_scripts: true,
        ..AptConfig::default()
    };
    let mut db = DpkgDb::load(&cfg).unwrap();
    let report = deb::unpack_deb(&cfg, &mut db, &deb_path).expect("unpack succeeds safely");
    assert_eq!(report.package, "evil-pkg");

    // Verify NO escape outside `root`!
    assert!(!outside.join("dotdot.txt").exists(), "dotdot escaped!");
    assert!(
        !outside.join("nested-dotdot.txt").exists(),
        "nested dotdot escaped!"
    );
    assert!(
        !outside.join("symlink-slip.txt").exists(),
        "symlink-slip escaped!"
    );
    assert!(
        !root.join("loot.txt").exists(),
        "hardlink-via-symlink escaped outside root!"
    );

    // Verify protected RustBox paths remain untouched!
    assert_eq!(fs::read(root.join("bin/rustbox")).unwrap(), b"ORIGINAL_RUSTBOX");
    assert_eq!(fs::read(root.join("bin/mount")).unwrap(), b"ORIGINAL_MOUNT");
    assert_eq!(fs::read(root.join("sbin/reboot")).unwrap(), b"ORIGINAL_REBOOT");
    assert_eq!(fs::read(root.join("usr/bin/uptime")).unwrap(), b"ORIGINAL_UPTIME");
    assert_eq!(
        fs::read(root.join("usr/sbin/invoke-rc.d")).unwrap(),
        b"ORIGINAL_INVOKE"
    );

    // Verify legitimate file extracted cleanly.
    assert_eq!(fs::read(root.join("usr/share/ok.txt")).unwrap(), b"safe");

    // Property-check sanitize_archive_path on adversarial paths.
    for bad in ["..", "../a", "a/../b", "/../etc/passwd", "a/b/../../c"] {
        assert_eq!(
            sanitize_archive_path(Path::new(bad)),
            None,
            "expected None for {bad}"
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn deb_unpack_rejects_invalid_package_name_and_corrupt_control_before_extracting_data() {
    let tmp = unique_temp_dir("control-first");
    let root = tmp.join("root");
    let outside = tmp.join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // Unit-check Debian package name validation.
    for valid in ["jq", "libc6", "libstdc++6", "g++-12", "python3.11", "0ad"] {
        assert!(is_valid_package_name(valid), "expected valid: {valid}");
    }
    for invalid in [
        "",
        "a",
        "-bad",
        ".bad",
        "+bad",
        "Upper",
        "../evil",
        "foo/bar",
        "foo\\bar",
        "foo bar",
        "foo_bar",
    ] {
        assert!(!is_valid_package_name(invalid), "expected invalid: {invalid}");
    }

    let mut data_tar = raw_tar_entry("./usr/share/should-not-exist.txt", b'0', "", b"payload");
    data_tar.extend_from_slice(&[0u8; 1024]);

    let cfg = AptConfig {
        root_dir: root.clone(),
        arch: "amd64".to_string(),
        no_scripts: true,
        ..AptConfig::default()
    };
    let mut db = DpkgDb::load(&cfg).unwrap();

    // 1. Malicious `Package` field attempting path traversal out of `/var/lib/dpkg/info/`.
    let mut ctrl_tar = raw_tar_entry(
        "./control",
        b'0',
        "",
        b"Package: ../../../../../outside/pwned\nVersion: 1.0\nArchitecture: all\n",
    );
    ctrl_tar.extend_from_slice(&raw_tar_entry("./postinst", b'0', "", b"#!/bin/sh\necho pwn\n"));
    ctrl_tar.extend_from_slice(&[0u8; 1024]);

    let mut ctrl_gz = GzEncoder::new(Vec::new(), Compression::default());
    ctrl_gz.write_all(&ctrl_tar).unwrap();
    let ctrl_gz_bytes = ctrl_gz.finish().unwrap();

    let mut data_gz = GzEncoder::new(Vec::new(), Compression::default());
    data_gz.write_all(&data_tar).unwrap();
    let data_gz_bytes = data_gz.finish().unwrap();

    let mut bad_pkg_deb = Vec::new();
    {
        let mut ar_builder = ar::Builder::new(&mut bad_pkg_deb);
        for (name, bytes) in [
            ("debian-binary", b"2.0\n".as_slice()),
            ("control.tar.gz", ctrl_gz_bytes.as_slice()),
            ("data.tar.gz", data_gz_bytes.as_slice()),
        ] {
            let mut hdr = ar::Header::new(name.as_bytes().to_vec(), bytes.len() as u64);
            hdr.set_mode(0o644);
            ar_builder.append(&hdr, bytes).unwrap();
        }
    }
    let bad_pkg_path = tmp.join("bad-pkg-name.deb");
    fs::write(&bad_pkg_path, bad_pkg_deb).unwrap();

    let err = deb::unpack_deb(&cfg, &mut db, &bad_pkg_path)
        .expect_err("must reject invalid Package name");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        !outside.join("pwned.postinst").exists() && !outside.join("pwned.list").exists(),
        "invalid Package name escaped dpkg info dir!"
    );
    assert!(
        !root.join("usr/share/should-not-exist.txt").exists(),
        "data.tar must NOT be extracted when control validation fails!"
    );

    // 2. Corrupt `control.tar.gz` paired with a valid `data.tar.gz` must not leave extracted files.
    let mut corrupt_ctrl_deb = Vec::new();
    {
        let mut ar_builder = ar::Builder::new(&mut corrupt_ctrl_deb);
        for (name, bytes) in [
            ("debian-binary", b"2.0\n".as_slice()),
            ("control.tar.gz", b"not-valid-gzip".as_slice()),
            ("data.tar.gz", data_gz_bytes.as_slice()),
        ] {
            let mut hdr = ar::Header::new(name.as_bytes().to_vec(), bytes.len() as u64);
            hdr.set_mode(0o644);
            ar_builder.append(&hdr, bytes).unwrap();
        }
    }
    let corrupt_path = tmp.join("corrupt-control.deb");
    fs::write(&corrupt_path, corrupt_ctrl_deb).unwrap();

    assert!(deb::unpack_deb(&cfg, &mut db, &corrupt_path).is_err());
    assert!(
        !root.join("usr/share/should-not-exist.txt").exists(),
        "data.tar must NOT be extracted when control.tar is corrupt!"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn property_compare_versions_is_a_strict_weak_order() {
    let mut rng = Rng::new(0xDEAD_BEEF_CAFE_BABE);
    let chars = b"0123456789abcxyz.~+-";

    let mut versions: Vec<String> = vec![
        "0".into(),
        "1.0".into(),
        "1.0~rc1".into(),
        "1.0~rc1-1".into(),
        "1.0-0".into(),
        "1.0+deb12u1".into(),
        "1:0.1".into(),
        "2:0~".into(),
        "0001.002".into(),
        "1.2".into(),
    ];
    for _ in 0..160 {
        let mut v = String::new();
        if rng.next_usize(4) == 0 {
            v.push_str(&(rng.next_usize(5)).to_string());
            v.push(':');
        }
        v.push_str(&rng.random_ascii(12, chars));
        if rng.next_usize(3) == 0 {
            v.push('-');
            v.push_str(&rng.random_ascii(6, chars));
        }
        versions.push(v);
    }

    // 1. Reflexivity & Antisymmetry across all pairs
    for a in &versions {
        assert_eq!(compare_versions(a, a), Ordering::Equal, "reflexivity failed for {a}");
        for b in &versions {
            let ab = compare_versions(a, b);
            let ba = compare_versions(b, a);
            assert_eq!(ab, ba.reverse(), "antisymmetry failed for ({a}, {b})");
        }
    }

    // 2. Transitivity across 3,000 random triples
    for _ in 0..3000 {
        let a = &versions[rng.next_usize(versions.len())];
        let b = &versions[rng.next_usize(versions.len())];
        let c = &versions[rng.next_usize(versions.len())];
        let ab = compare_versions(a, b);
        let bc = compare_versions(b, c);
        if ab != Ordering::Greater && bc != Ordering::Greater {
            let ac = compare_versions(a, c);
            assert_ne!(
                ac,
                Ordering::Greater,
                "transitivity failed: {a} <= {b} <= {c} but {a} > {c}"
            );
        }
    }
}

#[test]
fn fuzz_parsers_decompressors_and_pgp_never_panic() {
    let mut rng = Rng::new(0x1234_5678_9ABC_DEF0);
    let text_alphabet =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 \t\r\n:#[]=-+/.,~_!@";

    // 1. Fuzz deb822, clearsign stripper, and sources parsers
    for _ in 0..400 {
        let s = rng.random_ascii(256, text_alphabet);
        let _ = parse_stanzas(&s);
        let _ = strip_pgp_clearsign(&s);
        let _ = parse_one_line_sources(&s);
        let _ = parse_deb822_sources(&s);
    }

    // 2. Fuzz decompress_by_name across all compression extensions
    for _ in 0..120 {
        let bytes = rng.random_bytes(256);
        for ext in ["x.gz", "x.xz", "x.lzma", "x.zst", "x.tar"] {
            let _ = decompress_by_name(ext, &bytes);
        }
    }

    // 3. Fuzz OpenPGP public key parser and signature verifier (must never panic and always reject)
    let fake_key = pgp::PgpPublicKey {
        fingerprint: [0x11; 20],
        key_id: [0x11; 8],
        material: pgp::PublicKeyMaterial::Ed25519 { key: [0x22; 32] },
    };
    for _ in 0..400 {
        let bytes = rng.random_bytes(300);
        let _ = parse_public_keys(&bytes);
        assert!(verify_inrelease(&bytes, std::slice::from_ref(&fake_key)).is_err());
        let sig_bytes = rng.random_bytes(200);
        assert!(verify_detached_release(&bytes, &sig_bytes, std::slice::from_ref(&fake_key)).is_err());
    }
}
