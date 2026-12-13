//! Streaming O(1)-RAM cached `Packages` index queries, transitive target loading, and upgrade checks.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;

use crate::config::AptConfig;
use crate::db::{DpkgDb, parse_provides};
use crate::deb822::{Stanza, compare_versions, parse_stanzas};
use crate::resolver::{
    BOOTSTRAP_BASIC_PACKAGES, BOOTSTRAP_EXCLUDED_PACKAGES, BOOTSTRAP_MIN_PACKAGES,
    BOOTSTRAP_NETWORK_PACKAGES, BootstrapOptions, parse_depends,
};

use super::{PackageEntry, PackageIndex};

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
