//! APT repository metadata sync (`apt update`), cached index loading, and `.deb` downloading.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::config::AptConfig;
use crate::db::{DpkgDb, parse_provides};
use crate::deb822::{Stanza, compare_versions, parse_stanzas, strip_pgp_clearsign};
use crate::pgp;
use crate::resolver::{
    BOOTSTRAP_BASIC_PACKAGES, BOOTSTRAP_EXCLUDED_PACKAGES, BOOTSTRAP_MIN_PACKAGES,
    BOOTSTRAP_NETWORK_PACKAGES, BootstrapOptions, parse_depends,
};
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

fn update_dist_source(
    config: &AptConfig,
    agent: &ureq::Agent,
    source: &SourceEntry,
) -> io::Result<usize> {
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
        if keys.is_empty() { None } else { Some(keys) }
    };

    // Try `InRelease` first, fall back to `Release` (+ `Release.gpg` when verifying).
    let release_text = match http_get_bytes(agent, &format!("{dist_base}/InRelease")) {
        Ok(bytes) => {
            if let Some(ref keys) = verify_keys {
                let verified = pgp::verify_inrelease(&bytes, keys).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("PGP signature verification failed for '{dist_base}/InRelease': {e}"),
                    )
                })?;
                if config.verbose {
                    println!(
                        "Verified: {dist_base}/InRelease (OpenPGP key {})",
                        verified.key_id_hex()
                    );
                }
            }
            println!("Get: {dist_base}/InRelease");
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
                let verified = pgp::verify_detached_release(&bytes, &sig_bytes, keys).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("PGP signature verification failed for '{rel_url}': {e}"),
                    )
                })?;
                if config.verbose {
                    println!(
                        "Verified: {rel_url} (OpenPGP key {})",
                        verified.key_id_hex()
                    );
                }
            }
            println!("Get: {rel_url}");
            String::from_utf8_lossy(&bytes).into_owned()
        }
    };

    let release_info = parse_release_info(&release_text);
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
            let tmp_dl = config.lists_dir().join(format!(".dl-{comp}-{}.part", config.arch));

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

fn decompress_file_to_writer<W: Write>(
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
        lzma_rs::xz_decompress(&mut reader, writer)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("xz decode error: {e}")))?;
    } else if name_hint.ends_with(".zst") {
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(BufReader::with_capacity(64 * 1024, file))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("zstd decode error: {e}")))?;
        io::copy(&mut decoder, writer)?;
    } else {
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        io::copy(&mut reader, writer)?;
    }
    Ok(())
}

fn list_package_files(config: &AptConfig) -> io::Result<Vec<PathBuf>> {
    let lists_dir = config.lists_dir();
    if !lists_dir.is_dir() {
        return Ok(Vec::new());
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
    Ok(files)
}

/// Returns `true` if at least one non-empty cached `*_Packages` list exists in `/var/lib/apt/lists/`.
pub fn has_cached_index(config: &AptConfig) -> bool {
    let Ok(files) = list_package_files(config) else {
        return false;
    };
    files
        .into_iter()
        .any(|p| fs::metadata(&p).is_ok_and(|m| m.len() > 0))
}

/// Count available packages for `config.arch` by streaming `*_Packages` files in O(1) RAM.
pub fn count_indexed_packages(config: &AptConfig) -> io::Result<usize> {
    let mut count = 0usize;
    stream_slim_packages(config, false, |_| {
        count += 1;
    })?;
    Ok(count)
}

/// Load all cached `Packages` lists from `/var/lib/apt/lists/` into a [`PackageIndex`] via streaming I/O.
pub fn load_index(config: &AptConfig) -> io::Result<PackageIndex> {
    let mut index = PackageIndex::default();
    stream_slim_packages(config, false, |entry| {
        index.insert(entry);
    })?;
    Ok(index)
}

/// Load ONLY the packages needed to install `targets` and their transitive dependencies
/// by iteratively streaming `*_Packages` files in O(1) RAM per pass.
///
/// Reduces peak memory on small containers (e.g. 64–128 MB sandboxes) from ~250 MB to < 2 MB.
pub fn load_index_for_targets(
    config: &AptConfig,
    targets: &[String],
    db: &DpkgDb,
    reinstall: bool,
) -> io::Result<PackageIndex> {
    let mut index = PackageIndex::default();
    let mut needed: HashSet<String> = HashSet::new();
    for t in targets {
        if reinstall || !db.is_installed(t) {
            needed.insert(t.clone());
        }
    }
    if needed.is_empty() {
        return Ok(index);
    }

    let mut unresolvable: HashSet<String> = HashSet::new();
    let mut expanded_pkgs: HashSet<String> = HashSet::new();

    for _round in 0..24 {
        let missing: HashSet<String> = needed
            .iter()
            .filter(|name| {
                !unresolvable.contains(*name)
                    && !index.packages.contains_key(*name)
                    && !index.providers.contains_key(*name)
            })
            .cloned()
            .collect();

        if missing.is_empty() {
            break;
        }

        // Single streaming pass over all `*_Packages` files, keeping only stanzas that
        // match a missing package name or provide a missing virtual package.
        stream_slim_packages_filtered(config, &missing, |entry| {
            index.insert(entry);
        })?;

        for name in &missing {
            if !index.packages.contains_key(name) && !index.providers.contains_key(name) {
                unresolvable.insert(name.clone());
            }
        }

        let mut added_any = false;
        let current_pkgs: Vec<String> = index
            .packages
            .keys()
            .filter(|k| !expanded_pkgs.contains(*k))
            .cloned()
            .collect();

        for pkg_name in current_pkgs {
            expanded_pkgs.insert(pkg_name.clone());
            let Some(entry) = index.packages.get(&pkg_name) else {
                continue;
            };
            for dep_field in [&entry.pre_depends, &entry.depends] {
                for group in parse_depends(dep_field) {
                    // Skip dependency groups already satisfied by installed packages or built-in dpkg.
                    if group.iter().any(|alt| {
                        alt.name == "dpkg" || db.find_provider(&alt.name).is_some()
                    }) {
                        continue;
                    }
                    for alt in group {
                        if needed.insert(alt.name) {
                            added_any = true;
                        }
                    }
                }
            }
        }

        if !added_any {
            break;
        }
    }

    Ok(index)
}

/// Compute bootstrap package names in a single O(1)-RAM streaming pass over `*_Packages`.
pub fn load_bootstrap_targets(config: &AptConfig, opts: BootstrapOptions) -> io::Result<Vec<String>> {
    let include_min = opts.full || opts.min || (!opts.basic && !opts.network);
    let include_basic = opts.full || opts.basic;
    let include_network = opts.full || opts.network;

    let mut wanted_fixed: HashSet<&'static str> = HashSet::new();
    if include_min {
        wanted_fixed.extend(BOOTSTRAP_MIN_PACKAGES.iter().copied());
    }
    if include_basic {
        wanted_fixed.extend(BOOTSTRAP_BASIC_PACKAGES.iter().copied());
    }
    if include_network {
        wanted_fixed.extend(BOOTSTRAP_NETWORK_PACKAGES.iter().copied());
        wanted_fixed.insert("dnsutils");
    }
    if opts.full {
        wanted_fixed.extend(["libc-bin", "perl-base", "ncurses-bin"]);
    }

    let mut present_fixed: HashSet<String> = HashSet::new();
    let mut essentials: BTreeSet<String> = BTreeSet::new();

    stream_slim_packages(config, false, |entry| {
        if wanted_fixed.contains(entry.package.as_str()) {
            present_fixed.insert(entry.package.clone());
        }
        if opts.full
            && entry.essential
            && !BOOTSTRAP_EXCLUDED_PACKAGES.contains(&entry.package.as_str())
        {
            essentials.insert(entry.package);
        }
    })?;

    let mut pkgs = Vec::new();
    let mut push_if_present = |name: &str| {
        if present_fixed.contains(name) && !pkgs.iter().any(|p| p == name) {
            pkgs.push(name.to_string());
        }
    };

    if include_min {
        for &name in BOOTSTRAP_MIN_PACKAGES {
            push_if_present(name);
        }
    }
    if include_basic {
        for &name in BOOTSTRAP_BASIC_PACKAGES {
            push_if_present(name);
        }
    }
    if include_network {
        for &name in BOOTSTRAP_NETWORK_PACKAGES {
            if name == "bind9-dnsutils" && !present_fixed.contains(name) {
                push_if_present("dnsutils");
            } else {
                push_if_present(name);
            }
        }
    }
    if opts.full {
        for extra in ["libc-bin", "perl-base", "ncurses-bin"] {
            push_if_present(extra);
        }
        for ess in essentials {
            if !pkgs.contains(&ess) {
                pkgs.push(ess);
            }
        }
    }

    Ok(pkgs)
}

/// Stream-search `*_Packages` by package name or description in O(1) RAM (deduplicated by highest version).
pub fn search_packages_streaming(
    config: &AptConfig,
    needle_lower: &str,
) -> io::Result<Vec<(String, String, String, String)>> {
    let mut matches: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    stream_slim_packages(config, true, |entry| {
        if entry.package.to_ascii_lowercase().contains(needle_lower)
            || entry.description.to_ascii_lowercase().contains(needle_lower)
        {
            let summary = entry.description.lines().next().unwrap_or("").to_string();
            let replace = match matches.get(&entry.package) {
                None => true,
                Some((_, ver, _)) => {
                    compare_versions(&entry.version, ver) == std::cmp::Ordering::Greater
                }
            };
            if replace {
                matches.insert(entry.package, (entry.architecture, entry.version, summary));
            }
        }
    })?;
    Ok(matches
        .into_iter()
        .map(|(pkg, (arch, ver, summary))| (pkg, arch, ver, summary))
        .collect())
}

/// Stream `*_Packages` and extract full Deb822 [`Stanza`]s ONLY for the requested package names.
pub fn find_raw_stanzas(config: &AptConfig, names: &[String]) -> io::Result<BTreeMap<String, Stanza>> {
    let targets: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut best: BTreeMap<String, (String, Stanza)> = BTreeMap::new();
    if targets.is_empty() {
        return Ok(BTreeMap::new());
    }

    for path in list_package_files(config)? {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(&path)?);
        let mut line = String::new();
        let mut stanza_buf = String::new();
        let mut cur_pkg = String::new();
        let mut cur_arch = String::new();
        let mut cur_ver = String::new();

        let flush = |buf: &mut String,
                     pkg: &mut String,
                     arch: &mut String,
                     ver: &mut String,
                     best: &mut BTreeMap<String, (String, Stanza)>| {
            if !pkg.is_empty()
                && targets.contains(pkg.as_str())
                && (arch.is_empty() || arch == "all" || arch == &config.arch)
                && let Some(stanza) = parse_stanzas(buf).into_iter().next()
            {
                let replace = match best.get(pkg.as_str()) {
                    None => true,
                    Some((existing_ver, _)) => {
                        compare_versions(ver, existing_ver) == std::cmp::Ordering::Greater
                    }
                };
                if replace {
                    best.insert(pkg.clone(), (ver.clone(), stanza));
                }
            }
            buf.clear();
            pkg.clear();
            arch.clear();
            ver.clear();
        };

        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                flush(&mut stanza_buf, &mut cur_pkg, &mut cur_arch, &mut cur_ver, &mut best);
                break;
            }
            if line.starts_with('#') && stanza_buf.is_empty() {
                continue;
            }
            if line.trim().is_empty() {
                flush(&mut stanza_buf, &mut cur_pkg, &mut cur_arch, &mut cur_ver, &mut best);
                continue;
            }
            if let Some(v) = line.strip_prefix("Package:") {
                cur_pkg.clear();
                cur_pkg.push_str(v.trim());
            } else if let Some(v) = line.strip_prefix("Architecture:") {
                cur_arch.clear();
                cur_arch.push_str(v.trim());
            } else if let Some(v) = line.strip_prefix("Version:") {
                cur_ver.clear();
                cur_ver.push_str(v.trim());
            }
            if cur_pkg.is_empty() || targets.contains(cur_pkg.as_str()) {
                stanza_buf.push_str(&line);
            }
        }
    }

    Ok(best.into_iter().map(|(k, (_, s))| (k, s)).collect())
}

/// Stream `*_Packages` to find installed packages that have newer versions available in O(installed) RAM.
pub fn find_outdated_packages(
    config: &AptConfig,
    db: &DpkgDb,
) -> io::Result<Vec<(String, String, String, String)>> {
    let installed: BTreeMap<String, String> = db
        .all()
        .filter(|p| p.is_installed())
        .map(|p| (p.name.clone(), p.version.clone()))
        .collect();
    if installed.is_empty() {
        return Ok(Vec::new());
    }

    let mut best_avail: BTreeMap<String, (String, String)> = BTreeMap::new();
    let filter: HashSet<String> = installed.keys().cloned().collect();
    stream_slim_packages_filtered(config, &filter, |entry| {
        if installed.contains_key(&entry.package) {
            let replace = match best_avail.get(&entry.package) {
                None => true,
                Some((v, _)) => compare_versions(&entry.version, v) == std::cmp::Ordering::Greater,
            };
            if replace {
                best_avail.insert(entry.package, (entry.version, entry.architecture));
            }
        }
    })?;

    let mut outdated = Vec::new();
    for (name, cur_ver) in installed {
        if let Some((avail_ver, arch)) = best_avail.get(&name)
            && compare_versions(avail_ver, &cur_ver) == std::cmp::Ordering::Greater
        {
            outdated.push((name, cur_ver, avail_ver.clone(), arch.clone()));
        }
    }
    Ok(outdated)
}

/// Stream `*_Packages` and collect compact `(version, arch, essential)` tuples for `apt list`.
pub fn list_available_packages(
    config: &AptConfig,
    essential_only: bool,
) -> io::Result<BTreeMap<String, (String, String, bool)>> {
    let mut map: BTreeMap<String, (String, String, bool)> = BTreeMap::new();
    stream_slim_packages(config, false, |entry| {
        if essential_only && !entry.essential {
            return;
        }
        let replace = match map.get(&entry.package) {
            None => true,
            Some((v, _, _)) => compare_versions(&entry.version, v) == std::cmp::Ordering::Greater,
        };
        if replace {
            map.insert(
                entry.package,
                (entry.version, entry.architecture, entry.essential),
            );
        }
    })?;
    Ok(map)
}

#[derive(Default)]
struct SlimBuilder {
    package: String,
    version: String,
    architecture: String,
    filename: String,
    sha256: String,
    size: u64,
    depends: String,
    pre_depends: String,
    provides_raw: String,
    essential: bool,
    section: String,
    description: String,
    in_description: bool,
}

impl SlimBuilder {
    fn clear(&mut self) {
        self.package.clear();
        self.version.clear();
        self.architecture.clear();
        self.filename.clear();
        self.sha256.clear();
        self.size = 0;
        self.depends.clear();
        self.pre_depends.clear();
        self.provides_raw.clear();
        self.essential = false;
        self.section.clear();
        self.description.clear();
        self.in_description = false;
    }

    fn feed_line(&mut self, line: &str, include_description: bool) {
        let trimmed_end = line.trim_end_matches(['\r', '\n']);
        if trimmed_end.starts_with(' ') || trimmed_end.starts_with('\t') {
            if include_description && self.in_description {
                self.description.push('\n');
                self.description.push_str(trimmed_end.trim());
            }
            return;
        }
        self.in_description = false;
        let Some((key, val)) = trimmed_end.split_once(':') else {
            return;
        };
        let val = val.trim();
        match key {
            "Package" => {
                self.package.clear();
                self.package.push_str(val);
            }
            "Version" => {
                self.version.clear();
                self.version.push_str(val);
            }
            "Architecture" => {
                self.architecture.clear();
                self.architecture.push_str(val);
            }
            "Filename" => {
                self.filename.clear();
                self.filename.push_str(val);
            }
            "SHA256" => {
                self.sha256.clear();
                self.sha256.push_str(val);
            }
            "Size" => {
                self.size = val.parse::<u64>().unwrap_or(0);
            }
            "Depends" => {
                self.depends.clear();
                self.depends.push_str(val);
            }
            "Pre-Depends" => {
                self.pre_depends.clear();
                self.pre_depends.push_str(val);
            }
            "Provides" => {
                self.provides_raw.clear();
                self.provides_raw.push_str(val);
            }
            "Essential" => {
                self.essential = val.eq_ignore_ascii_case("yes");
            }
            "Section" if include_description => {
                self.section.clear();
                self.section.push_str(val);
            }
            "Description" if include_description => {
                self.description.clear();
                self.description.push_str(val);
                self.in_description = true;
            }
            _ => {}
        }
    }

    fn build_if_valid(&self, target_arch: &str, base_uri: &str) -> Option<PackageEntry> {
        if self.package.is_empty() || self.version.is_empty() || self.filename.is_empty() {
            return None;
        }
        let arch = if self.architecture.is_empty() {
            "all"
        } else {
            self.architecture.as_str()
        };
        if arch != "all" && arch != target_arch {
            return None;
        }
        let provides = if self.provides_raw.is_empty() {
            Vec::new()
        } else {
            parse_provides(&self.provides_raw)
        };
        Some(PackageEntry {
            package: self.package.clone(),
            version: self.version.clone(),
            architecture: arch.to_string(),
            filename: self.filename.clone(),
            sha256: (!self.sha256.is_empty()).then(|| self.sha256.clone()),
            size: self.size,
            depends: self.depends.clone(),
            pre_depends: self.pre_depends.clone(),
            provides,
            essential: self.essential,
            section: if self.section.is_empty() {
                String::new()
            } else {
                self.section.clone()
            },
            description: self.description.clone(),
            base_uri: base_uri.to_string(),
        })
    }

    fn matches_filter(&self, filter: &HashSet<String>) -> bool {
        if filter.contains(&self.package) {
            return true;
        }
        if !self.provides_raw.is_empty() {
            for prov in parse_provides(&self.provides_raw) {
                if filter.contains(&prov) {
                    return true;
                }
            }
        }
        false
    }
}

fn stream_slim_packages<F>(
    config: &AptConfig,
    include_description: bool,
    mut on_entry: F,
) -> io::Result<()>
where
    F: FnMut(PackageEntry),
{
    for path in list_package_files(config)? {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(&path)?);
        let mut line = String::new();
        let mut base_uri = "http://deb.debian.org/debian".to_string();
        let mut first_line = true;
        let mut builder = SlimBuilder::default();

        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                if let Some(entry) = builder.build_if_valid(&config.arch, &base_uri) {
                    on_entry(entry);
                }
                break;
            }
            if first_line {
                first_line = false;
                if let Some(uri) = line.strip_prefix("# X-RustBox-Base-URI:") {
                    base_uri = uri.trim().trim_end_matches('/').to_string();
                    continue;
                }
            }
            if line.trim().is_empty() {
                if let Some(entry) = builder.build_if_valid(&config.arch, &base_uri) {
                    on_entry(entry);
                }
                builder.clear();
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            builder.feed_line(&line, include_description);
        }
    }
    Ok(())
}

fn stream_slim_packages_filtered<F>(
    config: &AptConfig,
    filter: &HashSet<String>,
    mut on_entry: F,
) -> io::Result<()>
where
    F: FnMut(PackageEntry),
{
    if filter.is_empty() {
        return Ok(());
    }
    for path in list_package_files(config)? {
        let mut reader = BufReader::with_capacity(64 * 1024, File::open(&path)?);
        let mut line = String::new();
        let mut base_uri = "http://deb.debian.org/debian".to_string();
        let mut first_line = true;
        let mut builder = SlimBuilder::default();

        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                if builder.matches_filter(filter)
                    && let Some(entry) = builder.build_if_valid(&config.arch, &base_uri)
                {
                    on_entry(entry);
                }
                break;
            }
            if first_line {
                first_line = false;
                if let Some(uri) = line.strip_prefix("# X-RustBox-Base-URI:") {
                    base_uri = uri.trim().trim_end_matches('/').to_string();
                    continue;
                }
            }
            if line.trim().is_empty() {
                if builder.matches_filter(filter)
                    && let Some(entry) = builder.build_if_valid(&config.arch, &base_uri)
                {
                    on_entry(entry);
                }
                builder.clear();
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            builder.feed_line(&line, false);
        }
    }
    Ok(())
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
    if let Err(err) = http_download_to_file_with_retry(&agent, &url, &tmp, pkg.sha256.as_deref(), 3) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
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
            .is_some_and(|n| n.contains("_Contents-") && !n.ends_with(".part"))
    })
}

/// Fast O(1)-RAM check whether an exact `Package: <pkg_name>` exists in cached `*_Packages`.
pub fn has_package_in_index(config: &AptConfig, pkg_name: &str) -> bool {
    let Ok(files) = list_package_files(config) else {
        return false;
    };
    let needle = format!("Package: {pkg_name}");
    for path in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.trim_end_matches(['\r', '\n']) == needle {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Instant zero-network lookup table for common Linux / DevOps CLI commands -> Debian package.
pub fn lookup_well_known_command(bin_name: &str) -> Option<&'static str> {
    match bin_name {
        // Networking & DNS
        "ifconfig" | "netstat" | "arp" | "route" | "mii-tool" => Some("net-tools"),
        "ip" | "ss" | "tc" | "bridge" => Some("iproute2"),
        "dig" | "nslookup" | "host" => Some("dnsutils"),
        "ping" | "ping6" => Some("iputils-ping"),
        "nc" | "netcat" => Some("netcat-openbsd"),
        "curl" => Some("curl"),
        "wget" => Some("wget"),
        "traceroute" | "traceroute6" => Some("traceroute"),
        "mtr" => Some("mtr-tiny"),
        "tcpdump" => Some("tcpdump"),
        "nmap" => Some("nmap"),
        "socat" => Some("socat"),
        "whois" => Some("whois"),
        "ssh" | "scp" | "sftp" | "ssh-keygen" | "ssh-copy-id" => Some("openssh-client"),
        "sshd" => Some("openssh-server"),
        "rsync" => Some("rsync"),
        "iptables" | "ip6tables" => Some("iptables"),
        "ab" | "htpasswd" => Some("apache2-utils"),

        // Editors, pagers, and terminal tools
        "vim" | "vi" | "vimdiff" => Some("vim"),
        "nano" => Some("nano"),
        "less" => Some("less"),
        "tmux" => Some("tmux"),
        "screen" => Some("screen"),
        "htop" => Some("htop"),
        "top" | "pgrep" | "pkill" | "watch" | "sysctl" | "vmstat" => Some("procps"),
        "tree" => Some("tree"),
        "jq" => Some("jq"),
        "fzf" => Some("fzf"),
        "rg" => Some("ripgrep"),
        "batcat" => Some("bat"),
        "fdfind" => Some("fd-find"),
        "ag" => Some("silversearcher-ag"),

        // System diagnostics & core utilities
        "lsof" => Some("lsof"),
        "strace" => Some("strace"),
        "file" => Some("file"),
        "awk" | "mawk" => Some("mawk"),
        "gawk" => Some("gawk"),
        "diff" | "cmp" | "sdiff" => Some("diffutils"),
        "patch" => Some("patch"),
        "bc" | "dc" => Some("bc"),
        "openssl" => Some("openssl"),
        "gpg" | "gpg2" => Some("gnupg"),
        "sudo" => Some("sudo"),
        "man" => Some("man-db"),
        "crontab" => Some("cron"),
        "lsblk" | "blkid" | "mount" | "umount" | "fdisk" | "dmesg" | "setpriv" | "nsenter"
        | "unshare" | "flock" | "lscpu" => Some("util-linux"),
        "lspci" => Some("pciutils"),
        "lsusb" => Some("usbutils"),
        "tput" | "reset" => Some("ncurses-bin"),

        // Compression & archives
        "zip" => Some("zip"),
        "unzip" => Some("unzip"),
        "xz" | "unxz" | "xzcat" => Some("xz-utils"),
        "zstd" | "unzstd" | "zstdcat" => Some("zstd"),
        "bzip2" | "bunzip2" | "bzcat" => Some("bzip2"),
        "7z" => Some("p7zip-full"),

        // Development, runtimes, databases & servers
        "git" => Some("git"),
        "make" => Some("make"),
        "gcc" | "cc" => Some("gcc"),
        "g++" => Some("g++"),
        "clang" => Some("clang"),
        "cmake" => Some("cmake"),
        "pkg-config" => Some("pkg-config"),
        "python3" | "python" => Some("python3"),
        "pip3" | "pip" => Some("python3-pip"),
        "node" | "nodejs" => Some("nodejs"),
        "npm" => Some("npm"),
        "ruby" => Some("ruby"),
        "perl" => Some("perl"),
        "sqlite3" => Some("sqlite3"),
        "psql" => Some("postgresql-client"),
        "mysql" => Some("default-mysql-client"),
        "redis-cli" => Some("redis-tools"),
        "nginx" => Some("nginx"),
        "haproxy" => Some("haproxy"),
        _ => None,
    }
}

/// Download and cache compressed `Contents-<arch>.gz` (and `Contents-all.gz`) indices
/// from configured `deb` sources into `/var/lib/apt/lists/`.
///
/// Builds a lightweight plain-text `.binindex` sidecar (~200 KB) alongside each compressed
/// index so binary lookups finish in milliseconds without re-decompressing 10–40 MB of gzip.
pub fn update_contents(config: &AptConfig) -> io::Result<usize> {
    update_contents_filtered(config, true)
}

/// Synchronize `Contents` indices; set `include_all = false` to skip the ~32 MB `Contents-all.gz`
/// when only architecture-specific binary indices are needed.
pub fn update_contents_filtered(config: &AptConfig, include_all: bool) -> io::Result<usize> {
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
        let release_info = parse_release_info(&release_text);
        let release_hashes = &release_info.sha256;

        // Build candidate relative paths for component-level and suite-level Contents files.
        let mut candidate_groups: Vec<Vec<String>> = Vec::new();
        for comp in &source.components {
            candidate_groups.push(vec![
                format!("{comp}/Contents-{}.gz", config.arch),
                format!("{comp}/Contents-{}.xz", config.arch),
            ]);
            if include_all {
                candidate_groups.push(vec![
                    format!("{comp}/Contents-all.gz"),
                    format!("{comp}/Contents-all.xz"),
                ]);
            }
        }
        // Fallback for repositories that publish suite-level Contents-<arch>.gz.
        candidate_groups.push(vec![
            format!("Contents-{}.gz", config.arch),
            format!("Contents-{}.xz", config.arch),
        ]);

        for group in candidate_groups {
            let mut group_ok = false;
            for rel_path in group {
                if !release_hashes.is_empty() && !release_hashes.contains_key(&rel_path) {
                    continue;
                }
                let dst_name = sanitize_contents_name(&source.uri, &source.suite, &rel_path);
                let dst = config.lists_dir().join(dst_name);
                let tmp = dst.with_extension("part");
                let expected = release_hashes.get(&rel_path).map(String::as_str);

                let mut urls = Vec::with_capacity(2);
                if release_info.acquire_by_hash
                    && let Some(hash) = expected
                    && let Some(by_hash) = by_hash_rel_path(&rel_path, hash)
                {
                    urls.push(format!("{dist_base}/{by_hash}"));
                }
                urls.push(format!("{dist_base}/{rel_path}"));

                for url in &urls {
                    match http_download_to_file_with_retry(&agent, url, &tmp, expected, 3) {
                        Ok(nbytes) => {
                            println!("Get: {url} [{}]", format_size(nbytes));
                            fs::rename(&tmp, &dst)?;
                            let _ = build_bin_sidecar(&dst);
                            fetched += 1;
                            group_ok = true;
                            break;
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&tmp);
                            if is_local_fs_error(&e) {
                                return Err(io::Error::new(
                                    e.kind(),
                                    format!(
                                        "cannot write to '{}': {e}",
                                        config.lists_dir().display()
                                    ),
                                ));
                            }
                        }
                    }
                }
                if group_ok {
                    break;
                }
            }
        }
    }

    Ok(fetched)
}

fn bin_sidecar_path(contents_path: &Path) -> PathBuf {
    let mut name = contents_path.as_os_str().to_os_string();
    name.push(".binindex");
    PathBuf::from(name)
}

/// Extract only `bin/` / `sbin/` / `usr/bin/` / `usr/sbin/` lines into a tiny plain-text
/// `.binindex` sidecar (~200 KB) so binary lookups avoid re-decompressing 10–40 MB of gzip.
fn build_bin_sidecar(contents_path: &Path) -> io::Result<PathBuf> {
    let sidecar = bin_sidecar_path(contents_path);
    let tmp = sidecar.with_extension("binindex.part");
    let fname = contents_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let write_res = (|| -> io::Result<()> {
        let mut writer = BufWriter::with_capacity(64 * 1024, File::create(&tmp)?);
        if fname.ends_with(".gz") {
            let reader =
                BufReader::with_capacity(64 * 1024, GzDecoder::new(File::open(contents_path)?));
            copy_bin_lines(reader, &mut writer)?;
        } else if fname.ends_with(".xz") {
            let tmp_plain = contents_path.with_extension("xz.scan.tmp");
            {
                let mut plain_out = BufWriter::with_capacity(64 * 1024, File::create(&tmp_plain)?);
                decompress_file_to_writer(fname, contents_path, &mut plain_out)?;
                plain_out.flush()?;
            }
            let scan_res = File::open(&tmp_plain)
                .and_then(|f| copy_bin_lines(BufReader::with_capacity(64 * 1024, f), &mut writer));
            let _ = fs::remove_file(&tmp_plain);
            scan_res?;
        } else {
            let reader = BufReader::with_capacity(64 * 1024, File::open(contents_path)?);
            copy_bin_lines(reader, &mut writer)?;
        }
        writer.flush()
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &sidecar)?;
    Ok(sidecar)
}

fn copy_bin_lines<R: BufRead, W: Write>(mut reader: R, writer: &mut W) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if is_bin_prefix(trimmed) {
            writer.write_all(trimmed.as_bytes())?;
            writer.write_all(b"\n")?;
        }
    }
    Ok(())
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
                    .is_some_and(|n| n.contains("_Contents-") && !n.ends_with(".binindex") && !n.ends_with(".part"))
            })
            .collect();
        files.sort();

        for path in files {
            // Fast path for binary searches: use (or lazily build once) the tiny `.binindex` sidecar
            // (~200 KB plain text) instead of re-decompressing 10–40 MB of gzip on every lookup.
            if bin_only {
                let sidecar = bin_sidecar_path(&path);
                let sidecar_path = if sidecar.is_file() {
                    Some(sidecar)
                } else {
                    build_bin_sidecar(&path).ok()
                };
                if let Some(sc) = sidecar_path
                    && let Ok(f) = File::open(&sc)
                {
                    scan_contents_reader(BufReader::with_capacity(64 * 1024, f), needle, true, &mut seen, &mut results)?;
                    continue;
                }
            }

            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.ends_with(".gz") {
                let file = File::open(&path)?;
                let reader = BufReader::new(GzDecoder::new(file));
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            } else if fname.ends_with(".xz") {
                let tmp_plain = config.lists_dir().join(format!(".{fname}.scan.tmp"));
                {
                    let mut writer = BufWriter::with_capacity(64 * 1024, File::create(&tmp_plain)?);
                    decompress_file_to_writer(fname, &path, &mut writer)?;
                    writer.flush()?;
                }
                let scan_res = File::open(&tmp_plain).and_then(|f| {
                    scan_contents_reader(
                        BufReader::with_capacity(64 * 1024, f),
                        needle,
                        bin_only,
                        &mut seen,
                        &mut results,
                    )
                });
                let _ = fs::remove_file(&tmp_plain);
                scan_res?;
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

fn is_local_fs_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied
            | io::ErrorKind::ReadOnlyFilesystem
            | io::ErrorKind::StorageFull
    )
}

/// Download with retry on transient HTTP/network errors (skips retry on HTTP 404 or local FS errors).
fn http_download_to_file_with_retry(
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

struct ReleaseInfo {
    sha256: BTreeMap<String, String>,
    acquire_by_hash: bool,
}

fn parse_release_info(release_text: &str) -> ReleaseInfo {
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

fn by_hash_rel_path(rel_path: &str, sha256: &str) -> Option<String> {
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

    #[test]
    fn well_known_command_lookup_and_bin_sidecar_work() {
        assert_eq!(lookup_well_known_command("ifconfig"), Some("net-tools"));
        assert_eq!(lookup_well_known_command("dig"), Some("dnsutils"));
        assert_eq!(lookup_well_known_command("ss"), Some("iproute2"));
        assert_eq!(lookup_well_known_command("definitely-a-typo"), None);

        let tmp = std::env::temp_dir().join(format!(
            "rustbox-apt-sidecar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let contents = tmp.join("deb.debian.org_debian_dists_bookworm_main_Contents-arm64");
        fs::write(
            &contents,
            "usr/share/doc/foo/README.md misc/foo\nusr/sbin/ifconfig net/net-tools\n",
        )
        .unwrap();

        let sidecar = build_bin_sidecar(&contents).unwrap();
        let text = fs::read_to_string(&sidecar).unwrap();
        assert!(text.contains("usr/sbin/ifconfig net/net-tools"));
        assert!(!text.contains("README.md"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
