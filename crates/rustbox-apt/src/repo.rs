//! APT repository metadata sync (`apt update`), cached index loading, and `.deb` downloading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::config::AptConfig;
use crate::db::{DpkgDb, parse_provides};
use crate::deb::decompress_by_name;
use crate::deb822::{Stanza, compare_versions, parse_stanzas, strip_pgp_clearsign};
use crate::sources::{SourceEntry, load_sources, sanitize_contents_name, sanitize_list_name};

/// Metadata for a single installable package from APT `Packages` indices.
#[derive(Debug, Clone)]
pub struct PackageEntry {
    pub package: String,
    pub version: String,
    pub architecture: String,
    pub filename: String,
    pub sha256: Option<String>,
    pub size: u64,
    pub depends: String,
    pub pre_depends: String,
    pub provides: Vec<String>,
    pub essential: bool,
    pub section: String,
    pub description: String,
    pub base_uri: String,
    pub raw: Stanza,
}

/// Merged package index keyed by package name (holding the highest available version).
#[derive(Debug, Default)]
pub struct PackageIndex {
    pub packages: BTreeMap<String, PackageEntry>,
    /// Virtual package (`Provides`) -> concrete package names.
    pub providers: BTreeMap<String, Vec<String>>,
}

impl PackageIndex {
    pub fn get(&self, name: &str) -> Option<&PackageEntry> {
        self.packages.get(name)
    }

    pub fn insert(&mut self, entry: PackageEntry) {
        let replace = match self.packages.get(&entry.package) {
            None => true,
            Some(existing) => {
                compare_versions(&entry.version, &existing.version) == std::cmp::Ordering::Greater
            }
        };
        if replace {
            for prov in &entry.provides {
                let list = self.providers.entry(prov.clone()).or_default();
                if !list.contains(&entry.package) {
                    list.push(entry.package.clone());
                }
            }
            self.packages.insert(entry.package.clone(), entry);
        }
    }
}

/// Synchronize repository indices from all configured `deb` sources into `/var/lib/apt/lists/`.
pub fn update_indices(config: &AptConfig) -> io::Result<usize> {
    let sources = load_sources(config)?;
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no 'deb' repositories found in '{}' or '{}'",
                config.sources_list().display(),
                config.sources_list_dir().display()
            ),
        ));
    }

    fs::create_dir_all(config.lists_dir())?;
    let agent = config.http_agent();
    let mut fetched_lists = 0usize;

    for source in &sources {
        if !source.matches_arch(&config.arch) {
            continue;
        }
        if source.is_flat() {
            fetched_lists += update_flat_source(config, &agent, source)?;
        } else {
            fetched_lists += update_dist_source(config, &agent, source)?;
        }
    }

    Ok(fetched_lists)
}

fn update_flat_source(
    config: &AptConfig,
    agent: &ureq::Agent,
    source: &SourceEntry,
) -> io::Result<usize> {
    let suite_clean = source.suite.trim_start_matches("./").trim_end_matches('/');
    let prefix = if suite_clean.is_empty() {
        source.uri.clone()
    } else {
        format!("{}/{suite_clean}", source.uri)
    };

    for ext in ["Packages.xz", "Packages.gz", "Packages"] {
        let url = format!("{prefix}/{ext}");
        if let Ok(raw) = http_get_bytes(agent, &url) {
            println!("Get: {url}");
            let plain = decompress_by_name(ext, &raw)?;
            write_cached_list(config, &source.uri, &source.suite, None, &config.arch, &plain)?;
            return Ok(1);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("failed to fetch Packages index from flat repo '{prefix}'"),
    ))
}

fn update_dist_source(
    config: &AptConfig,
    agent: &ureq::Agent,
    source: &SourceEntry,
) -> io::Result<usize> {
    let dist_base = format!("{}/dists/{}", source.uri, source.suite);

    // Try `InRelease` first, fall back to `Release`.
    let release_text = match http_get_bytes(agent, &format!("{dist_base}/InRelease")) {
        Ok(bytes) => {
            println!("Get: {dist_base}/InRelease");
            strip_pgp_clearsign(&String::from_utf8_lossy(&bytes))
        }
        Err(_) => {
            let rel_url = format!("{dist_base}/Release");
            let bytes = http_get_bytes(agent, &rel_url)?;
            println!("Get: {rel_url}");
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };

    let release_hashes = parse_release_sha256(&release_text);
    let mut fetched = 0usize;

    for comp in &source.components {
        // Prefer `.xz`, then `.gz`, then uncompressed `Packages`.
        let candidates = [
            format!("{comp}/binary-{}/Packages.xz", config.arch),
            format!("{comp}/binary-{}/Packages.gz", config.arch),
            format!("{comp}/binary-{}/Packages", config.arch),
        ];

        let mut downloaded = false;
        for rel_path in &candidates {
            // If Release lists files, skip formats not listed to avoid needless 404s.
            if !release_hashes.is_empty() && !release_hashes.contains_key(rel_path) {
                continue;
            }
            let url = format!("{dist_base}/{rel_path}");
            match http_get_bytes(agent, &url) {
                Ok(raw) => {
                    println!("Get: {url}");
                    if let Some(expected) = release_hashes.get(rel_path) {
                        verify_sha256_bytes(&raw, expected, &url)?;
                    }
                    let plain = decompress_by_name(rel_path, &raw)?;
                    write_cached_list(
                        config,
                        &source.uri,
                        &source.suite,
                        Some(comp),
                        &config.arch,
                        &plain,
                    )?;
                    fetched += 1;
                    downloaded = true;
                    break;
                }
                Err(_) => continue,
            }
        }

        if !downloaded {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "could not fetch Packages index for {}/{} (arch {})",
                    source.suite, comp, config.arch
                ),
            ));
        }
    }

    Ok(fetched)
}

fn write_cached_list(
    config: &AptConfig,
    base_uri: &str,
    suite: &str,
    component: Option<&str>,
    arch: &str,
    plain_packages: &[u8],
) -> io::Result<()> {
    let fname = sanitize_list_name(base_uri, suite, component, arch);
    let dst = config.lists_dir().join(fname);
    let mut file = File::create(&dst)?;
    // Store the base URI in a leading comment header so `load_index` knows where to download `.deb`s.
    writeln!(file, "# X-RustBox-Base-URI: {base_uri}")?;
    file.write_all(plain_packages)?;
    Ok(())
}

/// Load all cached `Packages` lists from `/var/lib/apt/lists/` into a unified [`PackageIndex`].
pub fn load_index(config: &AptConfig) -> io::Result<PackageIndex> {
    let mut index = PackageIndex::default();
    let lists_dir = config.lists_dir();
    if !lists_dir.is_dir() {
        return Ok(index);
    }

    let mut files: Vec<PathBuf> = fs::read_dir(&lists_dir)?
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_Packages"))
        })
        .collect();
    files.sort();

    for path in files {
        let content = fs::read_to_string(&path)?;
        let base_uri = content
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("# X-RustBox-Base-URI:"))
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .unwrap_or_else(|| "http://deb.debian.org/debian".to_string());

        for stanza in parse_stanzas(&content) {
            let Some(package) = stanza.get("Package").map(str::to_string) else {
                continue;
            };
            let Some(version) = stanza.get("Version").map(str::to_string) else {
                continue;
            };
            let Some(filename) = stanza.get("Filename").map(str::to_string) else {
                continue;
            };
            let architecture = stanza.get("Architecture").unwrap_or("all").to_string();
            if architecture != "all" && architecture != config.arch {
                continue;
            }

            let entry = PackageEntry {
                package,
                version,
                architecture,
                filename,
                sha256: stanza.get("SHA256").map(str::to_string),
                size: stanza
                    .get("Size")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0),
                depends: stanza.get("Depends").unwrap_or("").to_string(),
                pre_depends: stanza.get("Pre-Depends").unwrap_or("").to_string(),
                provides: stanza
                    .get("Provides")
                    .map(parse_provides)
                    .unwrap_or_default(),
                essential: stanza
                    .get("Essential")
                    .is_some_and(|v| v.eq_ignore_ascii_case("yes")),
                section: stanza.get("Section").unwrap_or("misc").to_string(),
                description: stanza.get("Description").unwrap_or("").to_string(),
                base_uri: base_uri.clone(),
                raw: stanza,
            };
            index.insert(entry);
        }
    }

    Ok(index)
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
    let bytes = http_get_bytes(&agent, &url)?;

    if let Some(ref expected) = pkg.sha256 {
        verify_sha256_bytes(&bytes, expected, &url)?;
    }

    let tmp = cache_path.with_extension("deb.part");
    fs::write(&tmp, &bytes)?;
    fs::rename(&tmp, &cache_path)?;
    Ok(cache_path)
}

/// A single package/file match returned by `apt search --bin` or `apt search --file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMatch {
    pub package: String,
    pub path: String,
    pub exact: bool,
}

/// Returns `true` if at least one cached `Contents-*` file exists in `/var/lib/apt/lists/`.
pub fn has_cached_contents(config: &AptConfig) -> bool {
    let Ok(rd) = fs::read_dir(config.lists_dir()) else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.contains("_Contents-"))
    })
}

/// Download and cache compressed `Contents-<arch>.gz` (and `Contents-all.gz`) indices
/// from configured `deb` sources into `/var/lib/apt/lists/`.
///
/// Files are stored compressed so disk usage stays small (~12 MB instead of ~400 MB)
/// and searched via streaming decompression in O(1) memory.
pub fn update_contents(config: &AptConfig) -> io::Result<usize> {
    let sources = load_sources(config)?;
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no 'deb' repositories found in '{}' or '{}'",
                config.sources_list().display(),
                config.sources_list_dir().display()
            ),
        ));
    }

    fs::create_dir_all(config.lists_dir())?;
    let agent = config.http_agent();
    let mut fetched = 0usize;

    for source in &sources {
        if !source.matches_arch(&config.arch) || source.is_flat() {
            continue;
        }
        let dist_base = format!("{}/dists/{}", source.uri, source.suite);
        let release_text = match http_get_bytes(&agent, &format!("{dist_base}/InRelease")) {
            Ok(bytes) => strip_pgp_clearsign(&String::from_utf8_lossy(&bytes)),
            Err(_) => match http_get_bytes(&agent, &format!("{dist_base}/Release")) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => continue,
            },
        };
        let release_hashes = parse_release_sha256(&release_text);

        // Build candidate relative paths for component-level and suite-level Contents files.
        let mut candidate_groups: Vec<Vec<String>> = Vec::new();
        for comp in &source.components {
            candidate_groups.push(vec![
                format!("{comp}/Contents-{}.gz", config.arch),
                format!("{comp}/Contents-{}.xz", config.arch),
            ]);
            candidate_groups.push(vec![
                format!("{comp}/Contents-all.gz"),
                format!("{comp}/Contents-all.xz"),
            ]);
        }
        // Fallback for repositories that publish suite-level Contents-<arch>.gz.
        candidate_groups.push(vec![
            format!("Contents-{}.gz", config.arch),
            format!("Contents-{}.xz", config.arch),
        ]);

        for group in candidate_groups {
            for rel_path in group {
                if !release_hashes.is_empty() && !release_hashes.contains_key(&rel_path) {
                    continue;
                }
                let url = format!("{dist_base}/{rel_path}");
                match http_get_bytes(&agent, &url) {
                    Ok(raw) => {
                        println!("Get: {url} [{}]", format_size(raw.len() as u64));
                        if let Some(expected) = release_hashes.get(&rel_path) {
                            verify_sha256_bytes(&raw, expected, &url)?;
                        }
                        let dst_name = sanitize_contents_name(&source.uri, &source.suite, &rel_path);
                        let dst = config.lists_dir().join(dst_name);
                        let tmp = dst.with_extension("part");
                        fs::write(&tmp, &raw)?;
                        fs::rename(&tmp, &dst)?;
                        fetched += 1;
                        break;
                    }
                    Err(_) => continue,
                }
            }
        }
    }

    Ok(fetched)
}

/// Stream-search cached `Contents-*` indices (and locally installed dpkg `.list` files)
/// for packages providing a matching executable (`bin_only == true`) or file path (`bin_only == false`).
pub fn search_contents(
    config: &AptConfig,
    query: &str,
    bin_only: bool,
) -> io::Result<Vec<ContentMatch>> {
    let needle = query.trim().trim_start_matches('/');
    if needle.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut results: Vec<ContentMatch> = Vec::new();

    // 1. Search cached repository `Contents-*` files (streaming decompression).
    let lists_dir = config.lists_dir();
    if lists_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&lists_dir)?
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("_Contents-"))
            })
            .collect();
        files.sort();

        for path in files {
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.ends_with(".gz") {
                let file = File::open(&path)?;
                let reader = BufReader::new(GzDecoder::new(file));
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            } else if fname.ends_with(".xz") {
                let raw = fs::read(&path)?;
                let plain = decompress_by_name(fname, &raw)?;
                let reader = BufReader::new(io::Cursor::new(plain));
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            } else {
                let file = File::open(&path)?;
                let reader = BufReader::new(file);
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            }
        }
    }

    // 2. Also search locally installed packages (`/var/lib/dpkg/info/*.list`).
    if let Ok(db) = DpkgDb::load(config) {
        for inst in db.all() {
            if let Ok(files) = db.list_files(config, &inst.name) {
                for f in files {
                    let rel = f.trim_start_matches('/');
                    if let Some(exact) = match_content_path(rel, needle, bin_only) {
                        let abs = format!("/{rel}");
                        if seen.insert((inst.name.clone(), abs.clone())) {
                            results.push(ContentMatch {
                                package: inst.name.clone(),
                                path: abs,
                                exact,
                            });
                        }
                    }
                }
            }
        }
    }

    // Rank exact matches first, then sort by package name and path.
    results.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| a.package.cmp(&b.package))
            .then_with(|| a.path.cmp(&b.path))
    });

    Ok(results)
}

/// Find and rank packages providing executable `bin_name` (used by `apt command-not-found`).
///
/// Ranking prefers:
/// 1. Package name identical to `bin_name` (e.g. `vim`, `jq`, `curl`)
/// 2. Exact binary path match (e.g. `/usr/sbin/ifconfig` -> `net-tools`)
/// 3. Standard/non-GUI/non-debug packages over `-gtk*`/`-dbg`/`-dev`/`-tiny`/`-traditional` variants
pub fn resolve_binary_packages(config: &AptConfig, bin_name: &str) -> io::Result<Vec<ContentMatch>> {
    let mut matches = search_contents(config, bin_name, true)?;
    matches.sort_by(|a, b| {
        binary_match_rank(a, bin_name)
            .cmp(&binary_match_rank(b, bin_name))
            .then_with(|| a.package.len().cmp(&b.package.len()))
            .then_with(|| a.package.cmp(&b.package))
            .then_with(|| a.path.cmp(&b.path))
    });

    // Deduplicate by package name, keeping the highest-ranked path per package.
    let mut seen_pkgs = BTreeSet::new();
    matches.retain(|m| seen_pkgs.insert(m.package.clone()));
    Ok(matches)
}

fn binary_match_rank(m: &ContentMatch, bin_name: &str) -> (u8, u8) {
    let is_secondary_variant = m.package.ends_with("-dbg")
        || m.package.ends_with("-dev")
        || m.package.ends_with("-tiny")
        || m.package.ends_with("-nox")
        || m.package.ends_with("-athena")
        || m.package.ends_with("-traditional")
        || m.package.contains("-gtk");

    let primary = if m.package == bin_name {
        0
    } else if m.exact && !is_secondary_variant {
        1
    } else if m.exact {
        2
    } else if !is_secondary_variant {
        3
    } else {
        4
    };
    let secondary = u8::from(is_secondary_variant);
    (primary, secondary)
}

fn scan_contents_reader<R: BufRead>(
    mut reader: R,
    needle: &str,
    bin_only: bool,
    seen: &mut BTreeSet<(String, String)>,
    results: &mut Vec<ContentMatch>,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }

        // Fast pre-filter for `--bin`: skip 95%+ of non-executable lines with zero allocations.
        if bin_only && !is_bin_prefix(trimmed) {
            continue;
        }

        // Split from the right so paths stay intact and the package list is the final token.
        let Some((raw_path, pkg_col)) = rsplit_whitespace_once(trimmed) else {
            continue;
        };
        if raw_path == "FILE" && pkg_col == "LOCATION" {
            continue;
        }

        let rel_path = raw_path.trim_start_matches('/');
        let Some(exact) = match_content_path(rel_path, needle, bin_only) else {
            continue;
        };

        let abs_path = format!("/{rel_path}");
        for item in pkg_col.split(',') {
            let pkg = item.rsplit('/').next().unwrap_or(item).trim();
            if pkg.is_empty() {
                continue;
            }
            if seen.insert((pkg.to_string(), abs_path.clone())) {
                results.push(ContentMatch {
                    package: pkg.to_string(),
                    path: abs_path.clone(),
                    exact,
                });
            }
        }
    }
    Ok(())
}

fn is_bin_prefix(path: &str) -> bool {
    path.starts_with("bin/")
        || path.starts_with("sbin/")
        || path.starts_with("usr/bin/")
        || path.starts_with("usr/sbin/")
        || path.starts_with("usr/games/")
}

fn match_content_path(rel_path: &str, needle: &str, bin_only: bool) -> Option<bool> {
    if bin_only {
        if !is_bin_prefix(rel_path) {
            return None;
        }
        if needle.contains('/') {
            return if rel_path == needle || rel_path.ends_with(&format!("/{needle}")) {
                Some(true)
            } else if rel_path.contains(needle) {
                Some(false)
            } else {
                None
            };
        }
        let base = rel_path.rsplit('/').next()?;
        if base == needle {
            return Some(true);
        }
        // Match Debian alternative variants like `vim.basic`, `vim.tiny`, `nc.openbsd`, `python3.11`.
        if let Some(rest) = base.strip_prefix(needle)
            && rest.starts_with('.')
        {
            return Some(false);
        }
        None
    } else {
        let lower_path = rel_path.to_ascii_lowercase();
        let lower_needle = needle.to_ascii_lowercase();
        if lower_path == lower_needle || lower_path.ends_with(&format!("/{lower_needle}")) {
            Some(true)
        } else if lower_path.contains(&lower_needle) {
            Some(false)
        } else {
            None
        }
    }
}

fn rsplit_whitespace_once(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_end();
    let idx = trimmed.rfind(|c: char| c.is_ascii_whitespace())?;
    let left = trimmed[..idx].trim_end();
    let right = &trimmed[idx + 1..];
    if left.is_empty() || right.is_empty() {
        None
    } else {
        Some((left, right))
    }
}

fn http_get_bytes(agent: &ureq::Agent, url: &str) -> io::Result<Vec<u8>> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| io::Error::other(format!("HTTP GET '{url}' failed: {e}")))?;

    let mut reader = resp.into_body().into_reader();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    Ok(buf)
}

fn parse_release_sha256(release_text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for stanza in parse_stanzas(release_text) {
        if let Some(sha_block) = stanza.get("SHA256") {
            for line in sha_block.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 {
                    map.insert(parts[2].to_string(), parts[0].to_string());
                }
            }
        }
    }
    map
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

fn verify_sha256_bytes(data: &[u8], expected: &str, label: &str) -> io::Result<()> {
    let actual = sha256_hex(data);
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("SHA256 mismatch for '{label}': expected {expected}, got {actual}"),
        ));
    }
    Ok(())
}

fn verify_sha256_file(path: &Path, expected: &str) -> io::Result<()> {
    let data = fs::read(path)?;
    verify_sha256_bytes(&data, expected, &path.display().to_string())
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
