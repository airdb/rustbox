//! Transitive Debian dependency resolver (`Pre-Depends`, `Depends`, `Provides`, `|` alternatives).

use std::collections::HashSet;
use std::io;

use crate::db::DpkgDb;
use crate::deb822::satisfies_constraint;
use crate::repo::{PackageEntry, PackageIndex};

/// A single alternative within an OR-group, e.g. `libc6 (>= 2.34)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepAlternative {
    pub name: String,
    pub op: Option<String>,
    pub version: Option<String>,
}

/// Resolved ordered installation plan (dependencies first, `Pre-Depends` earliest).
#[derive(Debug, Default)]
pub struct ResolutionPlan {
    pub to_install: Vec<PackageEntry>,
    pub already_installed: Vec<String>,
}

/// Parse a Debian `Depends:` or `Pre-Depends:` field into AND-groups of OR-alternatives.
pub fn parse_depends(raw: &str) -> Vec<Vec<DepAlternative>> {
    let mut groups = Vec::new();
    for group_raw in raw.split(',') {
        let mut alts = Vec::new();
        for alt_raw in group_raw.split('|') {
            let trimmed = alt_raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(alt) = parse_single_alt(trimmed) {
                alts.push(alt);
            }
        }
        if !alts.is_empty() {
            groups.push(alts);
        }
    }
    groups
}

fn parse_single_alt(s: &str) -> Option<DepAlternative> {
    let (name_part, constraint_part) = match s.split_once('(') {
        Some((n, rest)) => (n.trim(), Some(rest.trim_end_matches(')').trim())),
        None => (s.trim(), None),
    };

    // Strip `:any`, `:native`, or `:amd64` architecture qualifiers.
    let name = name_part.split(':').next()?.trim();
    if name.is_empty() {
        return None;
    }

    let (op, version) = if let Some(c) = constraint_part {
        let mut parts = c.split_whitespace();
        let op = parts.next().map(str::to_string);
        let ver = parts.next().map(str::to_string);
        (op, ver)
    } else {
        (None, None)
    };

    Some(DepAlternative {
        name: name.to_string(),
        op,
        version,
    })
}

/// Built-in packages natively provided by RustBox itself so transitive dependencies
/// (e.g. `dpkg (>= 1.15.4) | install-info` on `grep`/`gzip`/`sed`) do not pull in
/// upstream Debian's `dpkg` binary and overwrite RustBox's pure-Rust `dpkg` / `update-alternatives`.
const BUILTIN_PROVIDERS: &[(&str, &str)] = &[("dpkg", "1.22.0+rustbox")];

fn find_builtin_provider(name: &str) -> Option<&'static str> {
    BUILTIN_PROVIDERS
        .iter()
        .find(|(pkg, _)| *pkg == name)
        .map(|(_, ver)| *ver)
}

/// Minimal Debian Essential script runtime (`apt bootstrap --min`, default).
/// Note: `debianutils` provides `which` (via `update-alternatives` -> `/usr/bin/which.debianutils`).
pub const BOOTSTRAP_MIN_PACKAGES: &[&str] = &[
    "sed",
    "grep",
    "mawk",
    "findutils",
    "diffutils",
    "debianutils",
    "tar",
    "gzip",
    "ncurses-base",
    "file",
];

/// Common daily CLI & dev tools (`apt bootstrap --basic`).
pub const BOOTSTRAP_BASIC_PACKAGES: &[&str] = &["ca-certificates", "curl", "vim", "git", "procps"];

/// Common networking diagnostics (`apt bootstrap --network`):
/// `netcat-openbsd` (`nc`), `iproute2` (`ip`), `net-tools` (`ifconfig`),
/// `bind9-dnsutils` (`dig`), `iputils-ping` (`ping`).
pub const BOOTSTRAP_NETWORK_PACKAGES: &[&str] = &[
    "netcat-openbsd",
    "iproute2",
    "net-tools",
    "bind9-dnsutils",
    "iputils-ping",
];

/// Selection flags for `apt bootstrap` (flags may be combined freely).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapOptions {
    pub min: bool,
    pub basic: bool,
    pub network: bool,
    pub full: bool,
}

impl BootstrapOptions {
    /// Returns the human-readable profile description for display.
    pub fn label(self) -> String {
        if self.full {
            return "full".to_string();
        }
        let mut parts = Vec::new();
        if self.min || (!self.basic && !self.network) {
            parts.push("min");
        }
        if self.basic {
            parts.push("basic");
        }
        if self.network {
            parts.push("network");
        }
        parts.join("+")
    }
}

/// Packages excluded from `apt bootstrap --full` so Debian packages do not clobber
/// RustBox's own coreutils, shell, init, or pure-Rust apt/dpkg stack.
const BOOTSTRAP_EXCLUDED_PACKAGES: &[&str] = &[
    "apt",
    "bash",
    "coreutils",
    "dash",
    "dpkg",
    "init",
    "init-system-helpers",
    "sysvinit-utils",
];

/// Compute the list of bootstrap packages available in `index` according to `opts`.
///
/// If no profile flags are set in `opts`, defaults to `--min`.
pub fn bootstrap_package_list(index: &PackageIndex, opts: BootstrapOptions) -> Vec<String> {
    let mut pkgs = Vec::new();
    let include_min = opts.full || opts.min || (!opts.basic && !opts.network);
    let include_basic = opts.full || opts.basic;
    let include_network = opts.full || opts.network;

    let mut push_if_available = |name: &str| {
        if index.get(name).is_some() && !pkgs.iter().any(|p| p == name) {
            pkgs.push(name.to_string());
        }
    };

    if include_min {
        for &name in BOOTSTRAP_MIN_PACKAGES {
            push_if_available(name);
        }
    }

    if include_basic {
        for &name in BOOTSTRAP_BASIC_PACKAGES {
            push_if_available(name);
        }
    }

    if include_network {
        for &name in BOOTSTRAP_NETWORK_PACKAGES {
            if name == "bind9-dnsutils" && index.get(name).is_none() {
                // Fallback for older Debian/Ubuntu suites where `dnsutils` is the concrete package.
                push_if_available("dnsutils");
            } else {
                push_if_available(name);
            }
        }
    }

    if opts.full {
        for extra in ["libc-bin", "perl-base", "ncurses-bin"] {
            push_if_available(extra);
        }
        for entry in index.packages.values() {
            if !entry.essential {
                continue;
            }
            if BOOTSTRAP_EXCLUDED_PACKAGES.contains(&entry.package.as_str()) {
                continue;
            }
            push_if_available(&entry.package);
        }
    }

    pkgs
}

/// Resolve transitive dependencies for `requested` package names against `index` and `db`.
pub fn resolve_packages(
    requested: &[String],
    index: &PackageIndex,
    db: &DpkgDb,
    reinstall: bool,
) -> io::Result<ResolutionPlan> {
    let mut plan = ResolutionPlan::default();
    let mut visited: HashSet<String> = HashSet::new();
    let mut in_progress: HashSet<String> = HashSet::new();

    for req in requested {
        if !reinstall && db.is_installed(req) {
            plan.already_installed.push(req.clone());
            continue;
        }
        let target = lookup_package(req, None, index)?;
        visit(
            &target.package,
            index,
            db,
            reinstall,
            &mut visited,
            &mut in_progress,
            &mut plan.to_install,
        )?;
    }

    Ok(plan)
}

fn visit(
    pkg_name: &str,
    index: &PackageIndex,
    db: &DpkgDb,
    force_include: bool,
    visited: &mut HashSet<String>,
    in_progress: &mut HashSet<String>,
    ordered: &mut Vec<PackageEntry>,
) -> io::Result<()> {
    if visited.contains(pkg_name) || (!force_include && db.is_installed(pkg_name)) {
        return Ok(());
    }
    if in_progress.contains(pkg_name) {
        // Break mutual dependency cycles (common in Debian, e.g. libc6 <-> libgcc-s1).
        return Ok(());
    }

    let entry = index.get(pkg_name).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("unable to locate package '{pkg_name}'"),
        )
    })?;

    in_progress.insert(pkg_name.to_string());

    // Process Pre-Depends first, then Depends.
    for dep_field in [&entry.pre_depends, &entry.depends] {
        for group in parse_depends(dep_field) {
            // Skip group if any alternative is already satisfied in dpkg DB or current plan.
            if is_group_satisfied(&group, db, visited, in_progress, index) {
                continue;
            }

            // Pick the first satisfiable alternative from the repository index.
            let mut chosen: Option<String> = None;
            for alt in &group {
                if let Ok(candidate) = lookup_package(&alt.name, Some(alt), index) {
                    chosen = Some(candidate.package.clone());
                    break;
                }
            }

            let Some(chosen_name) = chosen else {
                let desc: Vec<&str> = group.iter().map(|a| a.name.as_str()).collect();
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "package '{}' has unsatisfiable dependency: {}",
                        pkg_name,
                        desc.join(" | ")
                    ),
                ));
            };

            visit(&chosen_name, index, db, false, visited, in_progress, ordered)?;
        }
    }

    in_progress.remove(pkg_name);
    if visited.insert(pkg_name.to_string()) {
        ordered.push(entry.clone());
    }
    Ok(())
}

fn is_group_satisfied(
    group: &[DepAlternative],
    db: &DpkgDb,
    visited: &HashSet<String>,
    in_progress: &HashSet<String>,
    index: &PackageIndex,
) -> bool {
    for alt in group {
        if let Some(builtin_ver) = find_builtin_provider(&alt.name)
            && alt_matches_version(alt, builtin_ver, true)
        {
            return true;
        }
        if let Some(inst) = db.find_provider(&alt.name) {
            if alt_matches_version(alt, &inst.version, inst.name == alt.name) {
                return true;
            }
        }
        if (visited.contains(&alt.name) || in_progress.contains(&alt.name))
            && let Some(cand) = index.get(&alt.name)
            && alt_matches_version(alt, &cand.version, true)
        {
            return true;
        }
    }
    false
}

fn lookup_package<'a>(
    name: &str,
    alt: Option<&DepAlternative>,
    index: &'a PackageIndex,
) -> io::Result<&'a PackageEntry> {
    if let Some(direct) = index.get(name) {
        if alt.is_none_or(|a| alt_matches_version(a, &direct.version, true)) {
            return Ok(direct);
        }
    }
    if let Some(providers) = index.providers.get(name) {
        for prov_name in providers {
            if let Some(cand) = index.get(prov_name) {
                return Ok(cand);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("unable to locate package '{name}'"),
    ))
}

fn alt_matches_version(alt: &DepAlternative, candidate_ver: &str, is_exact_name: bool) -> bool {
    if !is_exact_name {
        // Unversioned virtual `Provides:` satisfies unversioned constraints.
        return alt.op.is_none();
    }
    match (&alt.op, &alt.version) {
        (Some(op), Some(req)) => satisfies_constraint(candidate_ver, op, req),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deb822::Stanza;

    fn fake_pkg(name: &str, ver: &str, deps: &str) -> PackageEntry {
        PackageEntry {
            package: name.to_string(),
            version: ver.to_string(),
            architecture: "amd64".to_string(),
            filename: format!("pool/{name}.deb"),
            sha256: None,
            size: 100,
            depends: deps.to_string(),
            pre_depends: String::new(),
            provides: Vec::new(),
            essential: false,
            section: "misc".to_string(),
            description: String::new(),
            base_uri: "http://example.invalid".to_string(),
            raw: Stanza::default(),
        }
    }

    #[test]
    fn resolves_transitive_dependencies_in_topological_order() {
        let mut idx = PackageIndex::default();
        idx.insert(fake_pkg("libc6", "2.36-9", ""));
        idx.insert(fake_pkg("libssl3", "3.0.11-1", "libc6 (>= 2.34)"));
        idx.insert(fake_pkg("curl", "7.88.1-10", "libc6 (>= 2.34), libssl3 | libgnutls30"));

        let db = DpkgDb::default();
        let plan = resolve_packages(&["curl".to_string()], &idx, &db, false).unwrap();
        let names: Vec<&str> = plan.to_install.iter().map(|p| p.package.as_str()).collect();
        assert_eq!(names, vec!["libc6", "libssl3", "curl"]);
    }

    #[test]
    fn breaks_mutual_dependency_cycles() {
        let mut idx = PackageIndex::default();
        idx.insert(fake_pkg("libc6", "2.36-9", "libgcc-s1"));
        idx.insert(fake_pkg("libgcc-s1", "12.2.0-14", "libc6 (>= 2.34)"));

        let db = DpkgDb::default();
        let plan = resolve_packages(&["libc6".to_string()], &idx, &db, false).unwrap();
        assert_eq!(plan.to_install.len(), 2);
    }

    #[test]
    fn computes_minimal_and_full_bootstrap_lists() {
        let mut idx = PackageIndex::default();
        let mut sed = fake_pkg("sed", "4.9-1", "");
        sed.essential = true;
        let mut grep = fake_pkg("grep", "3.8-5", "");
        grep.essential = true;
        let mut dpkg = fake_pkg("dpkg", "1.21.22", "");
        dpkg.essential = true;
        let mut perl = fake_pkg("perl-base", "5.36.0-7", "");
        perl.essential = true;

        idx.insert(sed);
        idx.insert(grep);
        idx.insert(dpkg);
        idx.insert(perl);
        idx.insert(fake_pkg("ncurses-base", "6.4-4", ""));
        idx.insert(fake_pkg("file", "1:5.44-3", ""));
        idx.insert(fake_pkg("ca-certificates", "20230311", ""));
        idx.insert(fake_pkg("curl", "7.88.1-10", ""));
        idx.insert(fake_pkg("vim", "2:9.0.1378-2", ""));
        idx.insert(fake_pkg("git", "1:2.39.2-1.1", ""));
        idx.insert(fake_pkg("procps", "2:4.0.2-3", ""));
        idx.insert(fake_pkg("netcat-openbsd", "1.219-1", ""));
        idx.insert(fake_pkg("iproute2", "6.1.0-3", ""));
        idx.insert(fake_pkg("net-tools", "2.10-0.1", ""));
        idx.insert(fake_pkg("bind9-dnsutils", "1:9.18.24-1", ""));
        idx.insert(fake_pkg("iputils-ping", "3:20221126-1", ""));

        // Default (no flags) == --min
        let default_list = bootstrap_package_list(&idx, BootstrapOptions::default());
        assert_eq!(default_list, vec!["sed", "grep", "ncurses-base", "file"]);

        // --basic only
        let basic_list = bootstrap_package_list(
            &idx,
            BootstrapOptions {
                basic: true,
                ..Default::default()
            },
        );
        assert_eq!(
            basic_list,
            vec!["ca-certificates", "curl", "vim", "git", "procps"]
        );

        // --network only
        let net_list = bootstrap_package_list(
            &idx,
            BootstrapOptions {
                network: true,
                ..Default::default()
            },
        );
        assert_eq!(
            net_list,
            vec![
                "netcat-openbsd",
                "iproute2",
                "net-tools",
                "bind9-dnsutils",
                "iputils-ping",
            ]
        );

        // Combinable: --basic --network
        let combo = bootstrap_package_list(
            &idx,
            BootstrapOptions {
                basic: true,
                network: true,
                ..Default::default()
            },
        );
        assert_eq!(combo.len(), 10);

        // --full includes min + basic + network + essential (excluding dpkg)
        let full_list = bootstrap_package_list(
            &idx,
            BootstrapOptions {
                full: true,
                ..Default::default()
            },
        );
        assert!(full_list.contains(&"sed".to_string()));
        assert!(full_list.contains(&"vim".to_string()));
        assert!(full_list.contains(&"iproute2".to_string()));
        assert!(full_list.contains(&"perl-base".to_string()));
        assert!(!full_list.contains(&"dpkg".to_string()));
    }

    #[test]
    fn builtin_dpkg_satisfies_transitive_dpkg_dependencies() {
        let mut idx = PackageIndex::default();
        idx.insert(fake_pkg("libc6", "2.36-9", ""));
        idx.insert(fake_pkg("dpkg", "1.21.23", "libc6 (>= 2.34)"));
        idx.insert(fake_pkg(
            "grep",
            "3.8-5",
            "libc6 (>= 2.34), dpkg (>= 1.15.4) | install-info",
        ));

        let db = DpkgDb::default();
        let plan = resolve_packages(&["grep".to_string()], &idx, &db, false).unwrap();
        let names: Vec<&str> = plan.to_install.iter().map(|p| p.package.as_str()).collect();
        assert_eq!(names, vec!["libc6", "grep"]);
    }
}
