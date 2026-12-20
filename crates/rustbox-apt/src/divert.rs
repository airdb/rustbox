//! Pure-Rust Debian `dpkg-divert` and `dpkg-trigger` applets for RustBox.
//!
//! Many Debian maintainer scripts (`preinst`, `postinst`, `postrm` — e.g.
//! `iputils-ping`, `dash`, `bash`, `openssh-server`) invoke `dpkg-divert` to
//! query, add, or clean up file diversions, and `dpkg-trigger` to signal
//! deferred package triggers.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// A single entry in `<admindir>/diversions` (stored as 3 consecutive lines).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Diversion {
    /// Original canonical path (e.g. `/usr/bin/foo`).
    from: String,
    /// Diverted destination path (e.g. `/usr/bin/foo.distrib`).
    to: String,
    /// Owning package name, or `":"` for `--local`.
    package: String,
}

impl Diversion {
    fn is_local(&self) -> bool {
        self.package == ":"
    }

    fn description(&self) -> String {
        if self.is_local() {
            format!("local diversion of {} to {}", self.from, self.to)
        } else {
            format!(
                "diversion of {} to {} by {}",
                self.from, self.to, self.package
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DivertAction {
    Add,
    Remove,
    List,
    ListPackage,
    TrueName,
}

/// Entry point for `dpkg-divert`.
///
/// Manages file diversions recorded in `<admindir>/diversions`
/// (`--add`, `--remove`, `--list`, `--listpackage`, `--truename`).
pub fn run_dpkg_divert(args: Vec<OsString>) -> i32 {
    let mut root = std::env::var_os("DPKG_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut admindir: Option<PathBuf> = std::env::var_os("DPKG_ADMINDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let mut action: Option<DivertAction> = None;
    let mut package: Option<String> = None;
    let mut local = false;
    let mut divert_to: Option<String> = None;
    let mut rename = false;
    let mut quiet = false;
    let mut test_mode = false;
    let mut operands: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-?" | "-h" | "--help" => {
                print_divert_help();
                return 0;
            }
            "--version" => {
                println!("dpkg-divert (RustBox {})", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--add" => {
                if !set_action(&mut action, DivertAction::Add) {
                    return 2;
                }
            }
            "--remove" => {
                if !set_action(&mut action, DivertAction::Remove) {
                    return 2;
                }
            }
            "--list" => {
                if !set_action(&mut action, DivertAction::List) {
                    return 2;
                }
            }
            "--listpackage" => {
                if !set_action(&mut action, DivertAction::ListPackage) {
                    return 2;
                }
            }
            "--truename" => {
                if !set_action(&mut action, DivertAction::TrueName) {
                    return 2;
                }
            }
            "--local" => {
                local = true;
                package = None;
            }
            "--package" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-divert: option '--package' requires a package name");
                    return 2;
                };
                local = false;
                package = Some(val.to_string_lossy().into_owned());
            }
            opt if opt.starts_with("--package=") => {
                local = false;
                package = Some(opt["--package=".len()..].to_string());
            }
            "--divert" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-divert: option '--divert' requires a file path");
                    return 2;
                };
                divert_to = Some(val.to_string_lossy().into_owned());
            }
            opt if opt.starts_with("--divert=") => {
                divert_to = Some(opt["--divert=".len()..].to_string());
            }
            "--rename" => rename = true,
            "--no-rename" => rename = false,
            "-q" | "--quiet" => quiet = true,
            "--test" => test_mode = true,
            "--root" | "--instdir" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-divert: option '{s}' requires a directory");
                    return 2;
                };
                root = PathBuf::from(val);
            }
            opt if opt.starts_with("--root=") => {
                root = PathBuf::from(&opt["--root=".len()..]);
            }
            opt if opt.starts_with("--instdir=") => {
                root = PathBuf::from(&opt["--instdir=".len()..]);
            }
            "--admindir" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-divert: option '--admindir' requires a directory");
                    return 2;
                };
                admindir = Some(PathBuf::from(val));
            }
            opt if opt.starts_with("--admindir=") => {
                admindir = Some(PathBuf::from(&opt["--admindir=".len()..]));
            }
            "--" => {
                for rest in iter {
                    operands.push(rest.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with('-') => {
                eprintln!("dpkg-divert: unknown option '{opt}'");
                return 2;
            }
            _ => operands.push(s),
        }
    }

    // Debian dpkg-divert defaults to --add when a single file operand is passed
    // without an explicit action flag.
    let act = match action {
        Some(a) => a,
        None if !operands.is_empty() => DivertAction::Add,
        None => {
            eprintln!(
                "dpkg-divert: need an action option (--add, --remove, --list, --listpackage, or --truename)"
            );
            return 2;
        }
    };

    let db_path = admindir
        .unwrap_or_else(|| root.join("var/lib/dpkg"))
        .join("diversions");
    let mut entries = load_diversions(&db_path);

    match act {
        DivertAction::List => {
            let pattern = operands.first().map(String::as_str);
            for d in &entries {
                let matches = match pattern {
                    None => true,
                    Some(pat) => {
                        simple_glob_match(pat, &d.from)
                            || simple_glob_match(pat, &d.to)
                            || (!d.is_local() && simple_glob_match(pat, &d.package))
                    }
                };
                if matches && !quiet {
                    println!("{}", d.description());
                }
            }
            0
        }
        DivertAction::ListPackage => {
            if operands.len() != 1 {
                eprintln!("dpkg-divert: --listpackage needs a single argument");
                return 2;
            }
            let target = normalize_path(&operands[0]);
            if let Some(d) = entries.iter().find(|d| d.from == target) {
                if d.is_local() {
                    println!("LOCAL");
                } else {
                    println!("{}", d.package);
                }
            }
            0
        }
        DivertAction::TrueName => {
            if operands.len() != 1 {
                eprintln!("dpkg-divert: --truename needs a single argument");
                return 2;
            }
            let target = normalize_path(&operands[0]);
            if let Some(d) = entries.iter().find(|d| d.from == target) {
                println!("{}", d.to);
            } else {
                println!("{target}");
            }
            0
        }
        DivertAction::Add => {
            if operands.len() != 1 {
                eprintln!("dpkg-divert: --add needs a single argument");
                return 2;
            }
            let from = normalize_path(&operands[0]);
            if !from.starts_with('/') {
                eprintln!("dpkg-divert: filename '{from}' is not absolute");
                return 2;
            }
            let to = match divert_to {
                Some(ref t) => {
                    let norm = normalize_path(t);
                    if !norm.starts_with('/') {
                        eprintln!("dpkg-divert: divert-to filename '{norm}' is not absolute");
                        return 2;
                    }
                    norm
                }
                None => format!("{from}.distrib"),
            };
            if from == to {
                eprintln!("dpkg-divert: cannot divert file '{from}' to itself");
                return 2;
            }

            let owner = if local {
                ":".to_string()
            } else {
                package.unwrap_or_else(|| ":".to_string())
            };
            let new_div = Diversion {
                from: from.clone(),
                to: to.clone(),
                package: owner,
            };

            if let Some(existing) = entries.iter().find(|d| d.from == from) {
                if existing == &new_div {
                    if !quiet {
                        println!("Leaving '{}'", existing.description());
                    }
                    return 0;
                }
                eprintln!(
                    "dpkg-divert: error: '{}' clashes with '{}'",
                    new_div.description(),
                    existing.description()
                );
                return 2;
            }
            if let Some(existing) = entries.iter().find(|d| d.to == to) {
                eprintln!(
                    "dpkg-divert: error: '{}' clashes with '{}'",
                    new_div.description(),
                    existing.description()
                );
                return 2;
            }

            if !quiet {
                println!("Adding '{}'", new_div.description());
            }
            if test_mode {
                return 0;
            }

            if rename {
                let src = root.join(from.trim_start_matches('/'));
                let dst = root.join(to.trim_start_matches('/'));
                if src.symlink_metadata().is_ok() && dst.symlink_metadata().is_err() {
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(err) = fs::rename(&src, &dst) {
                        eprintln!(
                            "dpkg-divert: error: failed to rename '{}' to '{}': {err}",
                            src.display(),
                            dst.display()
                        );
                        return 2;
                    }
                }
            }

            entries.push(new_div);
            if let Err(err) = save_diversions(&db_path, &entries) {
                eprintln!(
                    "dpkg-divert: error: failed to write {}: {err}",
                    db_path.display()
                );
                return 2;
            }
            0
        }
        DivertAction::Remove => {
            if operands.len() != 1 {
                eprintln!("dpkg-divert: --remove needs a single argument");
                return 2;
            }
            let from = normalize_path(&operands[0]);
            let Some(idx) = entries.iter().position(|d| d.from == from) else {
                if !quiet {
                    let desc = match (&package, local) {
                        (Some(pkg), false) => format!("any diversion of {from} by {pkg}"),
                        (_, true) => format!("local diversion of {from}"),
                        _ => format!("any diversion of {from}"),
                    };
                    println!("No diversion '{desc}', none removed.");
                }
                return 0;
            };

            let existing = &entries[idx];
            if local && !existing.is_local() {
                eprintln!(
                    "dpkg-divert: error: mismatch on package\n  when removing 'local diversion of {from}'\n  found '{}'",
                    existing.description()
                );
                return 2;
            }
            if let Some(ref pkg) = package
                && existing.package != *pkg
            {
                eprintln!(
                    "dpkg-divert: error: mismatch on package\n  when removing 'diversion of {from} by {pkg}'\n  found '{}'",
                    existing.description()
                );
                return 2;
            }
            if let Some(ref to) = divert_to {
                let norm_to = normalize_path(to);
                if existing.to != norm_to {
                    eprintln!(
                        "dpkg-divert: error: mismatch on divert-to\n  when removing 'diversion of {from} to {norm_to}'\n  found '{}'",
                        existing.description()
                    );
                    return 2;
                }
            }

            let removed = entries[idx].clone();
            if !quiet {
                println!("Removing '{}'", removed.description());
            }
            if test_mode {
                return 0;
            }

            if rename {
                let src = root.join(removed.to.trim_start_matches('/'));
                let dst = root.join(removed.from.trim_start_matches('/'));
                if src.symlink_metadata().is_ok() && dst.symlink_metadata().is_err() {
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(err) = fs::rename(&src, &dst) {
                        eprintln!(
                            "dpkg-divert: error: failed to rename '{}' to '{}': {err}",
                            src.display(),
                            dst.display()
                        );
                        return 2;
                    }
                }
            }

            entries.remove(idx);
            if let Err(err) = save_diversions(&db_path, &entries) {
                eprintln!(
                    "dpkg-divert: error: failed to write {}: {err}",
                    db_path.display()
                );
                return 2;
            }
            0
        }
    }
}

fn set_action(slot: &mut Option<DivertAction>, next: DivertAction) -> bool {
    if slot.is_some() {
        eprintln!("dpkg-divert: conflicting action options");
        return false;
    }
    *slot = Some(next);
    true
}

fn print_divert_help() {
    println!(
        "Usage: dpkg-divert [option...] <command>\n\
         \n\
         Pure-Rust dpkg-divert applet (rustbox-apt).\n\
         \n\
         Commands:\n\
         \x20 [--add] <file>        add a diversion\n\
         \x20 --remove <file>       remove the diversion\n\
         \x20 --list [glob-pattern] show file diversions\n\
         \x20 --listpackage <file>  show what package diverts the file\n\
         \x20 --truename <file>     return the diverted file\n\
         \n\
         Options:\n\
         \x20 --package <package>   name of the package whose copy of <file> will not be diverted\n\
         \x20 --local               all packages' versions are diverted\n\
         \x20 --divert <divert-to>  the name used by other packages' versions\n\
         \x20 --rename              actually move the file aside (or back)\n\
         \x20 --no-rename           do not move the file aside (or back)\n\
         \x20 --admindir <dir>      set dpkg admin directory (default: /var/lib/dpkg)\n\
         \x20 --instdir <dir>       set installation directory\n\
         \x20 --root <dir>          set root directory\n\
         \x20 --test                don't do anything, just demonstrate\n\
         \x20 --quiet               quiet operation, minimal output"
    );
}

fn normalize_path(p: &str) -> String {
    let trimmed = p.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn load_diversions(path: &Path) -> Vec<Diversion> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut lines = content.lines();
    let mut out = Vec::new();
    while let (Some(from), Some(to), Some(package)) = (lines.next(), lines.next(), lines.next()) {
        if !from.is_empty() && !to.is_empty() && !package.is_empty() {
            out.push(Diversion {
                from: from.to_string(),
                to: to.to_string(),
                package: package.to_string(),
            });
        }
    }
    out
}

fn save_diversions(path: &Path, entries: &[Diversion]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for d in entries {
        body.push_str(&d.from);
        body.push('\n');
        body.push_str(&d.to);
        body.push('\n');
        body.push_str(&d.package);
        body.push('\n');
    }
    fs::write(path, body)
}

/// Entry point for `dpkg-trigger`.
///
/// Lightweight Debian `dpkg-trigger` shim for maintainer scripts:
/// - `--check-supported` exits `0`
/// - `<trigger-name>` validates arguments and exits `0` cleanly.
pub fn run_dpkg_trigger(args: Vec<OsString>) -> i32 {
    let mut check_supported = false;
    let mut operands: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-?" | "-h" | "--help" => {
                println!(
                    "Usage: dpkg-trigger [option...] <trigger-name>\n\
                     \x20      dpkg-trigger [option...] --check-supported\n\
                     \n\
                     Pure-Rust dpkg-trigger applet (rustbox-apt).\n\
                     \n\
                     Options:\n\
                     \x20 --check-supported       check if the running dpkg supports triggers\n\
                     \x20 --by-package=<package>  override trigger awaiter\n\
                     \x20 --await                 package awaiting trigger processing\n\
                     \x20 --no-await              no package needs to await the trigger\n\
                     \x20 --no-act                just test - don't actually change anything\n\
                     \x20 --admindir=<dir>        set dpkg admin directory\n\
                     \x20 --root=<dir>            set root directory"
                );
                return 0;
            }
            "--version" => {
                println!("dpkg-trigger (RustBox {})", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--check-supported" => check_supported = true,
            "--await" | "--no-await" | "--no-act" => {}
            "--admindir" | "--root" | "--by-package" => {
                if iter.next().is_none() {
                    eprintln!("dpkg-trigger: option '{s}' requires an argument");
                    return 2;
                }
            }
            opt if opt.starts_with("--admindir=")
                || opt.starts_with("--root=")
                || opt.starts_with("--by-package=") => {}
            "--" => {
                for rest in iter {
                    operands.push(rest.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with('-') => {
                eprintln!("dpkg-trigger: unknown option '{opt}'");
                return 2;
            }
            _ => operands.push(s),
        }
    }

    if check_supported {
        return 0;
    }
    if operands.len() != 1 {
        eprintln!("dpkg-trigger: takes one argument, the trigger name");
        return 2;
    }
    0
}

fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dpkg_divert_add_query_rename_and_remove() {
        let root = temp_dir("rustbox-dpkg-divert");
        let admindir = root.join("var/lib/dpkg");
        let bin_dir = root.join("usr/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(bin_dir.join("ping"), b"orig-ping").unwrap();

        let root_str = root.to_string_lossy().to_string();
        let admin_str = admindir.to_string_lossy().to_string();

        // Add diversion with --rename.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--root",
                &root_str,
                "--admindir",
                &admin_str,
                "--package",
                "iputils-ping",
                "--divert",
                "/usr/bin/ping.distrib",
                "--rename",
                "--quiet",
                "--add",
                "/usr/bin/ping",
            ])),
            0
        );
        assert!(!bin_dir.join("ping").exists());
        assert_eq!(fs::read(bin_dir.join("ping.distrib")).unwrap(), b"orig-ping");

        // Idempotent re-add succeeds.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--root",
                &root_str,
                "--admindir",
                &admin_str,
                "--package",
                "iputils-ping",
                "--divert",
                "/usr/bin/ping.distrib",
                "--quiet",
                "--add",
                "/usr/bin/ping",
            ])),
            0
        );

        // Conflicting add fails with exit 2.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--root",
                &root_str,
                "--admindir",
                &admin_str,
                "--package",
                "other-pkg",
                "--add",
                "/usr/bin/ping",
            ])),
            2
        );

        // Verify stored 3-line DB format.
        let db_entries = load_diversions(&admindir.join("diversions"));
        assert_eq!(db_entries.len(), 1);
        assert_eq!(db_entries[0].from, "/usr/bin/ping");
        assert_eq!(db_entries[0].to, "/usr/bin/ping.distrib");
        assert_eq!(db_entries[0].package, "iputils-ping");

        // --list, --listpackage, --truename all succeed.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--admindir",
                &admin_str,
                "--list",
                "*ping*",
            ])),
            0
        );
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--admindir",
                &admin_str,
                "--listpackage",
                "/usr/bin/ping",
            ])),
            0
        );
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--admindir",
                &admin_str,
                "--truename",
                "/usr/bin/ping",
            ])),
            0
        );

        // Mismatched package on --remove fails with exit 2.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--root",
                &root_str,
                "--admindir",
                &admin_str,
                "--package",
                "wrong-pkg",
                "--remove",
                "/usr/bin/ping",
            ])),
            2
        );

        // Matching --remove --rename restores the file and clears the DB.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--root",
                &root_str,
                "--admindir",
                &admin_str,
                "--package",
                "iputils-ping",
                "--rename",
                "--quiet",
                "--remove",
                "/usr/bin/ping",
            ])),
            0
        );
        assert_eq!(fs::read(bin_dir.join("ping")).unwrap(), b"orig-ping");
        assert!(!bin_dir.join("ping.distrib").exists());
        assert!(load_diversions(&admindir.join("diversions")).is_empty());

        // Removing a non-existent diversion is a no-op returning 0.
        assert_eq!(
            run_dpkg_divert(os_args(&[
                "dpkg-divert",
                "--admindir",
                &admin_str,
                "--quiet",
                "--remove",
                "/usr/bin/ping",
            ])),
            0
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dpkg_trigger_modes() {
        assert_eq!(
            run_dpkg_trigger(os_args(&["dpkg-trigger", "--check-supported"])),
            0
        );
        assert_eq!(
            run_dpkg_trigger(os_args(&[
                "dpkg-trigger",
                "--no-await",
                "--by-package=iputils-ping",
                "update-ca-certificates",
            ])),
            0
        );
        assert_eq!(run_dpkg_trigger(os_args(&["dpkg-trigger"])), 2);
    }
}
