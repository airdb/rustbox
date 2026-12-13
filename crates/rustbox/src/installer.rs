//! BusyBox-compatible `--list`, `--list-full`, and `--install [-s] [DIR]` implementation.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};

use crate::applets::Applet;

/// Print all compiled-in applets, one per line (with optional BusyBox relative paths).
pub fn print_list(applets: &[Applet], full_paths: bool) -> i32 {
    let mut out = io::stdout().lock();
    for applet in applets {
        let line = if full_paths {
            applet.install_dir.full_rel_path(applet.name)
        } else {
            applet.name.to_string()
        };
        if let Err(err) = writeln!(out, "{line}") {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return 0;
            }
            eprintln!("rustbox: write error: {err}");
            return 1;
        }
    }
    0
}

/// Install symlinks (`-s`, optionally `--relative`) or hardlinks for every applet under
/// `DIR` (default `/`), following BusyBox's `bin/`, `sbin/`, `usr/bin/`, `usr/sbin/` layout.
pub fn install_links(applets: &[Applet], args: &[OsString]) -> i32 {
    let mut symlink = false;
    let mut relative = false;
    let mut target_root: Option<PathBuf> = None;

    for arg in args {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "-s" => symlink = true,
            "-r" | "--relative" => {
                symlink = true;
                relative = true;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: rustbox --install [-s] [--relative] [DIR]\n\
                     \n\
                     Install links for all RustBox applets into DIR (default: /).\n\
                     \x20 -s             Create symbolic links instead of hard links\n\
                     \x20 -r, --relative Create portable relative symlinks to bin/rustbox (implies -s)"
                );
                return 0;
            }
            other if other.starts_with('-') => {
                eprintln!("rustbox: --install: unrecognized option '{other}'");
                return 1;
            }
            _ => {
                if target_root.is_some() {
                    eprintln!("rustbox: --install: too many arguments");
                    return 1;
                }
                target_root = Some(PathBuf::from(arg));
            }
        }
    }

    let root = target_root.unwrap_or_else(|| PathBuf::from("/"));
    let exe = if relative {
        std::env::current_exe().and_then(fs::canonicalize).ok()
    } else {
        match std::env::current_exe().and_then(fs::canonicalize) {
            Ok(p) => Some(p),
            Err(err) => {
                eprintln!("rustbox: cannot resolve current executable path: {err}");
                return 1;
            }
        }
    };

    let mut installed = 0usize;
    let mut errors = 0usize;

    for applet in applets {
        let dir = if applet.install_dir.rel_dir().is_empty() {
            root.clone()
        } else {
            root.join(applet.install_dir.rel_dir())
        };

        if let Err(err) = fs::create_dir_all(&dir) {
            eprintln!("rustbox: failed to create '{}': {err}", dir.display());
            errors += 1;
            continue;
        }

        let link_path = dir.join(applet.name);
        if exe.as_ref().is_some_and(|e| *e == link_path) {
            continue;
        }

        let link_target: PathBuf = if relative {
            PathBuf::from(applet.install_dir.relative_rustbox_target())
        } else {
            exe.clone().expect("exe resolved for non-relative install")
        };

        if let Err(err) = create_link(&link_target, &link_path, symlink) {
            eprintln!(
                "rustbox: failed to link '{}' -> '{}': {err}",
                link_path.display(),
                link_target.display()
            );
            errors += 1;
        } else {
            installed += 1;
        }
    }

    if errors > 0 {
        eprintln!(
            "rustbox: installed {installed} applets into '{}' with {errors} error(s)",
            root.display()
        );
        1
    } else {
        0
    }
}

fn create_link(exe: &Path, dst: &Path, symlink: bool) -> io::Result<()> {
    if dst.symlink_metadata().is_ok() {
        fs::remove_file(dst)?;
    }
    if symlink {
        unix_fs::symlink(exe, dst)
    } else {
        fs::hard_link(exe, dst)
    }
}
