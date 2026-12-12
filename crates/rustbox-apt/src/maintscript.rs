//! Pure-Rust Debian `dpkg-maintscript-helper` applet for RustBox.
//!
//! Debian package maintainer scripts (`preinst`, `postinst`, `prerm`, `postrm`)
//! invoke `dpkg-maintscript-helper` to migrate conffiles and symlink/directory
//! transitions across package upgrades:
//! - `supports <command>`
//! - `rm_conffile <conffile> [prior-version [package]] -- "$@"`
//! - `mv_conffile <oldconffile> <newconffile> [prior-version [package]] -- "$@"`
//! - `symlink_to_dir <pathname> <old-target> [prior-version [package]] -- "$@"`
//! - `dir_to_symlink <pathname> <new-target> [prior-version [package]] -- "$@"`

use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{self as unix_fs, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::deb822::compare_versions;

const SUPPORTED_COMMANDS: &[&str] = &[
    "rm_conffile",
    "mv_conffile",
    "symlink_to_dir",
    "dir_to_symlink",
];

/// Entry point for the `dpkg-maintscript-helper` applet.
pub fn run_maintscript_helper(args: Vec<OsString>) -> i32 {
    let raw: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let Some((cmd, rest)) = raw.split_first() else {
        print_usage();
        return 0;
    };

    match cmd.as_str() {
        "-h" | "--help" => {
            print_usage();
            0
        }
        "--version" => {
            println!("dpkg-maintscript-helper (RustBox {})", env!("CARGO_PKG_VERSION"));
            0
        }
        "supports" => {
            let Some(sub) = rest.first() else {
                eprintln!("dpkg-maintscript-helper: 'supports' requires a command name");
                return 1;
            };
            if SUPPORTED_COMMANDS.contains(&sub.as_str()) {
                0
            } else {
                1
            }
        }
        "rm_conffile" => handle_rm_conffile(rest),
        "mv_conffile" => handle_mv_conffile(rest),
        "symlink_to_dir" => handle_symlink_to_dir(rest),
        "dir_to_symlink" => handle_dir_to_symlink(rest),
        other => {
            eprintln!("dpkg-maintscript-helper: unknown command '{other}'");
            1
        }
    }
}

fn root_dir() -> PathBuf {
    std::env::var_os("RUSTBOX_APT_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn resolve_in_root(abs_path: &str) -> PathBuf {
    root_dir().join(abs_path.trim_start_matches('/'))
}

/// Split `<helper-args...> -- <maintscript-args...>`.
fn split_at_double_dash(args: &[String]) -> (&[String], &[String]) {
    if let Some(pos) = args.iter().position(|a| a == "--") {
        (&args[..pos], &args[pos + 1..])
    } else {
        (args, &[])
    }
}

/// Returns `true` when we are running `postinst configure <old-version>` upgrading
/// from an older version (`<= prior_version`, or any non-empty `<old-version>` if `prior_version` is absent).
fn should_apply_upgrade(prior_version: Option<&str>, script_args: &[String]) -> bool {
    let script_name = std::env::var("DPKG_MAINTSCRIPT_NAME").unwrap_or_default();
    if !script_name.is_empty() && script_name != "postinst" {
        return false;
    }

    let action = script_args.first().map(String::as_str).unwrap_or("");
    let old_ver = script_args.get(1).map(String::as_str).unwrap_or("");

    // Fresh installs pass no prior version (`$2` is empty) -> nothing to migrate.
    if action != "configure" || old_ver.is_empty() {
        return false;
    }

    match prior_version {
        Some(pv) if !pv.is_empty() => compare_versions(old_ver, pv) != Ordering::Greater,
        _ => true,
    }
}

fn handle_rm_conffile(args: &[String]) -> i32 {
    let (cmd_args, script_args) = split_at_double_dash(args);
    let Some(conffile) = cmd_args.first() else {
        eprintln!("dpkg-maintscript-helper: rm_conffile requires <conffile>");
        return 1;
    };
    let prior_ver = cmd_args.get(1).map(String::as_str);

    if should_apply_upgrade(prior_ver, script_args) {
        let target = resolve_in_root(conffile);
        if target.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&target);
        }
    }
    0
}

fn handle_mv_conffile(args: &[String]) -> i32 {
    let (cmd_args, script_args) = split_at_double_dash(args);
    if cmd_args.len() < 2 {
        eprintln!("dpkg-maintscript-helper: mv_conffile requires <oldconffile> <newconffile>");
        return 1;
    }
    let old_path = resolve_in_root(&cmd_args[0]);
    let new_path = resolve_in_root(&cmd_args[1]);
    let prior_ver = cmd_args.get(2).map(String::as_str);

    if should_apply_upgrade(prior_ver, script_args)
        && old_path.is_file()
        && !new_path.exists()
    {
        if let Some(parent) = new_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::rename(&old_path, &new_path);
    }
    0
}

fn handle_symlink_to_dir(args: &[String]) -> i32 {
    let (cmd_args, script_args) = split_at_double_dash(args);
    if cmd_args.len() < 2 {
        eprintln!("dpkg-maintscript-helper: symlink_to_dir requires <pathname> <old-target>");
        return 1;
    }
    let path = resolve_in_root(&cmd_args[0]);
    let old_target = Path::new(&cmd_args[1]);
    let prior_ver = cmd_args.get(2).map(String::as_str);

    if should_apply_upgrade(prior_ver, script_args)
        && let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_symlink()
        && fs::read_link(&path).ok().as_deref() == Some(old_target)
    {
        let _ = fs::remove_file(&path);
        let _ = fs::create_dir_all(&path);
    }
    0
}

fn handle_dir_to_symlink(args: &[String]) -> i32 {
    let (cmd_args, script_args) = split_at_double_dash(args);
    if cmd_args.len() < 2 {
        eprintln!("dpkg-maintscript-helper: dir_to_symlink requires <pathname> <new-target>");
        return 1;
    }
    let path = resolve_in_root(&cmd_args[0]);
    let new_target = &cmd_args[1];
    let prior_ver = cmd_args.get(2).map(String::as_str);

    if should_apply_upgrade(prior_ver, script_args)
        && let Ok(meta) = fs::symlink_metadata(&path)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
        && fs::remove_dir(&path).is_ok()
    {
        let _ = unix_fs::symlink(new_target, &path);
    }
    0
}

fn print_usage() {
    println!(
        "Usage: dpkg-maintscript-helper <command> <parameter>... -- <maint-script-parameters>...\n\
         \n\
         Pure-Rust Debian dpkg-maintscript-helper applet (rustbox-apt).\n\
         \n\
         Commands:\n\
         \x20 supports <command>\n\
         \x20 rm_conffile <conffile> [prior-version [package]] -- \"$@\"\n\
         \x20 mv_conffile <oldconffile> <newconffile> [prior-version [package]] -- \"$@\"\n\
         \x20 symlink_to_dir <pathname> <old-target> [prior-version [package]] -- \"$@\"\n\
         \x20 dir_to_symlink <pathname> <new-target> [prior-version [package]] -- \"$@\""
    );
}

/// Container-friendly `invoke-rc.d` shim (`init-system-helpers` compatibility).
///
/// Honors `/usr/sbin/policy-rc.d` when present (exit `101` = action denied by policy,
/// matching official Debian Docker containers). Inside containers without `policy-rc.d`,
/// skips auto-starting daemons during `apt install` and exits `0` unless
/// `RUSTBOX_INVOKE_RC_RUN=1` is set.
pub fn run_invoke_rc_d(args: Vec<OsString>) -> i32 {
    let mut positional: Vec<String> = Vec::new();
    let mut quiet = false;

    for arg in args.into_iter().skip(1) {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: invoke-rc.d [OPTIONS] <service> <action>\n\
                     \n\
                     Container-friendly Debian invoke-rc.d shim (rustbox-apt).\n\
                     Skips daemon startup inside containers by default (set RUSTBOX_INVOKE_RC_RUN=1 to execute /etc/init.d/<service>)."
                );
                return 0;
            }
            "--quiet" | "-q" => quiet = true,
            "--force"
            | "--try-anyway"
            | "--disclose-deny"
            | "--query"
            | "--no-fallback"
            | "--skip-systemd-native" => {}
            opt if opt.starts_with('-') => {}
            _ => positional.push(s),
        }
    }

    let Some(service) = positional.first() else {
        return 0;
    };
    let action = positional.get(1).map(String::as_str).unwrap_or("status");

    // 1. Honor Debian /usr/sbin/policy-rc.d if present.
    let policy_rc = Path::new("/usr/sbin/policy-rc.d");
    if policy_rc.is_file()
        && let Ok(status) = std::process::Command::new(policy_rc)
            .args([service.as_str(), action])
            .status()
        && status.code() == Some(101)
    {
        return 0;
    }

    // 2. Inside containers, follow Debian Docker convention: do not auto-start daemons during apt install.
    let force_run = std::env::var("RUSTBOX_INVOKE_RC_RUN").is_ok_and(|v| v == "1");
    let in_container = Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var_os("container").is_some();

    if in_container && !force_run {
        if !quiet && std::env::var("RUSTBOX_APT_VERBOSE").is_ok_and(|v| v == "1") {
            eprintln!("invoke-rc.d: skipping '{service} {action}' inside container");
        }
        return 0;
    }

    // 3. Execute /etc/init.d/<service> <action> when present on non-container or opted-in hosts.
    let init_script = Path::new("/etc/init.d").join(service);
    if init_script.is_file() {
        let status = std::process::Command::new(&init_script).arg(action).status();
        return match status {
            Ok(s) => s.code().unwrap_or(0),
            Err(_) => 0,
        };
    }

    0
}

/// Container-friendly `update-rc.d` shim (`init-system-helpers` compatibility).
pub fn run_update_rc_d(args: Vec<OsString>) -> i32 {
    if args
        .iter()
        .skip(1)
        .any(|a| matches!(a.to_string_lossy().as_ref(), "-h" | "--help"))
    {
        println!(
            "Usage: update-rc.d [OPTIONS] <name> <action>...\n\
             \n\
             Container-friendly Debian update-rc.d no-op shim (rustbox-apt)."
        );
    }
    0
}

/// Container-friendly `deb-systemd-helper` shim for non-systemd environments.
///
/// Returns exit code `1` for query subcommands (`is-enabled`, `was-enabled`, `debian-installed`)
/// so Debian `postinst` scripts cleanly bypass systemd activation, and `0` for state-mutating
/// subcommands (`enable`, `disable`, `mask`, `unmask`, `purge`, `update-state`).
pub fn run_deb_systemd_helper(args: Vec<OsString>) -> i32 {
    for arg in args.into_iter().skip(1) {
        match arg.to_string_lossy().as_ref() {
            "-h" | "--help" => {
                println!(
                    "Usage: deb-systemd-helper [--quiet] <action> <unit>...\n\
                     \n\
                     Container-friendly Debian deb-systemd-helper shim for non-systemd hosts (rustbox-apt)."
                );
                return 0;
            }
            "--quiet" | "-q" => continue,
            "is-enabled" | "was-enabled" | "debian-installed" => return 1,
            _ => return 0,
        }
    }
    0
}

/// Container-friendly `deb-systemd-invoke` shim for non-systemd environments.
pub fn run_deb_systemd_invoke(args: Vec<OsString>) -> i32 {
    if args
        .iter()
        .skip(1)
        .any(|a| matches!(a.to_string_lossy().as_ref(), "-h" | "--help"))
    {
        println!(
            "Usage: deb-systemd-invoke <action> <unit>...\n\
             \n\
             Container-friendly Debian deb-systemd-invoke no-op shim for non-systemd hosts (rustbox-apt)."
        );
    }
    0
}

/// Entry point for `dpkg-realpath`.
///
/// Resolves a pathname relative to `DPKG_ROOT` (or `--root`/`--instdir`), following
/// symlinks within that root without escaping it. Used by Debian maintainer scripts
/// such as `debianutils.postinst`.
pub fn run_dpkg_realpath(args: Vec<OsString>) -> i32 {
    let mut root = std::env::var_os("DPKG_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut zero_terminated = false;
    let mut target: Option<String> = None;

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-?" | "-h" | "--help" => {
                println!(
                    "Usage: dpkg-realpath [option...] <pathname>\n\
                     \n\
                     Pure-Rust dpkg-realpath applet (rustbox-apt).\n\
                     \n\
                     Options:\n\
                     \x20 -z, --zero                end output line with NUL, not newline\n\
                     \x20 --instdir <directory>     set the root directory\n\
                     \x20 --root <directory>        set the root directory\n\
                     \x20 -?, --help                show this help message\n\
                     \x20 --version                 show the version"
                );
                return 0;
            }
            "--version" => {
                println!("dpkg-realpath (RustBox {})", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "-z" | "--zero" => zero_terminated = true,
            "--root" | "--instdir" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-realpath: option '{s}' requires a directory");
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
            "--" => {
                if let Some(next) = iter.next() {
                    target = Some(next.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with('-') => {
                eprintln!("dpkg-realpath: unknown option '{opt}'");
                return 2;
            }
            _ => {
                if target.is_some() {
                    eprintln!("dpkg-realpath: expected a single pathname argument");
                    return 2;
                }
                target = Some(s);
            }
        }
    }

    let Some(pathname) = target else {
        eprintln!("dpkg-realpath: missing pathname operand");
        return 2;
    };

    let resolved = resolve_dpkg_realpath(&root, &pathname);
    if zero_terminated {
        print!("{resolved}\0");
    } else {
        println!("{resolved}");
    }
    0
}

fn resolve_dpkg_realpath(root: &Path, pathname: &str) -> String {
    let initial = if pathname.starts_with('/') {
        PathBuf::from(pathname)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(pathname)
    };

    let mut pending: Vec<String> = initial
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => Some("..".to_string()),
            _ => None,
        })
        .collect();
    pending.reverse();

    let mut resolved_parts: Vec<String> = Vec::new();
    let mut hops = 0usize;

    while let Some(part) = pending.pop() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            resolved_parts.pop();
            continue;
        }

        resolved_parts.push(part);
        let mut host_path = root.to_path_buf();
        for seg in &resolved_parts {
            host_path.push(seg);
        }

        if hops < 40
            && let Ok(meta) = fs::symlink_metadata(&host_path)
            && meta.file_type().is_symlink()
            && let Ok(link_target) = fs::read_link(&host_path)
        {
            hops += 1;
            resolved_parts.pop();
            if link_target.is_absolute() {
                resolved_parts.clear();
            }
            let target_parts: Vec<String> = link_target
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    std::path::Component::ParentDir => Some("..".to_string()),
                    _ => None,
                })
                .collect();
            for seg in target_parts.into_iter().rev() {
                pending.push(seg);
            }
        }
    }

    if resolved_parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", resolved_parts.join("/"))
    }
}

/// Entry point for `dpkg-statoverride`.
///
/// Manages ownership and mode overrides recorded in `<admindir>/statoverride`
/// (`--list`, `--add`, `--remove`, `--update`, `--force`, `--quiet`).
pub fn run_dpkg_statoverride(args: Vec<OsString>) -> i32 {
    let mut root = std::env::var_os("DPKG_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut admindir: Option<PathBuf> = std::env::var_os("DPKG_ADMINDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut action: Option<&'static str> = None;
    let mut update = false;
    let mut force = false;
    let mut quiet = false;
    let mut operands: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-?" | "-h" | "--help" => {
                println!(
                    "Usage: dpkg-statoverride [option...] <command>\n\
                     \n\
                     Pure-Rust dpkg-statoverride applet (rustbox-apt).\n\
                     \n\
                     Commands:\n\
                     \x20 --add <user> <group> <mode> <file>   add a new override\n\
                     \x20 --remove <file>                      remove an override\n\
                     \x20 --list [glob-pattern]                list current overrides\n\
                     \n\
                     Options:\n\
                     \x20 --admindir <dir>   set dpkg admin directory (default: /var/lib/dpkg)\n\
                     \x20 --root <dir>       set root directory\n\
                     \x20 --instdir <dir>    set root directory\n\
                     \x20 --update           immediately update file owner/group/mode\n\
                     \x20 --force            force an action even if an override already exists\n\
                     \x20 --quiet            suppress normal output"
                );
                return 0;
            }
            "--version" => {
                println!("dpkg-statoverride (RustBox {})", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            "--add" => action = Some("add"),
            "--remove" => action = Some("remove"),
            "--list" => action = Some("list"),
            "--update" => update = true,
            "-q" | "--quiet" => quiet = true,
            "--force" | "--force-all" => force = true,
            opt if opt.starts_with("--force-") => force = true,
            "--root" | "--instdir" => {
                let Some(val) = iter.next() else {
                    eprintln!("dpkg-statoverride: option '{s}' requires a directory");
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
                    eprintln!("dpkg-statoverride: option '--admindir' requires a directory");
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
                eprintln!("dpkg-statoverride: unknown option '{opt}'");
                return 2;
            }
            _ => operands.push(s),
        }
    }

    let Some(act) = action else {
        eprintln!("dpkg-statoverride: need an action option (--add, --remove, or --list)");
        return 2;
    };

    let db_path = admindir
        .unwrap_or_else(|| root.join("var/lib/dpkg"))
        .join("statoverride");
    let mut entries = load_statoverrides(&db_path);

    match act {
        "list" => {
            let pattern = operands.first().map(String::as_str);
            let mut matched = false;
            for (u, g, m, p) in &entries {
                if pattern.is_none_or(|pat| simple_glob_match(pat, p)) {
                    matched = true;
                    if !quiet {
                        println!("{u} {g} {m} {p}");
                    }
                }
            }
            if matched { 0 } else { 1 }
        }
        "add" => {
            if operands.len() != 4 {
                eprintln!("dpkg-statoverride: --add needs four arguments: <user> <group> <mode> <file>");
                return 2;
            }
            let user = operands[0].clone();
            let group = operands[1].clone();
            let mode_str = operands[2].clone();
            let file_path = normalize_statoverride_path(&operands[3]);

            let Ok(mode_val) = u32::from_str_radix(&mode_str, 8) else {
                eprintln!("dpkg-statoverride: invalid mode '{mode_str}'");
                return 2;
            };

            if let Some(existing) = entries.iter_mut().find(|(_, _, _, p)| p == &file_path) {
                if !force {
                    eprintln!("dpkg-statoverride: an override for '{file_path}' already exists");
                    return 2;
                }
                *existing = (user.clone(), group.clone(), mode_str.clone(), file_path.clone());
            } else {
                entries.push((user.clone(), group.clone(), mode_str.clone(), file_path.clone()));
            }

            if let Err(err) = save_statoverrides(&db_path, &entries) {
                eprintln!("dpkg-statoverride: failed to write {}: {err}", db_path.display());
                return 2;
            }

            if update {
                let target_on_disk = root.join(file_path.trim_start_matches('/'));
                if target_on_disk.exists() {
                    let uid = resolve_uid(&root, &user);
                    let gid = resolve_gid(&root, &group);
                    if uid.is_some() || gid.is_some() {
                        let _ = unix_fs::chown(&target_on_disk, uid, gid);
                    }
                    let _ = fs::set_permissions(
                        &target_on_disk,
                        fs::Permissions::from_mode(mode_val & 0o7777),
                    );
                } else if !quiet {
                    eprintln!(
                        "dpkg-statoverride: warning: --update given but {file_path} does not exist"
                    );
                }
            }
            0
        }
        "remove" => {
            if operands.len() != 1 {
                eprintln!("dpkg-statoverride: --remove needs one argument: <file>");
                return 2;
            }
            let file_path = normalize_statoverride_path(&operands[0]);
            let before = entries.len();
            entries.retain(|(_, _, _, p)| p != &file_path);
            if entries.len() == before {
                if !quiet {
                    eprintln!("dpkg-statoverride: no override present for '{file_path}'");
                }
                return if force { 0 } else { 2 };
            }
            if let Err(err) = save_statoverrides(&db_path, &entries) {
                eprintln!("dpkg-statoverride: failed to write {}: {err}", db_path.display());
                return 2;
            }
            0
        }
        _ => 2,
    }
}

fn normalize_statoverride_path(p: &str) -> String {
    let trimmed = p.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn load_statoverrides(path: &Path) -> Vec<(String, String, String, String)> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(u), Some(g), Some(m), Some(p)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            out.push((u.to_string(), g.to_string(), m.to_string(), p.to_string()));
        }
    }
    out
}

fn save_statoverrides(path: &Path, entries: &[(String, String, String, String)]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    for (u, g, m, p) in entries {
        body.push_str(&format!("{u} {g} {m} {p}\n"));
    }
    fs::write(path, body)
}

fn resolve_uid(root: &Path, spec: &str) -> Option<u32> {
    if let Some(num) = spec.strip_prefix('#') {
        return num.parse::<u32>().ok();
    }
    if let Ok(num) = spec.parse::<u32>() {
        return Some(num);
    }
    let passwd_path = root.join("etc/passwd");
    let content = fs::read_to_string(&passwd_path)
        .or_else(|_| fs::read_to_string("/etc/passwd"))
        .ok()?;
    for line in content.lines() {
        let mut cols = line.split(':');
        if cols.next() == Some(spec) {
            let _pw = cols.next();
            return cols.next()?.parse::<u32>().ok();
        }
    }
    None
}

fn resolve_gid(root: &Path, spec: &str) -> Option<u32> {
    if let Some(num) = spec.strip_prefix('#') {
        return num.parse::<u32>().ok();
    }
    if let Ok(num) = spec.parse::<u32>() {
        return Some(num);
    }
    let group_path = root.join("etc/group");
    let content = fs::read_to_string(&group_path)
        .or_else(|_| fs::read_to_string("/etc/group"))
        .ok()?;
    for line in content.lines() {
        let mut cols = line.split(':');
        if cols.next() == Some(spec) {
            let _pw = cols.next();
            return cols.next()?.parse::<u32>().ok();
        }
    }
    None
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

    fn os_args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn supports_standard_commands() {
        assert_eq!(
            run_maintscript_helper(os_args(&["dpkg-maintscript-helper", "supports", "rm_conffile"])),
            0
        );
        assert_eq!(
            run_maintscript_helper(os_args(&["dpkg-maintscript-helper", "supports", "mv_conffile"])),
            0
        );
        assert_eq!(
            run_maintscript_helper(os_args(&[
                "dpkg-maintscript-helper",
                "supports",
                "symlink_to_dir"
            ])),
            0
        );
        assert_eq!(
            run_maintscript_helper(os_args(&[
                "dpkg-maintscript-helper",
                "supports",
                "dir_to_symlink"
            ])),
            0
        );
        assert_eq!(
            run_maintscript_helper(os_args(&["dpkg-maintscript-helper", "supports", "unknown_cmd"])),
            1
        );
    }

    #[test]
    fn fresh_install_commands_succeed_as_noop() {
        // Fresh `postinst configure` (no prior version `$2`) must return 0 cleanly.
        assert_eq!(
            run_maintscript_helper(os_args(&[
                "dpkg-maintscript-helper",
                "rm_conffile",
                "/etc/nonexistent.conf",
                "1.0-1~",
                "demo",
                "--",
                "configure"
            ])),
            0
        );
        assert_eq!(
            run_maintscript_helper(os_args(&[
                "dpkg-maintscript-helper",
                "mv_conffile",
                "/etc/old.conf",
                "/etc/new.conf",
                "1.0-1~",
                "--",
                "configure"
            ])),
            0
        );
    }

    #[test]
    fn init_system_helper_shims_return_expected_codes() {
        // Use a synthetic service name so the test never invokes a real host /etc/init.d/* script on Ubuntu CI runners.
        assert_eq!(
            run_invoke_rc_d(os_args(&[
                "invoke-rc.d",
                "--quiet",
                "rustbox-nonexistent-test-svc",
                "start"
            ])),
            0
        );
        assert_eq!(
            run_update_rc_d(os_args(&[
                "update-rc.d",
                "rustbox-nonexistent-test-svc",
                "defaults"
            ])),
            0
        );
        assert_eq!(
            run_deb_systemd_helper(os_args(&[
                "deb-systemd-helper",
                "--quiet",
                "was-enabled",
                "dpkg-db-backup.timer"
            ])),
            1
        );
        assert_eq!(
            run_deb_systemd_helper(os_args(&[
                "deb-systemd-helper",
                "enable",
                "dpkg-db-backup.timer"
            ])),
            0
        );
        assert_eq!(
            run_deb_systemd_invoke(os_args(&["deb-systemd-invoke", "start", "foo.service"])),
            0
        );
    }

    #[test]
    fn dpkg_realpath_resolves_symlinks_within_root() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-dpkg-realpath-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("usr/bin")).unwrap();
        unix_fs::symlink("usr/bin", tmp.join("bin")).unwrap();
        unix_fs::symlink("/usr/bin/which.debianutils", tmp.join("usr/bin/which")).unwrap();

        assert_eq!(
            resolve_dpkg_realpath(&tmp, "/bin/which"),
            "/usr/bin/which.debianutils"
        );
        assert_eq!(
            resolve_dpkg_realpath(&tmp, "/bin/../bin/nonexistent"),
            "/usr/bin/nonexistent"
        );
        assert_eq!(
            resolve_dpkg_realpath(&tmp, "/usr/bin/../bin/nonexistent"),
            "/usr/bin/nonexistent"
        );
        assert_eq!(
            run_dpkg_realpath(os_args(&[
                "dpkg-realpath",
                &format!("--root={}", tmp.display()),
                "/bin/which"
            ])),
            0
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn dpkg_statoverride_add_list_update_and_remove() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-dpkg-statoverride-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("var/log/nginx")).unwrap();
        let root_arg = format!("--root={}", tmp.display());

        // Not present initially -> exit 1
        assert_eq!(
            run_dpkg_statoverride(os_args(&[
                "dpkg-statoverride",
                &root_arg,
                "--list",
                "/var/log/nginx"
            ])),
            1
        );

        // Add with --update
        assert_eq!(
            run_dpkg_statoverride(os_args(&[
                "dpkg-statoverride",
                &root_arg,
                "--add",
                "--update",
                "0",
                "0",
                "0750",
                "/var/log/nginx"
            ])),
            0
        );
        let mode = fs::metadata(tmp.join("var/log/nginx"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o750);

        // Now --list matches exact and glob
        assert_eq!(
            run_dpkg_statoverride(os_args(&[
                "dpkg-statoverride",
                &root_arg,
                "--list",
                "/var/log/*"
            ])),
            0
        );

        // Remove entry
        assert_eq!(
            run_dpkg_statoverride(os_args(&[
                "dpkg-statoverride",
                &root_arg,
                "--remove",
                "/var/log/nginx"
            ])),
            0
        );
        assert_eq!(
            run_dpkg_statoverride(os_args(&[
                "dpkg-statoverride",
                &root_arg,
                "--list",
                "/var/log/nginx"
            ])),
            1
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
