//! Pure-Rust RFC 4880 OpenPGP v4 signature verification for APT `InRelease` & `Release.gpg`.
//!
//! Uses `ring::signature` (already linked via `rustls`) for constant-time RSA PKCS#1 v1.5
//! (2048..8192-bit, SHA-256/SHA-384/SHA-512) and Ed25519 signature verification with zero
//! `unsafe` code and zero additional external crates.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::digest;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};

use crate::config::AptConfig;
use crate::sources::SourceEntry;

/// OpenPGP verification error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgpError(pub String);

impl fmt::Display for PgpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PgpError {}

/// Supported OpenPGP public key material extracted from Tag 6 / Tag 14 packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicKeyMaterial {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    Ed25519 { key: [u8; 32] },
}

/// A parsed OpenPGP v4 public key or signing subkey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgpPublicKey {
    /// 20-byte RFC 4880 v4 SHA-1 fingerprint.
    pub fingerprint: [u8; 20],
    /// 8-byte key ID (last 8 bytes of `fingerprint`).
    pub key_id: [u8; 8],
    pub material: PublicKeyMaterial,
}

impl PgpPublicKey {
    pub fn key_id_hex(&self) -> String {
        hex::encode_upper(self.key_id)
    }
}

/// Result of a verified OpenPGP signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSignature {
    pub key_id: [u8; 8],
    pub fingerprint: [u8; 20],
}

impl VerifiedSignature {
    pub fn key_id_hex(&self) -> String {
        hex::encode_upper(self.key_id)
    }
}

/// Load trusted OpenPGP public keys for `source` from `[signed-by=...]` or standard APT keyrings.
///
/// Returns `(keys, explicit_required)` where `explicit_required` is `true` if `source.signed_by`
/// or `RUSTBOX_APT_REQUIRE_PGP=1` requires cryptographic verification to succeed.
pub fn load_keyring_for_source(
    config: &AptConfig,
    source: &SourceEntry,
) -> Result<(Vec<PgpPublicKey>, bool), PgpError> {
    let require_env = std::env::var("RUSTBOX_APT_REQUIRE_PGP")
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));

    if !source.signed_by.is_empty() {
        let mut keys = Vec::new();
        for raw_path in &source.signed_by {
            let resolved = resolve_in_root(&config.root_dir, raw_path);
            let bytes = fs::read(&resolved).map_err(|e| {
                PgpError(format!(
                    "cannot read Signed-By keyring '{}': {e}",
                    resolved.display()
                ))
            })?;
            let parsed = parse_public_keys(&bytes)?;
            if parsed.is_empty() {
                return Err(PgpError(format!(
                    "no supported OpenPGP public keys found in '{}'",
                    resolved.display()
                )));
            }
            keys.extend(parsed);
        }
        return Ok((keys, true));
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    let trusted_gpg = config.path("etc/apt/trusted.gpg");
    if trusted_gpg.is_file() {
        paths.push(trusted_gpg);
    }
    let trusted_dir = config.path("etc/apt/trusted.gpg.d");
    if trusted_dir.is_dir()
        && let Ok(rd) = fs::read_dir(&trusted_dir)
    {
        let mut dir_paths: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| matches!(ext, "gpg" | "asc"))
            })
            .collect();
        dir_paths.sort();
        paths.extend(dir_paths);
    }
    let debian_keyring = config.path("usr/share/keyrings/debian-archive-keyring.gpg");
    if debian_keyring.is_file() {
        paths.push(debian_keyring);
    }

    let mut keys = Vec::new();
    for path in paths {
        if let Ok(bytes) = fs::read(&path)
            && let Ok(parsed) = parse_public_keys(&bytes)
        {
            keys.extend(parsed);
        }
    }

    Ok((keys, require_env))
}

fn resolve_in_root(root_dir: &Path, path: &Path) -> PathBuf {
    if root_dir == Path::new("/") {
        path.to_path_buf()
    } else {
        root_dir.join(path.strip_prefix("/").unwrap_or(path))
    }
}

/// Parse one or more OpenPGP v4 public keys / signing subkeys from a binary `.gpg` or armored `.asc` keyring.
pub fn parse_public_keys(data: &[u8]) -> Result<Vec<PgpPublicKey>, PgpError> {
    let mut all_packets_bytes = Vec::new();
    if let Ok(text) = std::str::from_utf8(data)
        && text.contains("-----BEGIN PGP PUBLIC KEY BLOCK-----")
    {
        for block in decode_all_armor_blocks(text, "PUBLIC KEY BLOCK")? {
            all_packets_bytes.push(block);
        }
    } else {
        all_packets_bytes.push(data.to_vec());
    }

    let mut keys = Vec::new();
    for raw in &all_packets_bytes {
        for pkt in parse_packets(raw)? {
            if matches!(pkt.tag, 6 | 14)
                && let Ok(key) = parse_v4_public_key_packet(pkt.body)
            {
                keys.push(key);
            }
        }
    }
    Ok(keys)
}

/// Verify an RFC 4880 cleartext-signed `InRelease` file against `keyring`.
pub fn verify_inrelease(
    inrelease_bytes: &[u8],
    keyring: &[PgpPublicKey],
) -> Result<VerifiedSignature, PgpError> {
    if keyring.is_empty() {
        return Err(PgpError("no trusted OpenPGP public keys available".to_string()));
    }
    let text = std::str::from_utf8(inrelease_bytes)
        .map_err(|_| PgpError("InRelease is not valid UTF-8".to_string()))?;

    let (canonical_text, sig_section) = split_clearsigned_message(text)?;
    let sig_raw = decode_first_armor_block(sig_section, "SIGNATURE")?;
    verify_signature_packets(&canonical_text, &sig_raw, keyring, true)
}

/// Verify a detached `Release.gpg` signature (binary or armored) over `release_bytes`.
pub fn verify_detached_release(
    release_bytes: &[u8],
    release_gpg_bytes: &[u8],
    keyring: &[PgpPublicKey],
) -> Result<VerifiedSignature, PgpError> {
    if keyring.is_empty() {
        return Err(PgpError("no trusted OpenPGP public keys available".to_string()));
    }
    let sig_raw = if let Ok(text) = std::str::from_utf8(release_gpg_bytes)
        && text.contains("-----BEGIN PGP SIGNATURE-----")
    {
        decode_first_armor_block(text, "SIGNATURE")?
    } else {
        release_gpg_bytes.to_vec()
    };
    verify_signature_packets(release_bytes, &sig_raw, keyring, false)
}

// ============================================================================
// RFC 4880 Cleartext Canonicalization & Armor Decoding
// ============================================================================

/// Extract RFC 4880 §7.1 canonical signed bytes and the trailing PGP signature block.
fn split_clearsigned_message(input: &str) -> Result<(Vec<u8>, &str), PgpError> {
    let begin_marker = "-----BEGIN PGP SIGNED MESSAGE-----";
    let sig_marker = "-----BEGIN PGP SIGNATURE-----";

    let begin_idx = input
        .find(begin_marker)
        .ok_or_else(|| PgpError("missing '-----BEGIN PGP SIGNED MESSAGE-----'".to_string()))?;
    let after_begin = &input[begin_idx + begin_marker.len()..];
    let sig_rel_idx = after_begin
        .find(sig_marker)
        .ok_or_else(|| PgpError("missing '-----BEGIN PGP SIGNATURE-----'".to_string()))?;

    let header_and_body = &after_begin[..sig_rel_idx];
    let sig_section = &after_begin[sig_rel_idx..];

    let mut lines = header_and_body.split('\n');
    // Skip remainder of the BEGIN marker line.
    lines.next();

    // Skip armor headers (e.g. `Hash: SHA256`) until the first empty line.
    let mut saw_blank = false;
    for raw_line in lines.by_ref() {
        if raw_line.trim_end_matches('\r').trim().is_empty() {
            saw_blank = true;
            break;
        }
    }
    if !saw_blank {
        return Err(PgpError(
            "malformed clearsigned message: missing blank line after headers".to_string(),
        ));
    }

    let mut body_lines: Vec<&str> = lines.collect();
    // Because `sig_marker` starts on a new line, `header_and_body` ends with `\n` (or `\r\n`),
    // leaving one trailing empty slice after `split('\n')` which represents the line break
    // immediately preceding `-----BEGIN PGP SIGNATURE-----` (excluded per RFC 4880 §7.1).
    if body_lines.last().is_some_and(|l| l.is_empty()) {
        body_lines.pop();
    }

    let mut canonical = Vec::with_capacity(header_and_body.len());
    for (idx, raw_line) in body_lines.iter().enumerate() {
        if idx > 0 {
            canonical.extend_from_slice(b"\r\n");
        }
        let no_cr = raw_line.trim_end_matches('\r');
        let unescaped = no_cr.strip_prefix("- ").unwrap_or(no_cr);
        let trimmed = unescaped.trim_end_matches([' ', '\t']);
        canonical.extend_from_slice(trimmed.as_bytes());
    }

    Ok((canonical, sig_section))
}

fn decode_first_armor_block(text: &str, kind: &str) -> Result<Vec<u8>, PgpError> {
    let blocks = decode_all_armor_blocks(text, kind)?;
    blocks
        .into_iter()
        .next()
        .ok_or_else(|| PgpError(format!("missing ASCII armor block 'PGP {kind}'")))
}

fn decode_all_armor_blocks(text: &str, kind: &str) -> Result<Vec<Vec<u8>>, PgpError> {
    let begin = format!("-----BEGIN PGP {kind}-----");
    let end = format!("-----END PGP {kind}-----");
    let mut results = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find(&begin) {
        let after_begin = &rest[start + begin.len()..];
        let Some(end_idx) = after_begin.find(&end) else {
            return Err(PgpError(format!("unterminated ASCII armor block '{begin}'")));
        };
        let block = &after_begin[..end_idx];
        rest = &after_begin[end_idx + end.len()..];

        let mut in_body = false;
        let mut b64_buf = String::new();
        let mut expected_crc: Option<u32> = None;

        for raw_line in block.lines() {
            let line = raw_line.trim();
            if !in_body {
                if line.is_empty() {
                    in_body = true;
                }
                continue;
            }
            if let Some(crc_b64) = line.strip_prefix('=') {
                let crc_bytes = decode_base64(crc_b64)?;
                if crc_bytes.len() != 3 {
                    return Err(PgpError("invalid OpenPGP armor CRC-24 length".to_string()));
                }
                expected_crc = Some(
                    ((crc_bytes[0] as u32) << 16)
                        | ((crc_bytes[1] as u32) << 8)
                        | (crc_bytes[2] as u32),
                );
                break;
            }
            b64_buf.push_str(line);
        }

        let decoded = decode_base64(&b64_buf)?;
        if let Some(crc) = expected_crc {
            let actual = crc24(&decoded);
            if actual != crc {
                return Err(PgpError(format!(
                    "OpenPGP armor CRC-24 mismatch (expected {crc:#08x}, got {actual:#08x})"
                )));
            }
        }
        results.push(decoded);
    }

    Ok(results)
}

fn crc24(data: &[u8]) -> u32 {
    let mut crc: u32 = 0x00B7_04CE;
    for &b in data {
        crc ^= (b as u32) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if (crc & 0x0100_0000) != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}

fn decode_base64(input: &str) -> Result<Vec<u8>, PgpError> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(PgpError(format!("invalid base64 byte {b:#04x}"))),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

// ============================================================================
// RFC 4880 Packet & Key/Signature Parsing
// ============================================================================

struct Packet<'a> {
    tag: u8,
    body: &'a [u8],
}

fn parse_packets(mut input: &[u8]) -> Result<Vec<Packet<'_>>, PgpError> {
    let mut packets = Vec::new();
    while !input.is_empty() {
        let ptag = input[0];
        if (ptag & 0x80) == 0 {
            return Err(PgpError("invalid OpenPGP packet tag (MSB not set)".to_string()));
        }
        input = &input[1..];

        let (tag, body_len) = if (ptag & 0x40) != 0 {
            // New packet format (RFC 4880 §4.2.2)
            let tag = ptag & 0x3F;
            let first = *input
                .first()
                .ok_or_else(|| PgpError("truncated new-format OpenPGP packet length".to_string()))?;
            input = &input[1..];
            let len = if first < 192 {
                first as usize
            } else if first < 224 {
                let second = *input
                    .first()
                    .ok_or_else(|| PgpError("truncated 2-byte packet length".to_string()))?;
                input = &input[1..];
                (((first as usize) - 192) << 8) + (second as usize) + 192
            } else if first == 255 {
                if input.len() < 4 {
                    return Err(PgpError("truncated 5-byte packet length".to_string()));
                }
                let n = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
                input = &input[4..];
                n
            } else {
                return Err(PgpError(
                    "partial body length packets are not supported for keys/signatures".to_string(),
                ));
            };
            (tag, len)
        } else {
            // Old packet format (RFC 4880 §4.2.1)
            let tag = (ptag >> 2) & 0x0F;
            let len_type = ptag & 0x03;
            let len = match len_type {
                0 => {
                    let n = *input
                        .first()
                        .ok_or_else(|| PgpError("truncated 1-byte old packet length".to_string()))?
                        as usize;
                    input = &input[1..];
                    n
                }
                1 => {
                    if input.len() < 2 {
                        return Err(PgpError("truncated 2-byte old packet length".to_string()));
                    }
                    let n = u16::from_be_bytes([input[0], input[1]]) as usize;
                    input = &input[2..];
                    n
                }
                2 => {
                    if input.len() < 4 {
                        return Err(PgpError("truncated 4-byte old packet length".to_string()));
                    }
                    let n = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
                    input = &input[4..];
                    n
                }
                _ => input.len(),
            };
            (tag, len)
        };

        if body_len > input.len() {
            return Err(PgpError(format!(
                "truncated OpenPGP packet tag {tag}: need {body_len} bytes, have {}",
                input.len()
            )));
        }
        packets.push(Packet {
            tag,
            body: &input[..body_len],
        });
        input = &input[body_len..];
    }
    Ok(packets)
}

fn read_mpi<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], PgpError> {
    if input.len() < 2 {
        return Err(PgpError("truncated OpenPGP MPI bit length".to_string()));
    }
    let bit_len = u16::from_be_bytes([input[0], input[1]]) as usize;
    let byte_len = bit_len.div_ceil(8);
    *input = &input[2..];
    if byte_len > input.len() {
        return Err(PgpError("truncated OpenPGP MPI payload".to_string()));
    }
    let val = &input[..byte_len];
    *input = &input[byte_len..];
    Ok(val)
}

fn parse_v4_public_key_packet(body: &[u8]) -> Result<PgpPublicKey, PgpError> {
    if body.len() < 6 {
        return Err(PgpError("truncated OpenPGP public key packet".to_string()));
    }
    let version = body[0];
    if version != 4 {
        return Err(PgpError(format!("unsupported OpenPGP key version {version}")));
    }
    // RFC 4880 §12.2 v4 fingerprint = SHA-1(0x99 || len_be16 || body)
    let body_len = u16::try_from(body.len())
        .map_err(|_| PgpError("public key packet exceeds 65535 bytes".to_string()))?;
    let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(&[0x99]);
    ctx.update(&body_len.to_be_bytes());
    ctx.update(body);
    let fp_digest = ctx.finish();
    let mut fingerprint = [0u8; 20];
    fingerprint.copy_from_slice(fp_digest.as_ref());
    let mut key_id = [0u8; 8];
    key_id.copy_from_slice(&fingerprint[12..20]);

    let pub_algo = body[5];
    let mut cur = &body[6..];

    let material = match pub_algo {
        // 1 = RSA (Encrypt or Sign), 3 = RSA Sign-Only
        1 | 3 => {
            let n = read_mpi(&mut cur)?.to_vec();
            let e = read_mpi(&mut cur)?.to_vec();
            PublicKeyMaterial::Rsa { n, e }
        }
        // 22 = EdDSA (RFC 8410 / draft-koch-eddsa-for-openpgp)
        22 => {
            let oid_len = *cur
                .first()
                .ok_or_else(|| PgpError("truncated EdDSA OID length".to_string()))?
                as usize;
            cur = &cur[1..];
            if oid_len > cur.len() {
                return Err(PgpError("truncated EdDSA OID".to_string()));
            }
            let oid = &cur[..oid_len];
            cur = &cur[oid_len..];
            // Ed25519 OID: 1.3.6.1.4.1.11591.15.1
            const ED25519_OID: &[u8] = &[0x2B, 0x06, 0x01, 0x04, 0x01, 0xDA, 0x47, 0x0F, 0x01];
            if oid != ED25519_OID {
                return Err(PgpError("unsupported EdDSA curve OID".to_string()));
            }
            let raw_pt = read_mpi(&mut cur)?;
            let pk_bytes = if raw_pt.len() == 33 && raw_pt[0] == 0x40 {
                &raw_pt[1..]
            } else if raw_pt.len() == 32 {
                raw_pt
            } else {
                return Err(PgpError("invalid Ed25519 public key length".to_string()));
            };
            let mut key = [0u8; 32];
            key.copy_from_slice(pk_bytes);
            PublicKeyMaterial::Ed25519 { key }
        }
        other => {
            return Err(PgpError(format!(
                "unsupported OpenPGP public key algorithm {other}"
            )));
        }
    };

    Ok(PgpPublicKey {
        fingerprint,
        key_id,
        material,
    })
}

struct ParsedSignature<'a> {
    sig_type: u8,
    pub_algo: u8,
    hash_algo: u8,
    /// Raw v4 header slice `[version..end_of_hashed_subpackets]` hashed into the signature.
    v4_hashed_prefix: &'a [u8],
    issuer_key_ids: Vec<[u8; 8]>,
    issuer_fingerprints: Vec<[u8; 20]>,
    creation_time: Option<u32>,
    expiration_secs: Option<u32>,
    left16: [u8; 2],
    sig_mpis: Vec<&'a [u8]>,
}

fn parse_v4_signature_packet(body: &[u8]) -> Result<ParsedSignature<'_>, PgpError> {
    if body.len() < 10 {
        return Err(PgpError("truncated OpenPGP signature packet".to_string()));
    }
    let version = body[0];
    if version != 4 {
        return Err(PgpError(format!(
            "unsupported OpenPGP signature version {version}"
        )));
    }
    let sig_type = body[1];
    let pub_algo = body[2];
    let hash_algo = body[3];
    let hashed_len = u16::from_be_bytes([body[4], body[5]]) as usize;
    let hashed_end = 6 + hashed_len;
    if hashed_end + 2 > body.len() {
        return Err(PgpError("truncated signature hashed subpackets".to_string()));
    }
    let v4_hashed_prefix = &body[..hashed_end];
    let hashed_subpackets = &body[6..hashed_end];

    let unhashed_len = u16::from_be_bytes([body[hashed_end], body[hashed_end + 1]]) as usize;
    let unhashed_start = hashed_end + 2;
    let unhashed_end = unhashed_start + unhashed_len;
    if unhashed_end + 2 > body.len() {
        return Err(PgpError("truncated signature unhashed subpackets".to_string()));
    }
    let unhashed_subpackets = &body[unhashed_start..unhashed_end];

    let left16 = [body[unhashed_end], body[unhashed_end + 1]];
    let mut cur = &body[unhashed_end + 2..];

    let mut sig_mpis = Vec::new();
    match pub_algo {
        1 | 3 => {
            sig_mpis.push(read_mpi(&mut cur)?);
        }
        22 => {
            sig_mpis.push(read_mpi(&mut cur)?);
            sig_mpis.push(read_mpi(&mut cur)?);
        }
        other => {
            return Err(PgpError(format!(
                "unsupported OpenPGP signature algorithm {other}"
            )));
        }
    }

    let mut issuer_key_ids = Vec::new();
    let mut issuer_fingerprints = Vec::new();
    let mut creation_time = None;
    let mut expiration_secs = None;
    parse_sig_subpackets(
        hashed_subpackets,
        true,
        &mut issuer_key_ids,
        &mut issuer_fingerprints,
        &mut creation_time,
        &mut expiration_secs,
    );
    parse_sig_subpackets(
        unhashed_subpackets,
        false,
        &mut issuer_key_ids,
        &mut issuer_fingerprints,
        &mut creation_time,
        &mut expiration_secs,
    );

    Ok(ParsedSignature {
        sig_type,
        pub_algo,
        hash_algo,
        v4_hashed_prefix,
        issuer_key_ids,
        issuer_fingerprints,
        creation_time,
        expiration_secs,
        left16,
        sig_mpis,
    })
}

fn parse_sig_subpackets(
    mut input: &[u8],
    is_hashed: bool,
    key_ids: &mut Vec<[u8; 8]>,
    fingerprints: &mut Vec<[u8; 20]>,
    creation_time: &mut Option<u32>,
    expiration_secs: &mut Option<u32>,
) {
    while !input.is_empty() {
        let first = input[0];
        input = &input[1..];
        let len = if first < 192 {
            first as usize
        } else if first < 255 {
            let Some(&second) = input.first() else {
                break;
            };
            input = &input[1..];
            (((first as usize) - 192) << 8) + (second as usize) + 192
        } else {
            if input.len() < 4 {
                break;
            }
            let n = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
            input = &input[4..];
            n
        };
        if len == 0 || len > input.len() {
            break;
        }
        let sub_type = input[0] & 0x7F;
        let payload = &input[1..len];
        input = &input[len..];

        match sub_type {
            // Subpacket 2: Signature Creation Time (4 bytes, hashed only per RFC 4880 §5.2.3.4)
            2 if is_hashed && payload.len() == 4 => {
                *creation_time = Some(u32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]));
            }
            // Subpacket 3: Signature Expiration Time offset (4 bytes, hashed only per RFC 4880 §5.2.3.10)
            3 if is_hashed && payload.len() == 4 => {
                *expiration_secs = Some(u32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]));
            }
            // Subpacket 16: Issuer Key ID (8 bytes)
            16 if payload.len() == 8 => {
                let mut id = [0u8; 8];
                id.copy_from_slice(payload);
                key_ids.push(id);
            }
            // Subpacket 33: Issuer Fingerprint (version=4 + 20 bytes)
            33 if payload.len() == 21 && payload[0] == 4 => {
                let mut fp = [0u8; 20];
                fp.copy_from_slice(&payload[1..21]);
                fingerprints.push(fp);
            }
            _ => {}
        }
    }
}

/// Minimum plausible wall-clock timestamp (2020-01-01 UTC) used to skip expiration checks
/// on RTC-less embedded/IoT devices whose clock has not yet been synced via NTP.
const MIN_PLAUSIBLE_UNIX_TIME: u64 = 1_577_836_800;

fn check_signature_expiration(
    creation_time: Option<u32>,
    expiration_secs: Option<u32>,
    now_unix: u64,
) -> Result<(), PgpError> {
    if now_unix < MIN_PLAUSIBLE_UNIX_TIME {
        return Ok(());
    }
    if let (Some(created), Some(exp)) = (creation_time, expiration_secs)
        && exp > 0
    {
        let expires_at = u64::from(created).saturating_add(u64::from(exp));
        if now_unix > expires_at {
            return Err(PgpError(format!(
                "OpenPGP signature expired at unix timestamp {expires_at}"
            )));
        }
    }
    Ok(())
}

// ============================================================================
// Cryptographic Verification
// ============================================================================

fn verify_signature_packets(
    data: &[u8],
    sig_packets_raw: &[u8],
    keyring: &[PgpPublicKey],
    is_already_canonical_text: bool,
) -> Result<VerifiedSignature, PgpError> {
    let packets = parse_packets(sig_packets_raw)?;
    let sig_packets: Vec<_> = packets.into_iter().filter(|p| p.tag == 2).collect();
    if sig_packets.is_empty() {
        return Err(PgpError(
            "no OpenPGP signature packets found in Release signature".to_string(),
        ));
    }

    let mut last_err = String::from("no matching trusted key verified the signature");

    for pkt in sig_packets {
        let sig = match parse_v4_signature_packet(pkt.body) {
            Ok(s) => s,
            Err(e) => {
                last_err = e.0;
                continue;
            }
        };

        // Canonicalize detached text signatures (sig_type == 0x01) per RFC 4880 §5.2.1.
        let owned_canon;
        let signed_bytes: &[u8] = if sig.sig_type == 0x01 && !is_already_canonical_text {
            owned_canon = canonicalize_detached_text(data);
            &owned_canon
        } else {
            data
        };

        // Select candidate keys matching issuer fingerprint/key ID (or fall back to all keys).
        let mut candidates: Vec<&PgpPublicKey> = keyring
            .iter()
            .filter(|k| {
                sig.issuer_fingerprints.contains(&k.fingerprint)
                    || sig.issuer_key_ids.contains(&k.key_id)
            })
            .collect();
        if candidates.is_empty() && sig.issuer_fingerprints.is_empty() && sig.issuer_key_ids.is_empty() {
            candidates = keyring.iter().collect();
        }
        if candidates.is_empty() {
            let ids: Vec<String> = sig
                .issuer_key_ids
                .iter()
                .map(hex::encode_upper)
                .collect();
            last_err = format!(
                "signing key {} is not in the trusted keyring",
                if ids.is_empty() {
                    "(unknown)".to_string()
                } else {
                    ids.join(", ")
                }
            );
            continue;
        }

        for key in candidates {
            match verify_single_signature(signed_bytes, &sig, key) {
                Ok(()) => {
                    let now_unix = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    if let Err(e) =
                        check_signature_expiration(sig.creation_time, sig.expiration_secs, now_unix)
                    {
                        last_err = e.0;
                        continue;
                    }
                    return Ok(VerifiedSignature {
                        key_id: key.key_id,
                        fingerprint: key.fingerprint,
                    });
                }
                Err(e) => last_err = e.0,
            }
        }
    }

    Err(PgpError(last_err))
}

fn canonicalize_detached_text(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && i + 1 < data.len() && data[i + 1] == b'\n' {
            out.extend_from_slice(b"\r\n");
            i += 2;
        } else if data[i] == b'\n' {
            out.extend_from_slice(b"\r\n");
            i += 1;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

fn verify_single_signature(
    signed_bytes: &[u8],
    sig: &ParsedSignature<'_>,
    key: &PgpPublicKey,
) -> Result<(), PgpError> {
    let (digest_alg, rsa_alg) = match sig.hash_algo {
        8 => (&digest::SHA256, &signature::RSA_PKCS1_2048_8192_SHA256),
        9 => (&digest::SHA384, &signature::RSA_PKCS1_2048_8192_SHA384),
        10 => (&digest::SHA512, &signature::RSA_PKCS1_2048_8192_SHA512),
        other => {
            return Err(PgpError(format!(
                "unsupported OpenPGP hash algorithm {other} (require SHA-256/384/512)"
            )));
        }
    };

    let prefix_len = u32::try_from(sig.v4_hashed_prefix.len())
        .map_err(|_| PgpError("signature header too large".to_string()))?;
    let mut trailer = [0u8; 6];
    trailer[0] = 0x04;
    trailer[1] = 0xFF;
    trailer[2..6].copy_from_slice(&prefix_len.to_be_bytes());

    // Build full RFC 4880 §5.2.4 message payload and verify 16-bit hash prefix.
    let mut full_msg = Vec::with_capacity(signed_bytes.len() + sig.v4_hashed_prefix.len() + 6);
    full_msg.extend_from_slice(signed_bytes);
    full_msg.extend_from_slice(sig.v4_hashed_prefix);
    full_msg.extend_from_slice(&trailer);

    let computed = digest::digest(digest_alg, &full_msg);
    let computed_bytes = computed.as_ref();
    if computed_bytes.len() < 2 || computed_bytes[..2] != sig.left16 {
        return Err(PgpError(format!(
            "OpenPGP signature digest prefix mismatch for key {}",
            key.key_id_hex()
        )));
    }

    match (&key.material, sig.pub_algo) {
        (PublicKeyMaterial::Rsa { n, e }, 1 | 3) => {
            let raw_sig = sig
                .sig_mpis
                .first()
                .ok_or_else(|| PgpError("missing RSA signature MPI".to_string()))?;
            // Left-pad MPI signature bytes to exact modulus length (ring requires fixed length).
            if raw_sig.len() > n.len() {
                return Err(PgpError("RSA signature longer than key modulus".to_string()));
            }
            let mut padded_sig = vec![0u8; n.len()];
            padded_sig[n.len() - raw_sig.len()..].copy_from_slice(raw_sig);

            let pub_key = RsaPublicKeyComponents {
                n: n.as_slice(),
                e: e.as_slice(),
            };
            pub_key.verify(rsa_alg, &full_msg, &padded_sig).map_err(|_| {
                PgpError(format!(
                    "RSA signature verification failed for key {}",
                    key.key_id_hex()
                ))
            })
        }
        (PublicKeyMaterial::Ed25519 { key: pk }, 22) => {
            if sig.sig_mpis.len() < 2 {
                return Err(PgpError("missing Ed25519 (R, S) signature MPIs".to_string()));
            }
            let (r, s) = (sig.sig_mpis[0], sig.sig_mpis[1]);
            if r.len() > 32 || s.len() > 32 {
                return Err(PgpError("Ed25519 signature MPI exceeds 32 bytes".to_string()));
            }
            let mut sig64 = [0u8; 64];
            sig64[32 - r.len()..32].copy_from_slice(r);
            sig64[64 - s.len()..64].copy_from_slice(s);
            let verifier = UnparsedPublicKey::new(&signature::ED25519, pk);
            verifier.verify(computed_bytes, &sig64).map_err(|_| {
                PgpError(format!(
                    "Ed25519 signature verification failed for key {}",
                    key.key_id_hex()
                ))
            })
        }
        _ => Err(PgpError(
            "signature algorithm does not match public key algorithm".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PUB_KEY_ASC: &str = "\
-----BEGIN PGP PUBLIC KEY BLOCK-----

xsBNBGVT8QABCACh2w/s2oCucpCyvki27Zkd9ElH0LMLeoS5RZomZy9BiHViIPn2
6k7IM2ywDBLBYnEVEQIKhWMQmR5pp90c3lc6DyftxlGcETDu5fnO/cfIF+16rdut
ofj3On+6oKEcIDB9jrg7vn2d6GAEBolDPlb0rv+HKMhQu9GpQZ8t1b+8jM3tP0hC
yEO9Y0b8PvB+sXD3G1r2ROQw1xEsN4LcrNIM9HZyYKqv11gyewXCdJdgVu8B9Dni
u4D2ISjHCe7AmSyNjX3Ce5nsUwAauMLmdOrbM5Xxk/C7C756+DI9UKk3JJzxqRlz
90Xrp5uj6FRSaDISioAgCENNuXd3XnMckh2zABEBAAE=
=t18j
-----END PGP PUBLIC KEY BLOCK-----
";

    const TEST_INRELEASE: &str = "\
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA256

Origin: RustBoxTest
Suite: bookworm
Acquire-By-Hash: yes
SHA256:
 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef 1234 main/binary-arm64/Packages.xz
-----BEGIN PGP SIGNATURE-----

wsBzBAEBCAAdBQJlU/FkFiEEnVUX/KHHAIm//g8xcx4yxEl+KvgACgkQcx4yxEl+
KviXbgf+MNbADT2HTO7AfHAx8dIWJG+K8eyOTeQbouxE7cylsm1g9P1CZe32lPgY
4zV2pjWzTC4u6HO8khyiDMRdJ8Bjsy3WE6AyDNT0G9oFlWDpDeFRySR491nxJwk8
JGUr4hQbPAv+CcHzDiEt/9CqjW3met8qtCmWvciTwcaOb+v/+z27IbLGnzo/0iyX
Fbu6UnHx77E3Ncmb6qC4I+VHG9xYUqeM7cXrIvWxlN1o1lSh48TK2mU0l7rOdS3v
7MJAfOhFY46unwEohWUYQRjUFn/R2Fd0W8VtPrieERF4oVNzLm4THgg40ZWFMCAw
jtIczf+KhNkziBcjtHx5LRXSFtuMkg==
=TyuM
-----END PGP SIGNATURE-----
";

    #[test]
    fn verifies_authentic_rsa2048_inrelease_and_rejects_tampering() {
        let keys = parse_public_keys(TEST_PUB_KEY_ASC.as_bytes()).expect("parse pub key");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].key_id_hex(), "731E32C4497E2AF8");

        // 1. Authentic signature passes
        let verified = verify_inrelease(TEST_INRELEASE.as_bytes(), &keys)
            .expect("authentic InRelease must verify");
        assert_eq!(verified.key_id_hex(), "731E32C4497E2AF8");

        // 2. 1-byte tampered Release body MUST fail
        let tampered = TEST_INRELEASE.replace("1234 main/binary-arm64", "1235 main/binary-arm64");
        assert!(verify_inrelease(tampered.as_bytes(), &keys).is_err());

        // 3. Corrupted armor CRC-24 MUST fail
        let bad_crc = TEST_INRELEASE.replace("=TyuM", "=AAAA");
        assert!(verify_inrelease(bad_crc.as_bytes(), &keys).is_err());

        // 4. Empty / untrusted keyring MUST fail
        assert!(verify_inrelease(TEST_INRELEASE.as_bytes(), &[]).is_err());

        // 5. Signature expiration check rejects expired timestamps but skips RTC-less 1970 clocks
        assert!(check_signature_expiration(Some(1_700_000_000), Some(3600), 1_700_001_000).is_ok());
        assert!(check_signature_expiration(Some(1_700_000_000), Some(3600), 1_700_005_000).is_err());
        assert!(check_signature_expiration(Some(1_700_000_000), Some(0), 1_900_000_000).is_ok());
        assert!(check_signature_expiration(Some(1_700_000_000), Some(60), 1_000).is_ok());
    }
}
