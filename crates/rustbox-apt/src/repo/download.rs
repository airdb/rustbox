//! HTTP transport, `.deb` downloading, streaming decompression, Release parsing, and SHA-256 verification.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::config::AptConfig;
use crate::deb822::parse_stanzas;

use super::PackageEntry;

/// RAII guard that removes a temporary file on drop unless disarmed.
pub(super) struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(super) fn path(&self) -> &Path {
        self.0.as_deref().expect("temp file guard holds path")
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Download a `.deb` package into `/var/cache/apt/archives/` (reusing valid cache) and verify SHA256.
pub fn download_deb(config: &AptConfig, pkg: &PackageEntry) -> io::Result<PathBuf> {
    fs::create_dir_all(config.archives_dir())?;
    let safe_ver = pkg.version.replace(':', "%3a");
    let cache_name = format!("{}_{}_{}.deb", pkg.package, safe_ver, pkg.architecture);
    let cache_path = config.archives_dir().join(cache_name);

    // Reuse cached file if SHA256 already matches.
    if cache_path.is_file() {
        if let Some(ref expected) = pkg.sha256 {
            if verify_sha256_file(&cache_path, expected).is_ok() {
                return Ok(cache_path);
            }
        } else {
            return Ok(cache_path);
        }
    }

    let url = format!(
        "{}/{}",
        pkg.base_uri.trim_end_matches('/'),
        pkg.filename.trim_start_matches('/')
    );
    println!("Get: {url} [{}]", format_size(pkg.size));

    let agent = config.http_agent();
    let tmp = cache_path.with_extension("deb.part");
    if let Err(err) = http_download_to_file_with_retry(&agent, &url, &tmp, pkg.sha256.as_deref(), 3)
    {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    fs::rename(&tmp, &cache_path)?;
    Ok(cache_path)
}

pub(super) fn decompress_file_to_writer<W: Write>(
    name_hint: &str,
    src_path: &Path,
    writer: &mut W,
) -> io::Result<()> {
    let file = File::open(src_path)?;
    if name_hint.ends_with(".gz") {
        let mut decoder = GzDecoder::new(BufReader::with_capacity(64 * 1024, file));
        io::copy(&mut decoder, writer)?;
    } else if name_hint.ends_with(".xz") {
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        lzma_rs::xz_decompress(&mut reader, writer).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("xz decode error: {e}"))
        })?;
    } else if name_hint.ends_with(".zst") {
        let mut decoder =
            ruzstd::decoding::StreamingDecoder::new(BufReader::with_capacity(64 * 1024, file))
                .map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("zstd decode error: {e}"))
                })?;
        io::copy(&mut decoder, writer)?;
    } else {
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        io::copy(&mut reader, writer)?;
    }
    Ok(())
}

pub(super) fn http_get_bytes(agent: &ureq::Agent, url: &str) -> io::Result<Vec<u8>> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| io::Error::other(format!("HTTP GET '{url}' failed: {e}")))?;

    let mut reader = resp.into_body().into_reader();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Stream an HTTP response directly to `dest_path` in 64 KB chunks while computing SHA256.
fn http_download_to_file(
    agent: &ureq::Agent,
    url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
) -> io::Result<u64> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| io::Error::other(format!("HTTP GET '{url}' failed: {e}")))?;

    let mut reader = resp.into_body().into_reader();
    let mut writer = BufWriter::with_capacity(64 * 1024, File::create(dest_path)?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;

    if let Some(expected) = expected_sha256 {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SHA256 mismatch for '{url}': expected {expected}, got {actual}"),
            ));
        }
    }

    Ok(total)
}

pub(super) fn is_local_fs_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::ReadOnlyFilesystem
            | io::ErrorKind::StorageFull
    )
}

/// Download with retry on transient HTTP/network errors (skips retry on HTTP 404 or local FS errors).
pub(super) fn http_download_to_file_with_retry(
    agent: &ureq::Agent,
    url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
    max_attempts: usize,
) -> io::Result<u64> {
    let attempts = max_attempts.max(1);
    let mut last_err = None;
    for attempt in 1..=attempts {
        match http_download_to_file(agent, url, dest_path, expected_sha256) {
            Ok(n) => return Ok(n),
            Err(e) => {
                let msg = e.to_string();
                let is_not_found =
                    msg.contains("status code 404") || msg.contains("http status: 404");
                let local_fs = is_local_fs_error(&e);
                last_err = Some(e);
                if is_not_found || local_fs || attempt == attempts {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500 * attempt as u64));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other(format!("HTTP GET '{url}' failed"))))
}

pub(super) struct ReleaseInfo {
    pub(super) sha256: BTreeMap<String, String>,
    pub(super) acquire_by_hash: bool,
}

pub(super) fn parse_release_info(release_text: &str) -> ReleaseInfo {
    let mut sha256 = BTreeMap::new();
    let mut acquire_by_hash = false;
    for stanza in parse_stanzas(release_text) {
        if let Some(v) = stanza.get("Acquire-By-Hash")
            && v.trim().eq_ignore_ascii_case("yes")
        {
            acquire_by_hash = true;
        }
        if let Some(sha_block) = stanza.get("SHA256") {
            for line in sha_block.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    sha256.insert(parts[2].to_string(), parts[0].to_string());
                }
            }
        }
    }
    ReleaseInfo {
        sha256,
        acquire_by_hash,
    }
}

pub(super) fn by_hash_rel_path(rel_path: &str, sha256: &str) -> Option<String> {
    let (dir, _) = rel_path.rsplit_once('/')?;
    let hash = sha256.trim();
    if hash.is_empty() {
        return None;
    }
    Some(format!("{dir}/by-hash/SHA256/{hash}"))
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

fn verify_sha256_file(path: &Path, expected: &str) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path)?);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "SHA256 mismatch for '{}': expected {expected}, got {actual}",
                path.display()
            ),
        ));
    }
    Ok(())
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} kB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_acquire_by_hash_and_sha256() {
        let sample = "\
Origin: Debian
Suite: stable
Codename: bookworm
Acquire-By-Hash: yes
SHA256:
 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef 8689464 main/binary-arm64/Packages.xz
";
        let info = parse_release_info(sample);
        assert!(info.acquire_by_hash);
        let hash = info
            .sha256
            .get("main/binary-arm64/Packages.xz")
            .expect("missing hash");
        assert_eq!(
            by_hash_rel_path("main/binary-arm64/Packages.xz", hash).as_deref(),
            Some(
                "main/binary-arm64/by-hash/SHA256/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            )
        );
    }
}
