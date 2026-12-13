//! HTTP transport, `.deb` downloading, streaming decompression, Release parsing, and SHA-256 verification.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
    pub(super) valid_until_unix: Option<i64>,
    pub(super) valid_until_raw: Option<String>,
}

pub(super) fn parse_release_info(release_text: &str) -> ReleaseInfo {
    let mut sha256 = BTreeMap::new();
    let mut acquire_by_hash = false;
    let mut valid_until_unix = None;
    let mut valid_until_raw = None;
    for stanza in parse_stanzas(release_text) {
        if let Some(v) = stanza.get("Acquire-By-Hash")
            && v.trim().eq_ignore_ascii_case("yes")
        {
            acquire_by_hash = true;
        }
        if let Some(v) = stanza.get("Valid-Until") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                valid_until_raw = Some(trimmed.to_string());
                valid_until_unix = parse_rfc2822_utc(trimmed);
            }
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
        valid_until_unix,
        valid_until_raw,
    }
}

/// Minimum plausible wall-clock timestamp (2020-01-01 UTC) so RTC-less IoT boards with
/// unsynced 1970 clocks are not blocked before NTP sync.
const MIN_PLAUSIBLE_UNIX_TIME: i64 = 1_577_836_800;

/// Reject a repository `Release` whose `Valid-Until:` timestamp has passed (replay defense).
pub(super) fn check_release_valid_until(info: &ReleaseInfo, dist_base: &str) -> io::Result<()> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    check_release_valid_until_at(info, dist_base, now_unix)
}

fn check_release_valid_until_at(
    info: &ReleaseInfo,
    dist_base: &str,
    now_unix: i64,
) -> io::Result<()> {
    if now_unix < MIN_PLAUSIBLE_UNIX_TIME {
        return Ok(());
    }
    if let Some(valid_until) = info.valid_until_unix
        && now_unix > valid_until
    {
        let label = info
            .valid_until_raw
            .as_deref()
            .unwrap_or("<unknown>");
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Release file for '{dist_base}' is expired (Valid-Until: {label})"),
        ));
    }
    Ok(())
}

/// Parse an RFC 2822 / IMF-fixdate timestamp used in Debian `Release` headers, e.g.
/// `Mon, 23 Dec 2026 08:15:30 UTC` or `Tue, 14 Jan 2025 12:00:00 +0000`.
pub(super) fn parse_rfc2822_utc(raw: &str) -> Option<i64> {
    let after_dow = match raw.split_once(',') {
        Some((_, rest)) => rest.trim(),
        None => raw.trim(),
    };
    let parts: Vec<&str> = after_dow.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: i64 = time_parts[0].parse().ok()?;
    let min: i64 = time_parts[1].parse().ok()?;
    let sec: i64 = time_parts[2].parse().ok()?;
    if !(1..=31).contains(&day) || !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }

    let tz_offset_secs: i64 = match parts.get(4).copied() {
        None | Some("UTC" | "GMT" | "UT" | "Z") => 0,
        Some(tz) if tz.len() == 5 && (tz.starts_with('+') || tz.starts_with('-')) => {
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            let hh: i64 = tz[1..3].parse().ok()?;
            let mm: i64 = tz[3..5].parse().ok()?;
            sign * (hh * 3600 + mm * 60)
        }
        _ => 0,
    };

    // Howard Hinnant's civil-from-days inverse algorithm (Gregorian calendar -> days since 1970-01-01).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some(days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs)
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
    fn parses_release_acquire_by_hash_sha256_and_valid_until() {
        let sample = "\
Origin: Debian
Suite: stable
Codename: bookworm
Valid-Until: Thu, 01 Jan 2026 00:00:00 UTC
Acquire-By-Hash: yes
SHA256:
 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef 8689464 main/binary-arm64/Packages.xz
";
        let info = parse_release_info(sample);
        assert!(info.acquire_by_hash);
        assert_eq!(info.valid_until_unix, Some(1_767_225_600));
        assert!(check_release_valid_until_at(&info, "https://example/dists/bookworm", 1_767_225_599).is_ok());
        assert!(check_release_valid_until_at(&info, "https://example/dists/bookworm", 1_767_225_601).is_err());
        assert_eq!(parse_rfc2822_utc("Thu, 01 Jan 1970 00:00:00 UTC"), Some(0));
        assert_eq!(parse_rfc2822_utc("Thu, 01 Jan 1970 02:00:00 +0200"), Some(0));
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
