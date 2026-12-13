//! Pure-Rust `which` applet.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub fn which_main(args: Vec<OsString>) -> i32 {
    let mut show_all = false;
    let mut silent = false;
    let mut targets: Vec<String> = Vec::new();
    let mut stop_flags = false;

    for raw in args.iter().skip(1) {
        let a = raw.to_string_lossy();
        if !stop_flags && a.starts_with('-') && a != "-" {
            if a == "--" {
                stop_flags = true;
                continue;
            }
            if a == "-h" || a == "--help" {
                println!("Usage: which [-a] [-s] COMMAND...\nLocate a command in PATH.");
                return 0;
            }
            for c in a[1..].chars() {
                match c {
                    'a' => show_all = true,
                    's' => silent = true,
                    other => {
                        eprintln!("which: invalid option '-{other}'");
                        return 2;
                    }
                }
            }
            continue;
        }
        targets.push(a.into_owned());
    }

    if targets.is_empty() {
        return 1;
    }

    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_env).collect();

    let mut all_found = true;
    for name in &targets {
        let matches = find_in_path(name, &dirs, show_all);
        if matches.is_empty() {
            all_found = false;
        } else if !silent {
            for m in matches {
                println!("{}", m.display());
            }
        }
    }

    if all_found { 0 } else { 1 }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn find_in_path(name: &str, dirs: &[PathBuf], all: bool) -> Vec<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable_file(&p) {
            vec![p]
        } else {
            Vec::new()
        };
    }

    let mut found = Vec::new();
    for dir in dirs {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            dir.join(name)
        };
        if is_executable_file(&candidate) {
            found.push(candidate);
            if !all {
                break;
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn which_finds_executable_in_custom_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-which-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let bin = tmp.join("demo-tool");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let matches = find_in_path("demo-tool", std::slice::from_ref(&tmp), false);
        assert_eq!(matches, vec![bin]);

        let _ = fs::remove_dir_all(&tmp);
    }
}
