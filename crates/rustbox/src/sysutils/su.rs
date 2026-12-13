//! PAM-free BusyBox-compatible `su` applet.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PasswdEntry {
    pub(super) name: String,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) home: String,
    pub(super) shell: String,
}

pub(super) fn parse_passwd_line(line: &str) -> Option<PasswdEntry> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() < 7 {
        return None;
    }
    Some(PasswdEntry {
        name: parts[0].to_string(),
        uid: parts[2].parse::<u32>().ok()?,
        gid: parts[3].parse::<u32>().ok()?,
        home: if parts[5].is_empty() {
            "/".to_string()
        } else {
            parts[5].to_string()
        },
        shell: if parts[6].is_empty() {
            "/bin/sh".to_string()
        } else {
            parts[6].to_string()
        },
    })
}

fn lookup_passwd_user(passwd_text: &str, username: &str) -> Option<PasswdEntry> {
    passwd_text
        .lines()
        .filter_map(parse_passwd_line)
        .find(|e| e.name == username)
}

fn lookup_supplementary_gids(group_text: &str, username: &str, primary_gid: u32) -> Vec<u32> {
    let mut gids = vec![primary_gid];
    for line in group_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(gid) = parts[2].parse::<u32>() else {
            continue;
        };
        if parts[3].split(',').any(|m| m.trim() == username) && !gids.contains(&gid) {
            gids.push(gid);
        }
    }
    gids
}

#[derive(Debug, Default)]
struct SuOpts {
    login: bool,
    preserve_env: bool,
    shell_override: Option<String>,
    command: Option<String>,
    target_user: String,
    extra_args: Vec<String>,
}

fn parse_su_args(args: &[String]) -> Result<SuOpts, String> {
    let mut opts = SuOpts {
        target_user: "root".to_string(),
        ..SuOpts::default()
    };
    let mut saw_user = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        match a.as_str() {
            "-" | "-l" | "--login" => opts.login = true,
            "-m" | "-p" | "--preserve-environment" => opts.preserve_env = true,
            "-s" | "--shell" => {
                let val = args.get(i).ok_or("option '-s' requires an argument")?;
                i += 1;
                opts.shell_override = Some(val.clone());
            }
            "-c" | "--command" => {
                let val = args.get(i).ok_or("option '-c' requires an argument")?;
                i += 1;
                opts.command = Some(val.clone());
            }
            "--" => {
                opts.extra_args.extend_from_slice(&args[i..]);
                break;
            }
            s if s.starts_with("--shell=") => {
                opts.shell_override = Some(s["--shell=".len()..].to_string());
            }
            s if s.starts_with("--command=") => {
                opts.command = Some(s["--command=".len()..].to_string());
            }
            s if s.starts_with('-') => return Err(format!("unrecognized option '{s}'")),
            user => {
                if !saw_user {
                    opts.target_user = user.to_string();
                    saw_user = true;
                } else {
                    opts.extra_args.push(user.to_string());
                }
            }
        }
    }
    Ok(opts)
}

pub fn su_main(args: Vec<OsString>) -> i32 {
    let str_args: Vec<String> = args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    if str_args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage: su [-l|-] [-m|-p] [-s SHELL] [-c COMMAND] [USER]\n\
             Run a shell or command as another user (PAM-free; requires root to switch UID)."
        );
        return 0;
    }

    let opts = match parse_su_args(&str_args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("su: {e}");
            return 1;
        }
    };

    let passwd_text = match fs::read_to_string("/etc/passwd") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("su: cannot read /etc/passwd: {e}");
            return 1;
        }
    };
    let Some(entry) = lookup_passwd_user(&passwd_text, &opts.target_user) else {
        eprintln!("su: user {} does not exist", opts.target_user);
        return 1;
    };

    let current_euid = unsafe { libc::geteuid() };
    if current_euid != 0 && current_euid != entry.uid {
        eprintln!("su: must be root to switch to user '{}'", entry.name);
        return 1;
    }

    let group_text = fs::read_to_string("/etc/group").unwrap_or_default();
    let supp_gids = lookup_supplementary_gids(&group_text, &entry.name, entry.gid);

    if current_euid == 0 {
        let libc_gids: Vec<libc::gid_t> = supp_gids.iter().map(|&g| g as libc::gid_t).collect();
        // Best-effort setgroups (some restricted user namespaces disallow setgroups).
        unsafe {
            let _ = libc::setgroups(libc_gids.len() as _, libc_gids.as_ptr());
        }
        if unsafe { libc::setgid(entry.gid as libc::gid_t) } != 0 {
            eprintln!("su: cannot set gid {}: {}", entry.gid, io::Error::last_os_error());
            return 1;
        }
        if unsafe { libc::setuid(entry.uid as libc::uid_t) } != 0 {
            eprintln!("su: cannot set uid {}: {}", entry.uid, io::Error::last_os_error());
            return 1;
        }
    }

    let shell = opts
        .shell_override
        .unwrap_or_else(|| entry.shell.clone());

    let mut cmd = Command::new(&shell);
    if opts.login {
        let base = Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sh");
        cmd.arg0(format!("-{base}"));
        if let Err(e) = std::env::set_current_dir(&entry.home) {
            eprintln!("su: warning: cannot change directory to '{}': {e}", entry.home);
        }
    }

    if !opts.preserve_env {
        if opts.login {
            let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".to_string());
            cmd.env_clear();
            cmd.env("TERM", term);
            let default_path = if entry.uid == 0 {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            } else {
                "/usr/local/bin:/usr/bin:/bin"
            };
            cmd.env("PATH", default_path);
        }
        cmd.env("HOME", &entry.home);
        cmd.env("USER", &entry.name);
        cmd.env("LOGNAME", &entry.name);
        cmd.env("SHELL", &shell);
    }

    if let Some(ref c) = opts.command {
        cmd.arg("-c").arg(c);
    }
    for extra in &opts.extra_args {
        cmd.arg(extra);
    }

    let err = cmd.exec();
    eprintln!("su: failed to execute '{shell}': {err}");
    126
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_passwd_group_and_su_args() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nshell:*:1000:1000:Terminal:/home/shell:/bin/bash\n";
        let group = "root:x:0:\nsudo:x:27:shell\nusers:x:100:alice,shell\n";
        let entry = lookup_passwd_user(passwd, "shell").expect("find shell");
        assert_eq!(entry.uid, 1000);
        assert_eq!(entry.gid, 1000);
        assert_eq!(entry.home, "/home/shell");
        assert_eq!(entry.shell, "/bin/bash");

        let gids = lookup_supplementary_gids(group, "shell", entry.gid);
        assert_eq!(gids, vec![1000, 27, 100]);

        let opts = parse_su_args(&[
            "-".to_string(),
            "shell".to_string(),
            "-c".to_string(),
            "id".to_string(),
        ])
        .unwrap();
        assert!(opts.login);
        assert_eq!(opts.target_user, "shell");
        assert_eq!(opts.command.as_deref(), Some("id"));
    }
}
