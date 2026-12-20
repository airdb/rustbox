//! Pure-Rust Debian `dpkg-query` applet for RustBox.
//!
//! Queries the local dpkg status database (`<admindir>/status`) and installed
//! package file lists (`<admindir>/info/<pkg>.list`), supporting `-W/--show`
//! (with `-f/--showformat`), `-s/--status`, `-l/--list`, `-L/--listfiles`,
//! `-S/--search`, and `-c/--control-path`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::db::{DpkgDb, InstalledPackage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryAction {
    Show,
    Status,
    List,
    ListFiles,
    Search,
    ControlPath,
}

/// Entry point for `dpkg-query`.
pub fn run_dpkg_query(args: Vec<OsString>) -> i32 {
    let mut root = std::env::var_os("DPKG_ROOT")
        .or_else(|| std::env::var_os("RUSTBOX_APT_ROOT"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut admindir: Option<PathBuf> = std::env::var_os("DPKG_ADMINDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    let mut action: Option<QueryAction> = None;
    let mut showformat = "${binary:Package}\\t${Version}\\n".to_string();
    let mut operands: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-?" | "-h" | "--help" => {
                print_query_help();
                return 0;
            }
            "--version" => {
                println!("dpkg-query (RustBox {})", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "-W" | "--show" => action = Some(QueryAction::Show),
            "-s" | "--status" => action = Some(QueryAction::Status),
            "-l" | "--list" => action = Some(QueryAction::List),
            "-L" | "--listfiles" => action = Some(QueryAction::ListFiles),
            "-S" | "--search" => action = Some(QueryAction::Search),
            "-c" | "--control-path" => action = Some(QueryAction::ControlPath),
            "-f" | "--showformat" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-query: option '{s}' requires a format string");
                    return 2;
                };
                showformat = val.to_string_lossy().into_owned();
            }
            opt if opt.starts_with("--showformat=") => {
                showformat = opt["--showformat=".len()..].to_string();
            }
            opt if opt.starts_with("-f") && opt.len() > 2 => {
                showformat = opt[2..].to_string();
            }
            "--root" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-query: option '--root' requires a directory");
                    return 2;
                };
                root = PathBuf::from(val);
            }
            opt if opt.starts_with("--root=") => {
                root = PathBuf::from(&opt["--root=".len()..]);
            }
            "--admindir" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-query: option '--admindir' requires a directory");
                    return 2;
                };
                admindir = Some(PathBuf::from(val));
            }
            opt if opt.starts_with("--admindir=") => {
                admindir = Some(PathBuf::from(&opt["--admindir=".len()..]));
            }
            "--no-pager" => {}
            "--" => {
                for rest in iter {
                    operands.push(rest.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with('-') => {
                eprintln!("dpkg-query: unknown option '{opt}'");
                return 2;
            }
            _ => operands.push(s),
        }
    }

    let Some(act) = action else {
        eprintln!("dpkg-query: need an action option");
        return 2;
    };

    let dpkg_dir = admindir.unwrap_or_else(|| root.join("var/lib/dpkg"));
    let db = match DpkgDb::load_from_path(&dpkg_dir.join("status")) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("dpkg-query: error reading status db: {err}");
            return 2;
        }
    };

    match act {
        QueryAction::Show => cmd_show(&db, &showformat, &operands),
        QueryAction::Status => cmd_status(&db, &operands),
        QueryAction::List => cmd_list(&db, &operands),
        QueryAction::ListFiles => cmd_listfiles(&db, &dpkg_dir.join("info"), &operands),
        QueryAction::Search => cmd_search(&dpkg_dir.join("info"), &operands),
        QueryAction::ControlPath => cmd_control_path(&db, &dpkg_dir.join("info"), &operands),
    }
}

fn cmd_show(db: &DpkgDb, fmt: &str, patterns: &[String]) -> i32 {
    let mut stdout = io::stdout().lock();
    if patterns.is_empty() {
        for pkg in db.all() {
            let rendered = format_package(pkg, fmt);
            let _ = stdout.write_all(rendered.as_bytes());
        }
        return 0;
    }

    let mut had_miss = false;
    for pat in patterns {
        let matched = match_packages(db, pat);
        if matched.is_empty() {
            eprintln!("dpkg-query: no packages found matching {pat}");
            had_miss = true;
            continue;
        }
        for pkg in matched {
            let rendered = format_package(pkg, fmt);
            let _ = stdout.write_all(rendered.as_bytes());
        }
    }
    if had_miss { 1 } else { 0 }
}

fn cmd_status(db: &DpkgDb, names: &[String]) -> i32 {
    if names.is_empty() {
        eprintln!("dpkg-query: --status needs at least one package name argument");
        return 2;
    }
    let mut had_miss = false;
    for (i, raw_name) in names.iter().enumerate() {
        let name = strip_arch_qualifier(raw_name);
        match db.get(name) {
            Some(pkg) => {
                if i > 0 {
                    println!();
                }
                print!("{}", pkg.stanza.to_deb822());
            }
            None => {
                eprintln!(
                    "dpkg-query: package '{raw_name}' is not installed and no information is available"
                );
                had_miss = true;
            }
        }
    }
    if had_miss { 1 } else { 0 }
}

fn cmd_list(db: &DpkgDb, patterns: &[String]) -> i32 {
    let mut selected: Vec<&InstalledPackage> = Vec::new();
    let mut had_miss = false;

    if patterns.is_empty() {
        selected.extend(db.all());
    } else {
        for pat in patterns {
            let matched = match_packages(db, pat);
            if matched.is_empty() {
                eprintln!("dpkg-query: no packages found matching {pat}");
                had_miss = true;
            } else {
                for pkg in matched {
                    if !selected.iter().any(|p| p.name == pkg.name) {
                        selected.push(pkg);
                    }
                }
            }
        }
    }

    if !selected.is_empty() {
        println!(
            "Desired=Unknown/Install/Remove/Purge/Hold\n\
             | Status=Not/Inst/Conf-files/Unpacked/halF-conf/Half-inst/trig-aWait/Trig-pend\n\
             |/ Err?=(none)/Reinst-required (Status,Err: uppercase=bad)\n\
             ||/ {:<24} {:<24} {:<12} Description\n\
             +++-========================-========================-============-=================================",
            "Name", "Version", "Architecture"
        );
        for pkg in selected {
            let abbrev = status_abbrev(&pkg.status);
            let summary = pkg
                .stanza
                .get("Description")
                .and_then(|d| d.lines().next())
                .unwrap_or("");
            println!(
                "{:<3} {:<24} {:<24} {:<12} {}",
                abbrev, pkg.name, pkg.version, pkg.architecture, summary
            );
        }
    }

    if had_miss { 1 } else { 0 }
}

fn cmd_listfiles(db: &DpkgDb, info_dir: &Path, names: &[String]) -> i32 {
    if names.is_empty() {
        eprintln!("dpkg-query: --listfiles needs at least one package name argument");
        return 2;
    }
    let mut had_miss = false;
    for (i, raw_name) in names.iter().enumerate() {
        let name = strip_arch_qualifier(raw_name);
        if !db.is_installed(name) {
            eprintln!("dpkg-query: package '{raw_name}' is not installed");
            had_miss = true;
            continue;
        }
        if i > 0 {
            println!();
        }
        let list_path = info_dir.join(format!("{name}.list"));
        if let Ok(content) = fs::read_to_string(&list_path) {
            for line in content.lines() {
                if !line.is_empty() {
                    println!("{line}");
                }
            }
        }
    }
    if had_miss { 1 } else { 0 }
}

fn cmd_search(info_dir: &Path, patterns: &[String]) -> i32 {
    if patterns.is_empty() {
        eprintln!("dpkg-query: --search needs at least one file name pattern argument");
        return 2;
    }

    // Load all `<pkg>.list` files from `<admindir>/info/`.
    let mut pkg_files: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(entries) = fs::read_dir(info_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let fname = file_name.to_string_lossy();
            let Some(pkg) = fname.strip_suffix(".list") else {
                continue;
            };
            if let Ok(content) = fs::read_to_string(entry.path()) {
                let files: Vec<String> = content
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect();
                pkg_files.push((pkg.to_string(), files));
            }
        }
    }
    pkg_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut had_miss = false;
    for pat in patterns {
        let is_glob = pat.contains('*') || pat.contains('?') || pat.contains('[');
        // Map file path -> owning packages.
        let mut hits: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (pkg, files) in &pkg_files {
            for file in files {
                let matched = if is_glob {
                    simple_glob_match(pat, file)
                } else {
                    file.contains(pat.as_str())
                };
                if matched {
                    hits.entry(file.clone()).or_default().push(pkg.clone());
                }
            }
        }
        if hits.is_empty() {
            eprintln!("dpkg-query: no path found matching pattern {pat}");
            had_miss = true;
        } else {
            for (file, pkgs) in hits {
                println!("{}: {file}", pkgs.join(", "));
            }
        }
    }

    if had_miss { 1 } else { 0 }
}

fn cmd_control_path(db: &DpkgDb, info_dir: &Path, operands: &[String]) -> i32 {
    let Some(raw_pkg) = operands.first() else {
        eprintln!("dpkg-query: --control-path needs a package name argument");
        return 2;
    };
    let name = strip_arch_qualifier(raw_pkg);
    if !db.is_installed(name) {
        eprintln!("dpkg-query: package '{raw_pkg}' is not installed");
        return 1;
    }

    if let Some(ctrl_file) = operands.get(1) {
        let candidate = info_dir.join(format!("{name}.{ctrl_file}"));
        if candidate.is_file() {
            println!("{}", candidate.display());
        }
        return 0;
    }

    let prefix = format!("{name}.");
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(info_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            if fname.to_string_lossy().starts_with(&prefix) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    for p in found {
        println!("{}", p.display());
    }
    0
}

fn strip_arch_qualifier(name: &str) -> &str {
    name.split(':').next().unwrap_or(name)
}

fn match_packages<'a>(db: &'a DpkgDb, pat: &str) -> Vec<&'a InstalledPackage> {
    let clean = strip_arch_qualifier(pat);
    let is_glob = clean.contains('*') || clean.contains('?');
    if !is_glob {
        return db.get(clean).into_iter().collect();
    }
    db.all()
        .filter(|pkg| simple_glob_match(clean, &pkg.name))
        .collect()
}

/// Expand a Debian `dpkg-query` `--showformat` template for a package.
fn format_package(pkg: &InstalledPackage, fmt: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = fmt.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '\\' => out.push('\\'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            i += 2;
        } else if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
            if let Some(rel_end) = chars[i + 2..].iter().position(|&c| c == '}') {
                let spec: String = chars[i + 2..i + 2 + rel_end].iter().collect();
                let (field, width) = match spec.split_once(';') {
                    Some((f, w)) => (f, w.parse::<isize>().ok()),
                    None => (spec.as_str(), None),
                };
                let val = lookup_field(pkg, field);
                if let Some(w) = width {
                    let abs_w = w.unsigned_abs();
                    if w < 0 {
                        out.push_str(&format!("{val:<abs_w$}"));
                    } else {
                        out.push_str(&format!("{val:>abs_w$}"));
                    }
                } else {
                    out.push_str(&val);
                }
                i = i + 2 + rel_end + 1;
            } else {
                out.push(chars[i]);
                i += 1;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }

    out
}

fn lookup_field(pkg: &InstalledPackage, field: &str) -> String {
    match field.to_ascii_lowercase().as_str() {
        "binary:package" => pkg.name.clone(),
        "binary:summary" => pkg
            .stanza
            .get("Description")
            .and_then(|d| d.lines().next())
            .unwrap_or("")
            .to_string(),
        "db:status-want" => pkg
            .status
            .split_whitespace()
            .next()
            .unwrap_or("unknown")
            .to_string(),
        "db:status-eflag" => pkg
            .status
            .split_whitespace()
            .nth(1)
            .unwrap_or("ok")
            .to_string(),
        "db:status-status" => pkg
            .status
            .split_whitespace()
            .nth(2)
            .unwrap_or("not-installed")
            .to_string(),
        "db:status-abbrev" => status_abbrev(&pkg.status),
        "source:package" => pkg
            .stanza
            .get("Source")
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or(&pkg.name)
            .to_string(),
        "source:version" => pkg.version.clone(),
        _ => pkg.stanza.get(field).unwrap_or("").to_string(),
    }
}

fn status_abbrev(status: &str) -> String {
    let mut parts = status.split_whitespace();
    let want = match parts.next().unwrap_or("unknown") {
        "install" => 'i',
        "hold" => 'h',
        "deinstall" => 'r',
        "purge" => 'p',
        _ => 'u',
    };
    let eflag = match parts.next().unwrap_or("ok") {
        "reinstreq" => 'R',
        _ => ' ',
    };
    let state = match parts.next().unwrap_or("not-installed") {
        "installed" => 'i',
        "config-files" => 'c',
        "unpacked" => 'U',
        "half-configured" => 'F',
        "half-installed" => 'H',
        "triggers-awaited" => 'W',
        "triggers-pending" => 't',
        _ => 'n',
    };
    format!("{want}{state}{eflag}")
}

fn print_query_help() {
    println!(
        "Usage: dpkg-query [<option>...] <command>\n\
         \n\
         Pure-Rust dpkg-query applet (rustbox-apt).\n\
         \n\
         Commands:\n\
         \x20 -s, --status <package>...          display package status details\n\
         \x20 -l, --list [<pattern>...]          list packages concisely\n\
         \x20 -W, --show [<pattern>...]          show information on package(s)\n\
         \x20 -L, --listfiles <package>...       list files 'owned' by package(s)\n\
         \x20 -S, --search <pattern>...          find package(s) owning file(s)\n\
         \x20 -c, --control-path <package> [f]   print path for package control file\n\
         \n\
         Options:\n\
         \x20 --admindir=<dir>                   use <dir> instead of /var/lib/dpkg\n\
         \x20 --root=<dir>                       use <dir> as root directory\n\
         \x20 -f, --showformat=<format>          use alternative format for --show"
    );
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

    fn setup_fake_dpkg() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rustbox-dpkg-query-{}-{nanos}",
            std::process::id()
        ));
        let info = dir.join("info");
        fs::create_dir_all(&info).unwrap();
        fs::write(
            dir.join("status"),
            "Package: iputils-ping\n\
             Status: install ok installed\n\
             Architecture: arm64\n\
             Version: 3:20221126-1+deb12u1\n\
             Description: Tools to test the reachability of network hosts\n\
              The ping command sends ICMP ECHO_REQUEST.\n\n",
        )
        .unwrap();
        fs::write(
            info.join("iputils-ping.list"),
            "/usr/bin/ping\n/usr/share/doc/iputils-ping/copyright\n",
        )
        .unwrap();
        fs::write(info.join("iputils-ping.postinst"), "#!/bin/sh\nexit 0\n").unwrap();
        dir
    }

    #[test]
    fn format_package_expands_fields_and_virtual_fields() {
        let admindir = setup_fake_dpkg();
        let db = DpkgDb::load_from_path(&admindir.join("status")).unwrap();
        let pkg = db.get("iputils-ping").unwrap();

        assert_eq!(
            format_package(pkg, "${Status}\\n"),
            "install ok installed\n"
        );
        assert_eq!(
            format_package(pkg, "${binary:Package}\t${Version} (${db:Status-Status})"),
            "iputils-ping\t3:20221126-1+deb12u1 (installed)"
        );
        assert_eq!(format_package(pkg, "${db:Status-Abbrev}"), "ii ");
        assert_eq!(
            format_package(pkg, "${binary:Summary}"),
            "Tools to test the reachability of network hosts"
        );

        let _ = fs::remove_dir_all(&admindir);
    }

    #[test]
    fn dpkg_query_commands_and_exit_codes() {
        let admindir = setup_fake_dpkg();
        let admin_str = admindir.to_string_lossy().to_string();

        assert_eq!(
            run_dpkg_query(os_args(&[
                "dpkg-query",
                "--admindir",
                &admin_str,
                "-W",
                "-f",
                "${Version}\\n",
                "iputils-ping",
            ])),
            0
        );
        assert_eq!(
            run_dpkg_query(os_args(&[
                "dpkg-query",
                "--admindir",
                &admin_str,
                "-W",
                "nonexistent-pkg",
            ])),
            1
        );
        assert_eq!(
            run_dpkg_query(os_args(&[
                "dpkg-query",
                "--admindir",
                &admin_str,
                "-S",
                "/usr/bin/ping",
            ])),
            0
        );
        assert_eq!(
            run_dpkg_query(os_args(&[
                "dpkg-query",
                "--admindir",
                &admin_str,
                "-S",
                "/no/such/file",
            ])),
            1
        );
        assert_eq!(
            run_dpkg_query(os_args(&[
                "dpkg-query",
                "--admindir",
                &admin_str,
                "-c",
                "iputils-ping",
                "postinst",
            ])),
            0
        );

        let _ = fs::remove_dir_all(&admindir);
    }
}
