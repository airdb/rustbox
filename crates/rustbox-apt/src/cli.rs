//! CLI entrypoints for `apt`, `apt-get`, and `dpkg`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::AptConfig;
use crate::db::DpkgDb;
use crate::deb;
use crate::deb822::compare_versions;
use crate::repo::{self, format_size};
use crate::resolver;
use crate::sources::is_local_deb_arg;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Package,
    Bin,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Installed,
    Repo,
    Essential,
}

/// Entry point for `apt` and `apt-get`.
pub fn run_apt(args: Vec<OsString>, prog: &str) -> i32 {
    let mut config = AptConfig::default();
    let mut positional: Vec<String> = Vec::new();
    let mut list_mode = ListMode::Installed;
    let mut files_only = false;
    let mut bootstrap_opts = resolver::BootstrapOptions::default();
    let mut include_contents = false;
    let mut search_mode = SearchMode::Package;

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                print_apt_usage(prog);
                return 0;
            }
            "-y" | "--yes" | "--assume-yes" => config.assume_yes = true,
            "-d" | "--download-only" => config.download_only = true,
            "--no-scripts" => config.no_scripts = true,
            "--reinstall" => config.reinstall = true,
            "--with-essential" => config.with_essential = true,
            "--allow-unauthenticated" => config.allow_unauthenticated = true,
            "--min" => bootstrap_opts.min = true,
            "--basic" => bootstrap_opts.basic = true,
            "--network" => bootstrap_opts.network = true,
            "--full" => bootstrap_opts.full = true,
            "--contents" => include_contents = true,
            "--bin" => search_mode = SearchMode::Bin,
            "--file" => search_mode = SearchMode::File,
            "--installed" => list_mode = ListMode::Installed,
            "-a" | "--all" | "--repo" | "--all-versions" => list_mode = ListMode::Repo,
            "--essential" => list_mode = ListMode::Essential,
            "-L" | "--files" => files_only = true,
            "-v" | "--verbose" => config.verbose = true,
            "-q" | "-qq" | "--no-install-recommends" => {
                // Accepted for compatibility with standard Debian scripts/Dockerfiles.
            }
            "--root" => {
                let Some(val) = iter.next() else {
                    eprintln!("{prog}: option '--root' requires a directory");
                    return 1;
                };
                config.root_dir = PathBuf::from(val);
            }
            "--arch" => {
                let Some(val) = iter.next() else {
                    eprintln!("{prog}: option '--arch' requires an architecture");
                    return 1;
                };
                config.arch = val.to_string_lossy().into_owned();
            }
            "-o" => {
                let Some(val) = iter.next() else {
                    eprintln!("{prog}: option '-o' requires KEY=VALUE");
                    return 1;
                };
                let kv = val.to_string_lossy();
                if let Some(dir) = kv.strip_prefix("Dir=") {
                    config.root_dir = PathBuf::from(dir);
                } else if let Some(arch) = kv.strip_prefix("APT::Architecture=") {
                    config.arch = arch.to_string();
                }
            }
            opt if opt.starts_with("--root=") => {
                config.root_dir = PathBuf::from(&opt["--root=".len()..]);
            }
            opt if opt.starts_with("--arch=") => {
                config.arch = opt["--arch=".len()..].to_string();
            }
            opt if opt.starts_with('-') => {
                eprintln!("{prog}: unrecognized option '{opt}'");
                return 1;
            }
            _ => positional.push(s),
        }
    }

    let Some((cmd, rest)) = positional.split_first() else {
        print_apt_usage(prog);
        return 0;
    };

    let result = match cmd.as_str() {
        "update" => cmd_update(&config, include_contents),
        "bootstrap" => cmd_bootstrap(&config, bootstrap_opts),
        "install" => cmd_install(&config, rest),
        "reinstall" => {
            config.reinstall = true;
            cmd_install(&config, rest)
        }
        "upgrade" | "full-upgrade" | "dist-upgrade" => cmd_upgrade(&config),
        "remove" | "purge" => cmd_remove(&config, rest),
        "search" => cmd_search(&config, rest, search_mode),
        "show" => cmd_show(&config, rest),
        "info" => cmd_info(&config, rest, files_only),
        "files" => cmd_info(&config, rest, true),
        "outdated" => cmd_outdated(&config),
        "command-not-found" | "cnf" => return cmd_command_not_found(&config, rest),
        "list" => cmd_list(&config, list_mode, rest),
        "clean" => cmd_clean(&config),
        other => {
            eprintln!("{prog}: invalid operation '{other}'");
            return 100;
        }
    };

    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("E: {err}");
            100
        }
    }
}

/// Entry point for `dpkg`.
pub fn run_dpkg(args: Vec<OsString>) -> i32 {
    let mut config = AptConfig::default();
    let mut action: Option<&'static str> = None;
    let mut operands: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                print_dpkg_usage();
                return 0;
            }
            "-i" | "--install" => action = Some("install"),
            "-r" | "--remove" | "-P" | "--purge" => action = Some("remove"),
            "-l" | "--list" => action = Some("list"),
            "-L" | "--listfiles" => action = Some("listfiles"),
            "-s" | "--status" => action = Some("status"),
            "--configure" => action = Some("configure"),
            "-a" | "--pending" => operands.push("-a".to_string()),
            "--print-architecture" => action = Some("arch"),
            "--compare-versions" => action = Some("compare"),
            "--no-scripts" => config.no_scripts = true,
            "-v" | "--verbose" => config.verbose = true,
            "--root" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg: option '--root' requires a directory");
                    return 2;
                };
                config.root_dir = PathBuf::from(val);
            }
            opt if opt.starts_with("--root=") => {
                config.root_dir = PathBuf::from(&opt["--root=".len()..]);
            }
            opt if opt.starts_with('-') => {
                eprintln!("dpkg: unrecognized option '{opt}'");
                return 2;
            }
            _ => operands.push(s),
        }
    }

    let Some(act) = action else {
        print_dpkg_usage();
        return 0;
    };

    match act {
        "arch" => {
            println!("{}", config.arch);
            0
        }
        "compare" => {
            if operands.len() != 3 {
                eprintln!("dpkg: --compare-versions requires <ver1> <op> <ver2>");
                return 2;
            }
            let (v1, raw_op, v2) = (operands[0].as_str(), operands[1].as_str(), operands[2].as_str());
            let empty_is_later = matches!(raw_op, "lt-nl" | "le-nl" | "ge-nl" | "gt-nl");
            let ord = match (v1.is_empty(), v2.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => {
                    if empty_is_later {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Less
                    }
                }
                (false, true) => {
                    if empty_is_later {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                }
                (false, false) => compare_versions(v1, v2),
            };
            let matched = match raw_op {
                "lt" | "<<" | "<" | "lt-nl" => ord == std::cmp::Ordering::Less,
                "le" | "<=" | "le-nl" => ord != std::cmp::Ordering::Greater,
                "eq" | "=" | "==" => ord == std::cmp::Ordering::Equal,
                "ne" | "!=" => ord != std::cmp::Ordering::Equal,
                "ge" | ">=" | "ge-nl" => ord != std::cmp::Ordering::Less,
                "gt" | ">>" | ">" | "gt-nl" => ord == std::cmp::Ordering::Greater,
                other => {
                    eprintln!("dpkg: unknown relation '{other}'");
                    return 2;
                }
            };
            if matched { 0 } else { 1 }
        }
        "install" => {
            if operands.is_empty() {
                eprintln!("dpkg: --install needs at least one .deb archive");
                return 2;
            }
            let mut db = match DpkgDb::load(&config) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("dpkg: error reading status db: {e}");
                    return 2;
                }
            };
            let mut reports = Vec::with_capacity(operands.len());
            for file in &operands {
                match deb::unpack_deb(&config, &mut db, Path::new(file)) {
                    Ok(rep) => {
                        println!(
                            "Unpacking {} ({}) ... [{} entries]",
                            rep.package, rep.version, rep.files_extracted
                        );
                        reports.push(rep);
                    }
                    Err(e) => {
                        eprintln!("dpkg: error processing '{file}': {e}");
                        return 1;
                    }
                }
            }
            deb::configure_packages(&config, &reports);
            0
        }
        "configure" => {
            let db = match DpkgDb::load(&config) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("dpkg: error reading status db: {e}");
                    return 2;
                }
            };
            let configure_all = operands.is_empty() || operands.iter().any(|a| a == "-a");
            let mut had_error = false;
            if configure_all {
                for pkg in db.all() {
                    if !deb::configure_installed_package(&config, &pkg.name, &pkg.version) {
                        had_error = true;
                    }
                }
            } else {
                for name in &operands {
                    let Some(pkg) = db.get(name) else {
                        eprintln!("dpkg: package '{name}' is not installed");
                        return 1;
                    };
                    if !deb::configure_installed_package(&config, &pkg.name, &pkg.version) {
                        had_error = true;
                    }
                }
            }
            if had_error { 1 } else { 0 }
        }
        "remove" => match cmd_remove(&config, &operands) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("dpkg: {e}");
                1
            }
        },
        "list" => {
            let db = match DpkgDb::load(&config) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("dpkg: {e}");
                    return 1;
                }
            };
            let filter = operands.first().map(String::as_str);
            println!("{:<4} {:<24} {:<24} {:<10}", "Stat", "Name", "Version", "Arch");
            for pkg in db.all() {
                if let Some(pat) = filter
                    && !pkg.name.contains(pat)
                {
                    continue;
                }
                let flag = if pkg.is_installed() { "ii" } else { "un" };
                println!(
                    "{:<4} {:<24} {:<24} {:<10}",
                    flag, pkg.name, pkg.version, pkg.architecture
                );
            }
            0
        }
        "listfiles" => {
            let Some(name) = operands.first() else {
                eprintln!("dpkg: -L requires a package name");
                return 2;
            };
            let db = match DpkgDb::load(&config) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("dpkg: {e}");
                    return 1;
                }
            };
            if !db.is_installed(name) {
                eprintln!("dpkg: package '{name}' is not installed");
                return 1;
            }
            match db.list_files(&config, name) {
                Ok(files) => {
                    for f in files {
                        println!("{f}");
                    }
                    0
                }
                Err(e) => {
                    eprintln!("dpkg: {e}");
                    1
                }
            }
        }
        "status" => {
            let Some(name) = operands.first() else {
                eprintln!("dpkg: -s requires a package name");
                return 2;
            };
            let db = match DpkgDb::load(&config) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("dpkg: {e}");
                    return 1;
                }
            };
            let Some(pkg) = db.get(name) else {
                eprintln!("dpkg: package '{name}' is not installed");
                return 1;
            };
            print!("{}", pkg.stanza.to_deb822());
            0
        }
        _ => 1,
    }
}

fn cmd_update(config: &AptConfig, include_contents: bool) -> io::Result<()> {
    let count = repo::update_indices(config)?;
    let pkg_count = repo::count_indexed_packages(config)?;
    println!(
        "Fetched {count} repository list(s). {pkg_count} package(s) available for {}.",
        config.arch
    );
    if include_contents {
        let contents_count = repo::update_contents(config)?;
        println!("Fetched {contents_count} file contents index(es).");
    }
    Ok(())
}

fn cmd_bootstrap(config: &AptConfig, opts: resolver::BootstrapOptions) -> io::Result<()> {
    let min_selected = opts.full || opts.min || (!opts.basic && !opts.network);
    let basic_selected = opts.full || opts.basic;
    let network_selected = opts.full || opts.network;
    let mark = |on: bool| if on { "*" } else { " " };

    println!("Bootstrap profiles (combinable):");
    println!(
        "  [{}] --min      : sed, grep, mawk, findutils, diffutils, debianutils (which), tar, gzip, ncurses-base, file",
        mark(min_selected)
    );
    println!(
        "  [{}] --basic    : {}",
        mark(basic_selected),
        resolver::BOOTSTRAP_BASIC_PACKAGES.join(", ")
    );
    println!(
        "  [{}] --network  : netcat-openbsd (nc), iproute2 (ip), net-tools (ifconfig), bind9-dnsutils (dig), iputils-ping (ping)",
        mark(network_selected)
    );
    println!(
        "  [{}] --full     : all profiles above + full Debian Essential set",
        mark(opts.full)
    );
    if !opts.full {
        println!(
            "Tip: combine profiles e.g. 'apt bootstrap --min --basic --network -y' or use '--full'."
        );
    }
    println!();

    if !repo::has_cached_index(config) {
        println!("Package index is empty; running 'apt update' first...");
        cmd_update(config, false)?;
    }

    let targets = repo::load_bootstrap_targets(config, opts)?;
    if targets.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no bootstrap packages found in current repository index",
        ));
    }

    println!(
        "Bootstrapping [{}] profile ({} package(s)): {}",
        opts.label(),
        targets.len(),
        targets.join(", ")
    );
    cmd_install(config, &targets)
}

fn cmd_install(config: &AptConfig, targets: &[String]) -> io::Result<()> {
    if targets.is_empty() {
        let op = if config.reinstall { "reinstall" } else { "install" };
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{op} requires at least one package name or .deb path"),
        ));
    }

    let mut db = DpkgDb::load(config)?;

    // Split local `.deb` file arguments from repository package names.
    let mut local_debs = Vec::new();
    let mut repo_names = Vec::new();
    for t in targets {
        if is_local_deb_arg(t) {
            local_debs.push(PathBuf::from(t));
        } else {
            repo_names.push(t.clone());
        }
    }

    if !repo_names.is_empty() {
        if !repo::has_cached_index(config) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "package index is empty; run 'apt update' first",
            ));
        }

        let mut effective_names = Vec::new();
        if config.with_essential {
            for pkg in repo::load_bootstrap_targets(
                config,
                resolver::BootstrapOptions {
                    min: true,
                    ..Default::default()
                },
            )? {
                if !db.is_installed(&pkg) && !effective_names.contains(&pkg) {
                    effective_names.push(pkg);
                }
            }
        }
        for name in &repo_names {
            if !effective_names.contains(name) {
                effective_names.push(name.clone());
            }
        }

        // Stream only the requested packages and their transitive dependencies into memory
        // so installation stays under ~2 MB RAM even on tiny containers.
        let index = repo::load_index_for_targets(config, &effective_names, &db, config.reinstall)?;
        let plan = resolver::resolve_packages(&effective_names, &index, &db, config.reinstall)?;
        for already in &plan.already_installed {
            println!("{already} is already the newest version.");
        }

        if !plan.to_install.is_empty() {
            let total_bytes: u64 = plan.to_install.iter().map(|p| p.size).sum();
            let new_pkgs: Vec<&str> = plan
                .to_install
                .iter()
                .filter(|p| !db.is_installed(&p.package))
                .map(|p| p.package.as_str())
                .collect();
            let upgraded_pkgs: Vec<&str> = plan
                .to_install
                .iter()
                .filter(|p| {
                    db.get(&p.package).is_some_and(|inst| {
                        inst.is_installed()
                            && compare_versions(&p.version, &inst.version)
                                == std::cmp::Ordering::Greater
                    })
                })
                .map(|p| p.package.as_str())
                .collect();
            let reinstall_pkgs: Vec<&str> = plan
                .to_install
                .iter()
                .filter(|p| {
                    db.get(&p.package).is_some_and(|inst| {
                        inst.is_installed()
                            && compare_versions(&p.version, &inst.version)
                                != std::cmp::Ordering::Greater
                    })
                })
                .map(|p| p.package.as_str())
                .collect();

            if !new_pkgs.is_empty() {
                println!(
                    "The following NEW packages will be installed ({}):",
                    new_pkgs.len()
                );
                println!("  {}", new_pkgs.join(" "));
            }
            if !upgraded_pkgs.is_empty() {
                println!(
                    "The following packages will be UPGRADED ({}):",
                    upgraded_pkgs.len()
                );
                println!("  {}", upgraded_pkgs.join(" "));
            }
            if !reinstall_pkgs.is_empty() {
                println!(
                    "The following packages will be REINSTALLED ({}):",
                    reinstall_pkgs.len()
                );
                println!("  {}", reinstall_pkgs.join(" "));
            }
            println!("Need to get {} of archives.", format_size(total_bytes));

            if !config.assume_yes && !confirm_prompt("Do you want to continue? [Y/n] ")? {
                println!("Abort.");
                return Ok(());
            }

            let mut downloaded = Vec::with_capacity(plan.to_install.len());
            for pkg in &plan.to_install {
                let path = repo::download_deb(config, pkg)?;
                downloaded.push(path);
            }

            if config.download_only {
                println!(
                    "Download complete and in download only mode ({} archive(s)).",
                    downloaded.len()
                );
                return Ok(());
            }

            let mut reports = Vec::with_capacity(downloaded.len());
            for deb_path in &downloaded {
                let rep = deb::unpack_deb(config, &mut db, deb_path)?;
                println!(
                    "Unpacking {} ({}) ... [{} entries]",
                    rep.package, rep.version, rep.files_extracted
                );
                reports.push(rep);
            }
            deb::configure_packages(config, &reports);
        }
    }

    if !local_debs.is_empty() {
        let mut reports = Vec::with_capacity(local_debs.len());
        for deb_path in &local_debs {
            let rep = deb::unpack_deb(config, &mut db, deb_path)?;
            println!(
                "Unpacking {} ({}) from {} ... [{} entries]",
                rep.package,
                rep.version,
                deb_path.display(),
                rep.files_extracted
            );
            reports.push(rep);
        }
        deb::configure_packages(config, &reports);
    }

    Ok(())
}

fn cmd_upgrade(config: &AptConfig) -> io::Result<()> {
    if !repo::has_cached_index(config) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "package index is empty; run 'apt update' first",
        ));
    }
    let db = DpkgDb::load(config)?;
    let outdated = repo::find_outdated_packages(config, &db)?;
    if outdated.is_empty() {
        println!("All installed packages are up to date.");
        return Ok(());
    }

    let targets: Vec<String> = outdated.into_iter().map(|(name, _, _, _)| name).collect();
    let mut upgrade_cfg = config.clone();
    upgrade_cfg.reinstall = true;
    cmd_install(&upgrade_cfg, &targets)
}

fn cmd_remove(config: &AptConfig, targets: &[String]) -> io::Result<()> {
    if targets.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "remove requires at least one package name",
        ));
    }

    let mut db = DpkgDb::load(config)?;
    for name in targets {
        deb::run_prerm(config, name);
        let removed = db.remove_package(config, name)?;
        println!("Removing {name} ... ({removed} files removed)");
    }
    Ok(())
}

fn cmd_search(config: &AptConfig, terms: &[String], mode: SearchMode) -> io::Result<()> {
    if terms.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "search requires a query term",
        ));
    }

    if mode != SearchMode::Package {
        let bin_only = mode == SearchMode::Bin;
        if !repo::has_cached_contents(config) {
            println!(
                "Contents index not cached yet; fetching Contents-{} (first time only)...",
                config.arch
            );
            match repo::update_contents_filtered(config, !bin_only) {
                Ok(n) if n > 0 => {
                    println!("Fetched {n} file contents index(es).");
                }
                Ok(_) => {
                    eprintln!("W: no Contents index found in configured repositories; searching locally installed packages only.");
                }
                Err(err) => {
                    eprintln!("W: could not fetch Contents index ({err}); searching locally installed packages only.");
                }
            }
        }

        let query = terms.join(" ");
        let matches = repo::search_contents(config, &query, bin_only)?;
        if matches.is_empty() {
            println!(
                "No packages found providing {} matching '{query}'.",
                if bin_only { "binary" } else { "file" }
            );
            return Ok(());
        }

        let db = DpkgDb::load(config).unwrap_or_default();
        for m in matches {
            let tag = if db.is_installed(&m.package) {
                " [installed]"
            } else {
                ""
            };
            println!("{}: {}{}", m.package, m.path, tag);
        }
        return Ok(());
    }

    let needle = terms.join(" ").to_ascii_lowercase();
    let results = repo::search_packages_streaming(config, &needle)?;

    for (pkg, arch, ver, summary) in &results {
        println!("{pkg}/{arch} {ver}");
        if !summary.is_empty() {
            println!("  {summary}");
        }
    }

    if results.is_empty() {
        println!("No matching packages found for '{needle}'.");
    }
    Ok(())
}

fn cmd_show(config: &AptConfig, names: &[String]) -> io::Result<()> {
    if names.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "show requires a package name",
        ));
    }
    let stanzas = repo::find_raw_stanzas(config, names)?;
    let db = DpkgDb::load(config)?;

    for name in names {
        if let Some(raw) = stanzas.get(name) {
            println!("{}", raw.to_deb822());
        } else if let Some(inst) = db.get(name) {
            println!("{}", inst.stanza.to_deb822());
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no packages found matching '{name}'"),
            ));
        }
    }
    Ok(())
}

fn cmd_info(config: &AptConfig, names: &[String], files_only: bool) -> io::Result<()> {
    if names.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "info requires at least one package name",
        ));
    }

    let db = DpkgDb::load(config)?;
    let missing_names: Vec<String> = names
        .iter()
        .filter(|n| !files_only && db.get(n).is_none())
        .cloned()
        .collect();
    let stanzas = repo::find_raw_stanzas(config, &missing_names)?;

    for (idx, name) in names.iter().enumerate() {
        if files_only {
            if !db.is_installed(name) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("package '{name}' is not installed"),
                ));
            }
            for file in db.list_files(config, name)? {
                println!("{file}");
            }
            continue;
        }

        if idx > 0 {
            println!();
        }

        if let Some(inst) = db.get(name) {
            println!("Package: {}", inst.name);
            println!("Version: {}", inst.version);
            println!("Architecture: {}", inst.architecture);
            println!("Status: {}", inst.status);
            if let Some(deps) = inst.stanza.get("Depends") {
                println!("Depends: {deps}");
            }
            if let Some(desc) = inst.stanza.get("Description")
                && let Some(summary) = desc.lines().next()
            {
                println!("Description: {summary}");
            }
            let files = db.list_files(config, name)?;
            println!("Installed-Files ({}):", files.len());
            for f in files {
                println!("  {f}");
            }
        } else if let Some(raw) = stanzas.get(name) {
            println!("Package: {}", raw.get("Package").unwrap_or(name));
            println!("Version: {}", raw.get("Version").unwrap_or(""));
            println!("Architecture: {}", raw.get("Architecture").unwrap_or("all"));
            println!("Status: not installed");
            if let Some(deps) = raw.get("Depends")
                && !deps.is_empty()
            {
                println!("Depends: {deps}");
            }
            if let Some(desc) = raw.get("Description")
                && let Some(summary) = desc.lines().next()
                && !summary.is_empty()
            {
                println!("Description: {summary}");
            }
            println!("Installed-Files: (not installed)");
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no packages found matching '{name}'"),
            ));
        }
    }

    Ok(())
}

fn cmd_outdated(config: &AptConfig) -> io::Result<()> {
    if !repo::has_cached_index(config) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "package index is empty; run 'apt update' first",
        ));
    }
    let db = DpkgDb::load(config)?;
    let outdated = repo::find_outdated_packages(config, &db)?;

    if outdated.is_empty() {
        println!("All installed packages are up to date.");
        return Ok(());
    }

    println!(
        "{:<24} {:<24} {:<24} {:<10}",
        "Package", "Current", "Available", "Arch"
    );
    for (name, cur, avail, arch) in &outdated {
        println!("{:<24} {:<24} {:<24} {:<10}", name, cur, avail, arch);
    }
    println!("\n{} package(s) can be upgraded.", outdated.len());
    Ok(())
}

/// Look up an unknown executable and offer to install its Debian package.
///
/// Lookup order is optimized to stay instantaneous (never silently downloading 40+ MB of
/// Debian `Contents-*.gz` on every interactive typo):
/// 1. Built-in well-known CLI command table (0 ms, 0 network: `ifconfig` -> `net-tools`, etc.)
/// 2. Cached `Contents` / `.binindex` sidecar if already present on disk (< 5 ms, 0 network)
/// 3. Exact package-name match in cached `*_Packages` (< 30 ms, 0 network)
fn cmd_command_not_found(config: &AptConfig, args: &[String]) -> i32 {
    let Some(bin_name) = args.first().map(String::as_str) else {
        return 127;
    };
    if bin_name.is_empty() || bin_name.contains('/') || bin_name.starts_with('-') {
        return 127;
    }

    let mut target_pkg: Option<String> = None;
    let mut alternatives: Vec<String> = Vec::new();

    // 1. Instant built-in well-known command -> Debian package lookup (0 ms, 0 network).
    if let Some(pkg) = repo::lookup_well_known_command(bin_name) {
        target_pkg = Some(pkg.to_string());
    }

    // 2. Local cached Contents / `.binindex` lookup (if already downloaded via `apt update --contents`
    //    or `apt search --bin`). Never blocks on a 40+ MB background download.
    if target_pkg.is_none()
        && repo::has_cached_contents(config)
        && let Ok(matches) = repo::resolve_binary_packages(config, bin_name)
        && let Some(best) = matches.first()
    {
        target_pkg = Some(best.package.clone());
        alternatives = matches
            .iter()
            .skip(1)
            .take(3)
            .map(|m| m.package.clone())
            .collect();
    }

    // 3. Exact package-name fallback in locally cached `*_Packages` (0 network).
    if target_pkg.is_none() && repo::has_package_in_index(config, bin_name) {
        target_pkg = Some(bin_name.to_string());
    }

    let Some(best_pkg) = target_pkg else {
        return 127;
    };

    let db = DpkgDb::load(config).unwrap_or_default();
    if db.is_installed(&best_pkg) {
        return 127;
    }

    if !alternatives.is_empty() {
        println!(
            "{bin_name}: not found, available in package '{best_pkg}' (also in: {})",
            alternatives.join(", ")
        );
    } else {
        println!("{bin_name}: not found, available in package '{best_pkg}'");
    }

    // Ensure the Packages index is available before resolving dependencies (O(1) file check).
    if !repo::has_cached_index(config)
        && let Err(err) = cmd_update(config, false)
    {
        eprintln!("E: {err}");
        return 100;
    }

    match cmd_install(config, std::slice::from_ref(&best_pkg)) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("E: {err}");
            100
        }
    }
}

fn cmd_list(config: &AptConfig, mode: ListMode, filters: &[String]) -> io::Result<()> {
    let db = DpkgDb::load(config)?;
    let matches_filter = |name: &str| {
        filters.is_empty()
            || filters
                .iter()
                .any(|f| name.to_ascii_lowercase().contains(&f.to_ascii_lowercase()))
    };

    if mode == ListMode::Installed {
        for pkg in db.all() {
            if !pkg.is_installed() || !matches_filter(&pkg.name) {
                continue;
            }
            println!(
                "{} {} {} [installed]",
                pkg.name, pkg.version, pkg.architecture
            );
        }
        return Ok(());
    }

    let essential_only = mode == ListMode::Essential;
    let available = repo::list_available_packages(config, essential_only)?;
    for (pkg, (ver, arch, essential)) in available {
        if !matches_filter(&pkg) {
            continue;
        }
        let tag = if db.is_installed(&pkg) {
            " [installed]"
        } else {
            ""
        };
        let ess = if essential { " [essential]" } else { "" };
        println!("{pkg} {ver} {arch}{ess}{tag}");
    }
    Ok(())
}

fn cmd_clean(config: &AptConfig) -> io::Result<()> {
    let dir = config.archives_dir();
    if !dir.is_dir() {
        return Ok(());
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(&dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("deb")
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    println!("Cleaned {removed} cached archive(s) from {}.", dir.display());
    Ok(())
}

fn confirm_prompt(prompt: &str) -> io::Result<bool> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer.is_empty() || answer == "y" || answer == "yes")
}

fn print_apt_usage(prog: &str) {
    println!(
        "Usage: {prog} [OPTIONS] COMMAND [ARGS...]\n\
         \n\
         Pure-Rust APT package manager applet (rustbox-apt).\n\
         \n\
         Commands:\n\
         \x20 update [--contents] Download package lists (and optionally Contents-* file index)\n\
         \x20 bootstrap [PROFILE] Install preset Debian packages (--min|--basic|--network|--full)\n\
         \x20 install PKG|.deb    Resolve dependencies, download, and install packages\n\
         \x20 reinstall PKG...    Re-download and reinstall already installed packages\n\
         \x20 upgrade             Upgrade all outdated installed packages\n\
         \x20 remove PKG...       Remove installed packages and their tracked files\n\
         \x20 search [MODE] QUERY Search packages, or binaries (--bin) / files (--file)\n\
         \x20 show PKG            Display package metadata\n\
         \x20 info [-L] PKG...    Show package info and installed files (like dpkg -L)\n\
         \x20 files PKG...        List files installed by PKG (alias for info -L)\n\
         \x20 outdated            Show installed packages that have newer versions available\n\
         \x20 command-not-found B Find and install package providing binary B (exit 127 if absent)\n\
         \x20 list [FLAGS] [PAT]  List installed packages by default (--installed | --all/--repo | --essential)\n\
         \x20 clean               Remove cached .deb files from /var/cache/apt/archives\n\
         \n\
         Options:\n\
         \x20 -y, --yes           Automatic yes to prompts\n\
         \x20 -d, --download-only Download .deb archives without installing\n\
         \x20 --bin               With 'search': find packages providing an executable in bin/sbin\n\
         \x20 --file              With 'search': find packages providing any matching file path\n\
         \x20 --contents          With 'update': also refresh Contents-<arch>.gz file indices\n\
         \x20 -L, --files         With 'info': print only installed file paths\n\
         \x20 --with-essential    With 'install': also ensure --min Essential tools are installed\n\
         \x20 --min               With 'bootstrap': sed, grep, mawk, findutils, diffutils, debianutils (which), tar, gzip, ncurses-base, file (default)\n\
         \x20 --basic             With 'bootstrap': ca-certificates, curl, vim, git, procps\n\
         \x20 --network           With 'bootstrap': netcat-openbsd (nc), iproute2 (ip), net-tools (ifconfig), bind9-dnsutils (dig), iputils-ping (ping)\n\
         \x20 --full              With 'bootstrap': all profiles (--min + --basic + --network) + full Essential set\n\
         \x20 --reinstall         Re-download and reinstall already installed packages\n\
         \x20 --no-scripts        Skip postinst hooks and ldconfig\n\
         \x20 --root DIR          Target root filesystem directory (default: /)\n\
         \x20 --arch ARCH         Override Debian architecture (default: {})\n\
         \x20 -v, --verbose       Verbose logging\n\
         \x20 -h, --help          Show this help message",
        crate::config::detect_debian_arch()
    );
}

fn print_dpkg_usage() {
    println!(
        "Usage: dpkg [OPTIONS] ACTION [ARGS...]\n\
         \n\
         Pure-Rust dpkg applet (rustbox-apt).\n\
         \n\
         Actions:\n\
         \x20 -i, --install FILE.deb...   Install local .deb package(s)\n\
         \x20 -r, --remove PKG...         Remove installed package(s)\n\
         \x20 -l, --list [PATTERN]        List installed packages\n\
         \x20 -L, --listfiles PKG         List files installed by PKG\n\
         \x20 -s, --status PKG            Show dpkg status stanza for PKG\n\
         \x20 --print-architecture        Print target Debian architecture\n\
         \x20 --compare-versions V1 OP V2 Compare Debian versions (lt|le|eq|ne|ge|gt)\n\
         \n\
         Options:\n\
         \x20 --root=DIR                  Target root filesystem directory (default: /)\n\
         \x20 --no-scripts                Skip postinst hooks and ldconfig\n\
         \x20 -v, --verbose               Trace maintainer scripts with sh -x and DEBCONF_DEBUG\n\
         \x20 -h, --help                  Show this help message"
    );
}
