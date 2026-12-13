//! Adversarial parser fuzzing and tar path-traversal security tests for the `rustbox` binary.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn rustbox_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustbox"))
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustbox-fuzz-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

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

#[test]
fn tar_extract_blocks_dotdot_and_symlink_slip() {
    let tmp = unique_temp_dir("tar-sec");
    let dst = tmp.join("dst");
    let outside = tmp.join("outside");
    fs::create_dir_all(&dst).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // 1. Archive with `../outside/dotdot.txt` must not escape `dst`.
    let mut tar1 = raw_tar_entry("../outside/dotdot.txt", b'0', "", b"pwn");
    tar1.extend_from_slice(&raw_tar_entry("safe.txt", b'0', "", b"ok"));
    tar1.extend_from_slice(&[0u8; 1024]);
    let tar1_path = tmp.join("dotdot.tar");
    fs::write(&tar1_path, tar1).unwrap();

    let out = Command::new(rustbox_bin())
        .args(["tar", "-xf", tar1_path.to_str().unwrap(), "-C", dst.to_str().unwrap()])
        .output()
        .expect("run rustbox tar");
    assert!(out.status.success());
    assert!(!outside.join("dotdot.txt").exists(), "tar dotdot escaped!");
    assert_eq!(fs::read_to_string(dst.join("safe.txt")).unwrap(), "ok");

    // 2. Archive with symlink `link -> <outside>` followed by `link/slip.txt` must fail and never write outside.
    let mut tar2 = raw_tar_entry("link", b'2', outside.to_str().unwrap(), b"");
    tar2.extend_from_slice(&raw_tar_entry("link/slip.txt", b'0', "", b"pwn"));
    tar2.extend_from_slice(&[0u8; 1024]);
    let tar2_path = tmp.join("symlink.tar");
    fs::write(&tar2_path, tar2).unwrap();

    let out2 = Command::new(rustbox_bin())
        .args(["tar", "-xf", tar2_path.to_str().unwrap(), "-C", dst.to_str().unwrap()])
        .output()
        .expect("run rustbox tar symlink slip");
    assert!(!out2.status.success(), "tar must reject symlink slip");
    assert!(
        !outside.join("slip.txt").exists(),
        "tar symlink-slip wrote outside target directory!"
    );

    // 3. Archive with symlink `link2 -> <outside>` followed by hardlink `loot.txt -> link2/secret.txt`
    //    must fail and never create a hardlink to a file outside `dst`.
    fs::write(outside.join("secret.txt"), b"secret").unwrap();
    let mut tar3 = raw_tar_entry("link2", b'2', outside.to_str().unwrap(), b"");
    tar3.extend_from_slice(&raw_tar_entry("loot.txt", b'1', "link2/secret.txt", b""));
    tar3.extend_from_slice(&[0u8; 1024]);
    let tar3_path = tmp.join("hardlink-escape.tar");
    fs::write(&tar3_path, tar3).unwrap();

    let out3 = Command::new(rustbox_bin())
        .args(["tar", "-xf", tar3_path.to_str().unwrap(), "-C", dst.to_str().unwrap()])
        .output()
        .expect("run rustbox tar hardlink escape");
    assert!(!out3.status.success(), "tar must reject hardlink-via-symlink escape");
    assert!(
        !dst.join("loot.txt").exists(),
        "tar hardlink-via-symlink linked outside target directory!"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn grep_sed_and_find_handle_malformed_expressions_without_panicking() {
    let bin = rustbox_bin();

    let bad_sed_scripts = [
        "s/unterminated",
        "s///",
        "y/abc/de/",
        "1,2,3d",
        "/[unclosed/p",
        "{{{",
        "s|\\(|\\9|g",
    ];
    for script in bad_sed_scripts {
        let mut child = Command::new(&bin)
            .args(["sed", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rustbox sed");
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "sed panicked on '{script}': {stderr}"
        );
    }

    let bad_grep_patterns = ["[unclosed", "(abc", "\\", "**++", "(?invalid)"];
    for pat in bad_grep_patterns {
        let mut child = Command::new(&bin)
            .args(["grep", "-E", pat])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rustbox grep");
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "grep panicked on '{pat}': {stderr}"
        );
    }

    let bad_find_invocations: &[&[&str]] = &[
        &["find", ".", "("],
        &["find", ".", "-name"],
        &["find", ".", "-maxdepth", "notanumber"],
        &["find", ".", "-type", "z"],
        &["find", ".", "-exec", "echo", "{}"],
        &["find", ".", "-size", "bad"],
        &["find", ".", "-perm", "999"],
        &["find", ".", "-name", "[unclosed"],
    ];
    for argv in bad_find_invocations {
        let out = Command::new(&bin)
            .args(*argv)
            .output()
            .expect("run rustbox find");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "find panicked on {argv:?}: {stderr}"
        );
    }
}
