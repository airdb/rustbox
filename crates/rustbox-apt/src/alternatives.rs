//! Pure-Rust Debian `update-alternatives` implementation for RustBox.
//!
//! Many Debian packages (such as `vim`, `nano`, `awk`, `python3`, `gcc`, `nc`)
//! install versioned/variant binaries like `/usr/bin/vim.basic` and rely on
//! `update-alternatives --install ...` inside their `postinst` script to create
//! `/usr/bin/vim -> /etc/alternatives/vim -> /usr/bin/vim.basic`.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};

/// A single `--slave <link> <name> <path>` binding attached to a master alternative.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SlaveLink {
    link: String,
    name: String,
    path: String,
}

/// One registered candidate implementation for an alternative group.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    path: String,
    priority: i32,
    slaves: Vec<SlaveLink>,
}

/// Persistent state stored in `<admindir>/<name>` (default `/var/lib/dpkg/alternatives/<name>`).
#[derive(Debug, Clone)]
struct AlternativeGroup {
    name: String,
    mode: String, // "auto" or "manual"
    link: String,
    manual_path: Option<String>,
    candidates: Vec<Candidate>,
}

impl AlternativeGroup {
    fn select_best(&self, root: &Path) -> Option<&Candidate> {
        if self.mode == "manual"
            && let Some(ref manual) = self.manual_path
            && let Some(found) = self.candidates.iter().find(|c| c.path == *manual)
        {
            return Some(found);
        }

        // In auto mode, pick highest priority among existing paths (falling back to highest overall).
        self.candidates
            .iter()
            .filter(|c| resolve_in_root(root, &c.path).symlink_metadata().is_ok())
            .max_by_key(|c| c.priority)
            .or_else(|| self.candidates.iter().max_by_key(|c| c.priority))
    }

    fn serialize(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("mode={}\n", self.mode));
        out.push_str(&format!("link={}\n", self.link));
        if let Some(ref m) = self.manual_path {
            out.push_str(&format!("manual={m}\n"));
        }
        for c in &self.candidates {
            out.push_str(&format!("candidate={}\t{}\n", c.priority, c.path));
            for s in &c.slaves {
                out.push_str(&format!("slave={}\t{}\t{}\n", s.link, s.name, s.path));
            }
        }
        out
    }

    fn parse(name: &str, text: &str) -> Option<Self> {
        let mut mode = "auto".to_string();
        let mut link = String::new();
        let mut manual_path = None;
        let mut candidates: Vec<Candidate> = Vec::new();

        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(val) = line.strip_prefix("mode=") {
                mode = val.to_string();
            } else if let Some(val) = line.strip_prefix("link=") {
                link = val.to_string();
            } else if let Some(val) = line.strip_prefix("manual=") {
                if !val.is_empty() {
                    manual_path = Some(val.to_string());
                }
            } else if let Some(val) = line.strip_prefix("candidate=") {
                let mut parts = val.splitn(2, '\t');
                let prio = parts.next().and_then(|p| p.parse::<i32>().ok()).unwrap_or(0);
                let path = parts.next().unwrap_or("").to_string();
                if !path.is_empty() {
                    candidates.push(Candidate {
                        path,
                        priority: prio,
                        slaves: Vec::new(),
                    });
                }
            } else if let Some(val) = line.strip_prefix("slave=") {
                let parts: Vec<&str> = val.splitn(3, '\t').collect();
                if parts.len() == 3
                    && let Some(last) = candidates.last_mut()
                {
                    last.slaves.push(SlaveLink {
                        link: parts[0].to_string(),
                        name: parts[1].to_string(),
                        path: parts[2].to_string(),
                    });
                }
            }
        }

        if link.is_empty() {
            return None;
        }
        Some(Self {
            name: name.to_string(),
            mode,
            link,
            manual_path,
            candidates,
        })
    }
}

struct AltConfig {
    root: PathBuf,
    alt_dir: String,
    admin_dir: String,
    quiet: bool,
}

impl Default for AltConfig {
    fn default() -> Self {
        let root = std::env::var_os("RUSTBOX_APT_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        Self {
            root,
            alt_dir: "/etc/alternatives".to_string(),
            admin_dir: "/var/lib/dpkg/alternatives".to_string(),
            quiet: false,
        }
    }
}

impl AltConfig {
    fn state_path(&self, name: &str) -> PathBuf {
        resolve_in_root(&self.root, &self.admin_dir).join(name)
    }

    fn alt_link_abs(&self, name: &str) -> String {
        format!("{}/{name}", self.alt_dir.trim_end_matches('/'))
    }
}

enum AltAction {
    Install {
        link: String,
        name: String,
        path: String,
        priority: i32,
        slaves: Vec<SlaveLink>,
    },
    Remove {
        name: String,
        path: String,
    },
    RemoveAll {
        name: String,
    },
    Set {
        name: String,
        path: String,
    },
    Auto {
        name: String,
    },
    Display {
        name: String,
    },
    List {
        name: String,
    },
    GetSelections,
}

/// Entry point for the `update-alternatives` applet.
pub fn run_update_alternatives(args: Vec<OsString>) -> i32 {
    let mut cfg = AltConfig::default();
    let mut action: Option<AltAction> = None;

    let raw: Vec<String> = args
        .into_iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let mut i = 0usize;
    while i < raw.len() {
        match raw[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "-q" | "--quiet" => {
                cfg.quiet = true;
                i += 1;
            }
            "--verbose" | "--force" | "--skip-auto" | "--keep-missing-links" => {
                i += 1;
            }
            "--altdir" => {
                let Some(val) = raw.get(i + 1) else {
                    eprintln!("update-alternatives: --altdir requires a directory");
                    return 2;
                };
                cfg.alt_dir = val.clone();
                i += 2;
            }
            "--admindir" => {
                let Some(val) = raw.get(i + 1) else {
                    eprintln!("update-alternatives: --admindir requires a directory");
                    return 2;
                };
                cfg.admin_dir = val.clone();
                i += 2;
            }
            "--root" => {
                let Some(val) = raw.get(i + 1) else {
                    eprintln!("update-alternatives: --root requires a directory");
                    return 2;
                };
                cfg.root = PathBuf::from(val);
                i += 2;
            }
            opt if opt.starts_with("--root=") => {
                cfg.root = PathBuf::from(&opt["--root=".len()..]);
                i += 1;
            }
            "--install" => {
                if i + 4 >= raw.len() {
                    eprintln!(
                        "update-alternatives: --install needs <link> <name> <path> <priority>"
                    );
                    return 2;
                }
                let link = raw[i + 1].clone();
                let name = raw[i + 2].clone();
                let path = raw[i + 3].clone();
                let Ok(priority) = raw[i + 4].parse::<i32>() else {
                    eprintln!("update-alternatives: invalid priority '{}'", raw[i + 4]);
                    return 2;
                };
                i += 5;

                let mut slaves = Vec::new();
                while i < raw.len() && raw[i] == "--slave" {
                    if i + 3 >= raw.len() {
                        eprintln!("update-alternatives: --slave needs <link> <name> <path>");
                        return 2;
                    }
                    slaves.push(SlaveLink {
                        link: raw[i + 1].clone(),
                        name: raw[i + 2].clone(),
                        path: raw[i + 3].clone(),
                    });
                    i += 4;
                }

                action = Some(AltAction::Install {
                    link,
                    name,
                    path,
                    priority,
                    slaves,
                });
            }
            "--slave" => {
                // Handle `--slave` appearing even if interleaved with flags after `--install`.
                if i + 3 >= raw.len() {
                    eprintln!("update-alternatives: --slave needs <link> <name> <path>");
                    return 2;
                }
                let slave = SlaveLink {
                    link: raw[i + 1].clone(),
                    name: raw[i + 2].clone(),
                    path: raw[i + 3].clone(),
                };
                if let Some(AltAction::Install { ref mut slaves, .. }) = action {
                    slaves.push(slave);
                }
                i += 4;
            }
            "--remove" => {
                if i + 2 >= raw.len() {
                    eprintln!("update-alternatives: --remove needs <name> <path>");
                    return 2;
                }
                action = Some(AltAction::Remove {
                    name: raw[i + 1].clone(),
                    path: raw[i + 2].clone(),
                });
                i += 3;
            }
            "--remove-all" => {
                if i + 1 >= raw.len() {
                    eprintln!("update-alternatives: --remove-all needs <name>");
                    return 2;
                }
                action = Some(AltAction::RemoveAll {
                    name: raw[i + 1].clone(),
                });
                i += 2;
            }
            "--set" => {
                if i + 2 >= raw.len() {
                    eprintln!("update-alternatives: --set needs <name> <path>");
                    return 2;
                }
                action = Some(AltAction::Set {
                    name: raw[i + 1].clone(),
                    path: raw[i + 2].clone(),
                });
                i += 3;
            }
            "--auto" => {
                if i + 1 >= raw.len() {
                    eprintln!("update-alternatives: --auto needs <name>");
                    return 2;
                }
                action = Some(AltAction::Auto {
                    name: raw[i + 1].clone(),
                });
                i += 2;
            }
            "--display" | "--query" => {
                if i + 1 >= raw.len() {
                    eprintln!("update-alternatives: {} needs <name>", raw[i]);
                    return 2;
                }
                action = Some(AltAction::Display {
                    name: raw[i + 1].clone(),
                });
                i += 2;
            }
            "--list" => {
                if i + 1 >= raw.len() {
                    eprintln!("update-alternatives: --list needs <name>");
                    return 2;
                }
                action = Some(AltAction::List {
                    name: raw[i + 1].clone(),
                });
                i += 2;
            }
            "--get-selections" => {
                action = Some(AltAction::GetSelections);
                i += 1;
            }
            other => {
                eprintln!("update-alternatives: unrecognized option '{other}'");
                return 2;
            }
        }
    }

    let Some(act) = action else {
        print_usage();
        return 0;
    };

    let res = match act {
        AltAction::Install {
            link,
            name,
            path,
            priority,
            slaves,
        } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            for s in &slaves {
                if let Err(e) = validate_alternative_name(&s.name) {
                    eprintln!("update-alternatives: {e}");
                    return 2;
                }
            }
            cmd_install(&cfg, link, name, path, priority, slaves)
        }
        AltAction::Remove { name, path } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_remove(&cfg, &name, &path)
        }
        AltAction::RemoveAll { name } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_remove_all(&cfg, &name)
        }
        AltAction::Set { name, path } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_set(&cfg, &name, &path)
        }
        AltAction::Auto { name } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_auto(&cfg, &name)
        }
        AltAction::Display { name } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_display(&cfg, &name)
        }
        AltAction::List { name } => {
            if let Err(e) = validate_alternative_name(&name) {
                eprintln!("update-alternatives: {e}");
                return 2;
            }
            cmd_list(&cfg, &name)
        }
        AltAction::GetSelections => cmd_get_selections(&cfg),
    };

    match res {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("update-alternatives: error: {err}");
            2
        }
    }
}

fn cmd_install(
    cfg: &AltConfig,
    link: String,
    name: String,
    path: String,
    priority: i32,
    slaves: Vec<SlaveLink>,
) -> io::Result<()> {
    let mut group = load_group(cfg, &name)?.unwrap_or_else(|| AlternativeGroup {
        name: name.clone(),
        mode: "auto".to_string(),
        link: link.clone(),
        manual_path: None,
        candidates: Vec::new(),
    });
    group.link = link;

    if let Some(existing) = group.candidates.iter_mut().find(|c| c.path == path) {
        existing.priority = priority;
        existing.slaves = slaves;
    } else {
        group.candidates.push(Candidate {
            path,
            priority,
            slaves,
        });
    }

    apply_group(cfg, &group)?;
    save_group(cfg, &group)
}

fn cmd_remove(cfg: &AltConfig, name: &str, path: &str) -> io::Result<()> {
    let Some(mut group) = load_group(cfg, name)? else {
        return Ok(());
    };

    let old_slaves: Vec<SlaveLink> = group
        .candidates
        .iter()
        .filter(|c| c.path == path)
        .flat_map(|c| c.slaves.iter().cloned())
        .collect();

    group.candidates.retain(|c| c.path != path);
    if group.manual_path.as_deref() == Some(path) {
        group.mode = "auto".to_string();
        group.manual_path = None;
    }

    if group.candidates.is_empty() {
        remove_symlinks(cfg, &group.link, &group.name, &old_slaves);
        let _ = fs::remove_file(cfg.state_path(name));
        return Ok(());
    }

    apply_group(cfg, &group)?;
    save_group(cfg, &group)
}

fn cmd_remove_all(cfg: &AltConfig, name: &str) -> io::Result<()> {
    let Some(group) = load_group(cfg, name)? else {
        return Ok(());
    };
    let all_slaves: Vec<SlaveLink> = group
        .candidates
        .iter()
        .flat_map(|c| c.slaves.iter().cloned())
        .collect();
    remove_symlinks(cfg, &group.link, &group.name, &all_slaves);
    let _ = fs::remove_file(cfg.state_path(name));
    Ok(())
}

fn cmd_set(cfg: &AltConfig, name: &str, path: &str) -> io::Result<()> {
    let Some(mut group) = load_group(cfg, name)? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no alternatives for {name}"),
        ));
    };
    if !group.candidates.iter().any(|c| c.path == path) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("alternative {path} for {name} not registered"),
        ));
    }
    group.mode = "manual".to_string();
    group.manual_path = Some(path.to_string());
    apply_group(cfg, &group)?;
    save_group(cfg, &group)
}

fn cmd_auto(cfg: &AltConfig, name: &str) -> io::Result<()> {
    let Some(mut group) = load_group(cfg, name)? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no alternatives for {name}"),
        ));
    };
    group.mode = "auto".to_string();
    group.manual_path = None;
    apply_group(cfg, &group)?;
    save_group(cfg, &group)
}

fn cmd_display(cfg: &AltConfig, name: &str) -> io::Result<()> {
    let Some(group) = load_group(cfg, name)? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no alternatives for {name}"),
        ));
    };
    println!("{} - {} mode", group.name, group.mode);
    let alt_path = cfg.alt_link_abs(&group.name);
    if let Ok(target) = fs::read_link(resolve_in_root(&cfg.root, &alt_path)) {
        println!("  link currently points to {}", target.display());
    }
    for c in &group.candidates {
        println!("{} - priority {}", c.path, c.priority);
        for s in &c.slaves {
            println!("  slave {}: {}", s.name, s.path);
        }
    }
    if let Some(best) = group.select_best(&cfg.root) {
        println!(
            "Current 'best' version is '{}'.",
            best.path
        );
    }
    Ok(())
}

fn cmd_list(cfg: &AltConfig, name: &str) -> io::Result<()> {
    let Some(group) = load_group(cfg, name)? else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no alternatives for {name}"),
        ));
    };
    for c in &group.candidates {
        println!("{}", c.path);
    }
    Ok(())
}

fn cmd_get_selections(cfg: &AltConfig) -> io::Result<()> {
    let dir = resolve_in_root(&cfg.root, &cfg.admin_dir);
    if !dir.is_dir() {
        return Ok(());
    }
    let mut names: Vec<String> = fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();

    for name in names {
        if let Some(group) = load_group(cfg, &name)?
            && let Some(best) = group.select_best(&cfg.root)
        {
            println!("{:<24} {:<8} {}", group.name, group.mode, best.path);
        }
    }
    Ok(())
}

fn apply_group(cfg: &AltConfig, group: &AlternativeGroup) -> io::Result<()> {
    let Some(best) = group.select_best(&cfg.root) else {
        return Ok(());
    };

    // 1. /etc/alternatives/<name> -> <best.path>
    let alt_abs = cfg.alt_link_abs(&group.name);
    force_symlink(&cfg.root, &alt_abs, &best.path)?;

    // 2. <link> (e.g. /usr/bin/vim) -> /etc/alternatives/<name>
    force_symlink(&cfg.root, &group.link, &alt_abs)?;

    if !cfg.quiet {
        println!(
            "update-alternatives: using {} to provide {} ({}) in {} mode",
            best.path, group.link, group.name, group.mode
        );
    }

    // 3. Apply slaves (best-effort; skip slaves whose target file does not exist).
    for slave in &best.slaves {
        if slave.link == slave.path {
            continue;
        }
        if resolve_in_root(&cfg.root, &slave.path)
            .symlink_metadata()
            .is_err()
        {
            continue;
        }
        let slave_alt = cfg.alt_link_abs(&slave.name);
        let _ = force_symlink(&cfg.root, &slave_alt, &slave.path);
        let _ = force_symlink(&cfg.root, &slave.link, &slave_alt);
    }

    Ok(())
}

fn remove_symlinks(cfg: &AltConfig, link: &str, name: &str, slaves: &[SlaveLink]) {
    let _ = fs::remove_file(resolve_in_root(&cfg.root, link));
    let _ = fs::remove_file(resolve_in_root(&cfg.root, &cfg.alt_link_abs(name)));
    for s in slaves {
        let _ = fs::remove_file(resolve_in_root(&cfg.root, &s.link));
        let _ = fs::remove_file(resolve_in_root(&cfg.root, &cfg.alt_link_abs(&s.name)));
    }
}

fn force_symlink(root: &Path, link_abs: &str, target: &str) -> io::Result<()> {
    let trimmed = link_abs.trim_start_matches('/');
    // Never overwrite /bin/rustbox itself.
    if trimmed == "bin/rustbox" {
        return Ok(());
    }
    let dst = resolve_in_root(root, link_abs);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&dst) {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            return Ok(());
        }
        let _ = fs::remove_file(&dst);
    }
    unix_fs::symlink(target, &dst)
}

fn load_group(cfg: &AltConfig, name: &str) -> io::Result<Option<AlternativeGroup>> {
    let path = cfg.state_path(name);
    if !path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path)?;
    Ok(AlternativeGroup::parse(name, &text))
}

fn save_group(cfg: &AltConfig, group: &AlternativeGroup) -> io::Result<()> {
    let path = cfg.state_path(&group.name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, group.serialize())?;
    fs::rename(&tmp, &path)
}

/// Validate an alternative name to prevent path traversal outside `altdir` / `admindir`.
pub fn is_valid_alternative_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && !name.chars().any(char::is_whitespace)
}

fn validate_alternative_name(name: &str) -> Result<(), String> {
    if is_valid_alternative_name(name) {
        Ok(())
    } else {
        Err(format!("invalid alternative name '{name}'"))
    }
}

fn resolve_in_root(root: &Path, abs_path: &str) -> PathBuf {
    root.join(abs_path.trim_start_matches('/'))
}

fn print_usage() {
    println!(
        "Usage: update-alternatives [OPTIONS] COMMAND\n\
         \n\
         Pure-Rust Debian update-alternatives applet (rustbox-apt).\n\
         \n\
         Commands:\n\
         \x20 --install <link> <name> <path> <priority> [--slave <link> <name> <path>]...\n\
         \x20 --remove <name> <path>\n\
         \x20 --remove-all <name>\n\
         \x20 --set <name> <path>\n\
         \x20 --auto <name>\n\
         \x20 --display <name> | --query <name> | --list <name>\n\
         \x20 --get-selections\n\
         \n\
         Options:\n\
         \x20 --root DIR        Target root filesystem directory (default: /)\n\
         \x20 --altdir DIR      Alternative links directory (default: /etc/alternatives)\n\
         \x20 --admindir DIR    Administrative directory (default: /var/lib/dpkg/alternatives)\n\
         \x20 -q, --quiet       Suppress informational output\n\
         \x20 -h, --help        Show this help message"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_alternative_names_against_path_traversal() {
        for valid in ["editor", "vim", "python3.11", "x-www-browser", "awk.1.gz"] {
            assert!(is_valid_alternative_name(valid), "expected valid: {valid}");
        }
        for invalid in ["", ".", "..", "../evil", "a/b", "a\\b", "bad name", "nul\0byte"] {
            assert!(!is_valid_alternative_name(invalid), "expected invalid: {invalid}");
        }

        let rc = run_update_alternatives(vec![
            OsString::from("update-alternatives"),
            OsString::from("--install"),
            OsString::from("/usr/bin/foo"),
            OsString::from("../../etc/cron.d/pwn"),
            OsString::from("/bin/true"),
            OsString::from("10"),
        ]);
        assert_eq!(rc, 2);
    }
}
