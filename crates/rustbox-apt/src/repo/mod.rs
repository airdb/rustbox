//! APT repository metadata sync (`apt update`), cached index loading, Contents search,
//! and `.deb` downloading.

mod contents;
mod download;
mod index;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use crate::config::AptConfig;
use crate::deb822::{compare_versions, strip_pgp_clearsign};
use crate::pgp;
use crate::sources::{SourceEntry, load_sources, sanitize_list_name};

pub use contents::{
    ContentMatch, has_cached_contents, lookup_well_known_command, resolve_binary_packages,
    search_contents, update_contents, update_contents_filtered,
};
pub use download::{download_deb, format_size, sha256_hex};
pub use index::{
    count_indexed_packages, find_outdated_packages, find_raw_stanzas, has_cached_index,
    has_package_in_index, list_available_packages, load_bootstrap_targets, load_index,
    load_index_for_targets, search_packages_streaming,
};

use download::{
    ReleaseInfo, by_hash_rel_path, check_release_valid_until, decompress_file_to_writer,
    http_download_to_file_with_retry, http_get_bytes, is_local_fs_error, parse_release_info,
};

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

    let mut errors = Vec::new();
    for ext in ["Packages.xz", "Packages.gz", "Packages"] {
        let url = format!("{prefix}/{ext}");
        let tmp_dl = config.lists_dir().join(format!(".dl-{ext}.part"));
        match http_download_to_file_with_retry(agent, &url, &tmp_dl, None, 3) {
            Ok(_) => {
                println!("Get: {url}");
                let res = write_cached_list_from_file(
                    config,
                    &source.uri,
                    &source.suite,
                    None,
                    &config.arch,
                    ext,
                    &tmp_dl,
                );
                let _ = fs::remove_file(&tmp_dl);
                res?;
                return Ok(1);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_dl);
                if is_local_fs_error(&e) {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("cannot write to '{}': {e}", config.lists_dir().display()),
                    ));
                }
                errors.push(format!("{ext}: {e}"));
            }
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "failed to fetch Packages index from flat repo '{prefix}': {}",
            errors.join("; ")
        ),
    ))
}

/// Fetch and verify `InRelease` (or `Release` + `Release.gpg`) for a dist source,
/// checking OpenPGP signatures (when trusted keys are present or required) and `Valid-Until`.
fn fetch_verified_release(
    config: &AptConfig,
    agent: &ureq::Agent,
    source: &SourceEntry,
    log_get: bool,
) -> io::Result<ReleaseInfo> {
    let dist_base = format!("{}/dists/{}", source.uri, source.suite);

    // Load trusted OpenPGP keyring (if present or explicitly required via `[signed-by=...]` / `RUSTBOX_APT_REQUIRE_PGP=1`).
    let verify_keys = if config.allow_unauthenticated || source.trusted {
        None
    } else {
        let (keys, required) = pgp::load_keyring_for_source(config, source)
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e.0))?;
        if required && keys.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "PGP verification required for '{dist_base}' but no trusted keys were found in /etc/apt/trusted.gpg.d or /usr/share/keyrings"
                ),
            ));
        }
        if keys.is_empty() {
            eprintln!(
                "W: No trusted OpenPGP keyring found for '{dist_base}'; proceeding without signature verification (install debian-archive-keyring or set RUSTBOX_APT_REQUIRE_PGP=1)."
            );
            None
        } else {
            Some(keys)
        }
    };

    // Try `InRelease` first, fall back to `Release` (+ `Release.gpg` when verifying).
    let release_text = match http_get_bytes(agent, &format!("{dist_base}/InRelease")) {
        Ok(bytes) => {
            if let Some(ref keys) = verify_keys {
                let verified = pgp::verify_inrelease(&bytes, keys).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "PGP signature verification failed for '{dist_base}/InRelease': {e}"
                        ),
                    )
                })?;
                if config.verbose {
                    println!(
                        "Verified: {dist_base}/InRelease (OpenPGP key {})",
                        verified.key_id_hex()
                    );
                }
            }
            if log_get {
                println!("Get: {dist_base}/InRelease");
            }
            strip_pgp_clearsign(&String::from_utf8_lossy(&bytes))
        }
        Err(_) => {
            let rel_url = format!("{dist_base}/Release");
            let bytes = http_get_bytes(agent, &rel_url)?;
            if let Some(ref keys) = verify_keys {
                let sig_url = format!("{dist_base}/Release.gpg");
                let sig_bytes = http_get_bytes(agent, &sig_url).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("cannot fetch detached PGP signature '{sig_url}': {e}"),
                    )
                })?;
                let verified = pgp::verify_detached_release(&bytes, &sig_bytes, keys).map_err(
                    |e| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("PGP signature verification failed for '{rel_url}': {e}"),
                        )
                    },
                )?;
                if config.verbose {
                    println!("Verified: {rel_url} (OpenPGP key {})", verified.key_id_hex());
                }
            }
            if log_get {
                println!("Get: {rel_url}");
            }
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };

    let release_info = parse_release_info(&release_text);
    if !config.allow_unauthenticated && !source.trusted {
        check_release_valid_until(&release_info, &dist_base)?;
    }
    Ok(release_info)
}

fn update_dist_source(
    config: &AptConfig,
    agent: &ureq::Agent,
    source: &SourceEntry,
) -> io::Result<usize> {
    let dist_base = format!("{}/dists/{}", source.uri, source.suite);
    let release_info = fetch_verified_release(config, agent, source, true)?;
    let release_hashes = &release_info.sha256;
    let mut fetched = 0usize;

    for comp in &source.components {
        // Prefer `.xz`, then `.gz`, then uncompressed `Packages`.
        let candidates = [
            format!("{comp}/binary-{}/Packages.xz", config.arch),
            format!("{comp}/binary-{}/Packages.gz", config.arch),
            format!("{comp}/binary-{}/Packages", config.arch),
        ];

        let mut downloaded = false;
        let mut errors: Vec<String> = Vec::new();
        for rel_path in &candidates {
            // If Release lists files, skip formats not listed to avoid needless 404s.
            if !release_hashes.is_empty() && !release_hashes.contains_key(rel_path) {
                continue;
            }
            let expected_hash = release_hashes.get(rel_path).map(String::as_str);
            let tmp_dl = config
                .lists_dir()
                .join(format!(".dl-{comp}-{}.part", config.arch));

            // When the repository advertises `Acquire-By-Hash: yes`, prefer `by-hash/SHA256/<hash>`
            // first to avoid CDN cache-drift SHA256 mismatches during mirror sync windows.
            let mut urls = Vec::with_capacity(2);
            if release_info.acquire_by_hash
                && let Some(hash) = expected_hash
                && let Some(by_hash) = by_hash_rel_path(rel_path, hash)
            {
                urls.push(format!("{dist_base}/{by_hash}"));
            }
            urls.push(format!("{dist_base}/{rel_path}"));

            for url in &urls {
                match http_download_to_file_with_retry(agent, url, &tmp_dl, expected_hash, 3) {
                    Ok(_) => {
                        println!("Get: {url}");
                        let res = write_cached_list_from_file(
                            config,
                            &source.uri,
                            &source.suite,
                            Some(comp),
                            &config.arch,
                            rel_path,
                            &tmp_dl,
                        );
                        let _ = fs::remove_file(&tmp_dl);
                        res?;
                        fetched += 1;
                        downloaded = true;
                        break;
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_dl);
                        if is_local_fs_error(&e) {
                            return Err(io::Error::new(
                                e.kind(),
                                format!("cannot write to '{}': {e}", config.lists_dir().display()),
                            ));
                        }
                        errors.push(format!("{rel_path}: {e}"));
                    }
                }
            }
            if downloaded {
                break;
            }
        }

        if !downloaded {
            let detail = if errors.is_empty() {
                format!(
                    "not listed in InRelease/Release (available SHA256 entries: {})",
                    release_hashes.len()
                )
            } else {
                errors.join("; ")
            };
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "could not fetch Packages index for {}/{} (arch {}): {detail}",
                    source.suite, comp, config.arch
                ),
            ));
        }
    }

    Ok(fetched)
}

fn write_cached_list_from_file(
    config: &AptConfig,
    base_uri: &str,
    suite: &str,
    component: Option<&str>,
    arch: &str,
    ext_hint: &str,
    compressed_src: &Path,
) -> io::Result<()> {
    let fname = sanitize_list_name(base_uri, suite, component, arch);
    let dst = config.lists_dir().join(fname);
    let tmp = dst.with_extension("part");
    let mut writer = BufWriter::with_capacity(64 * 1024, File::create(&tmp)?);
    // Store the base URI in a leading comment header so streaming readers know where to download `.deb`s.
    writeln!(writer, "# X-RustBox-Base-URI: {base_uri}")?;
    decompress_file_to_writer(ext_hint, compressed_src, &mut writer)?;
    writer.flush()?;
    drop(writer);
    fs::rename(&tmp, &dst)?;
    Ok(())
}
