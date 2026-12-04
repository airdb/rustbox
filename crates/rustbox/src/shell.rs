//! Integration of `reubeno/brush` (`brush-shell`) as RustBox's `sh`, `ash`, `bash`, and `brush`
//! applets, with all RustBox applets wired into `brush_shell::bundled`.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::process::Command;

use crate::applets::{Applet, bundled_command_map};

/// Register all RustBox direct applets (`uutils/coreutils` + `rustbox-init`) into
/// `brush-shell`'s bundled-command registry so that commands executed inside the shell
/// resolve seamlessly to in-binary RustBox applets even without `/bin` symlinks.
pub fn install_bundled_applets(applets: &[Applet]) {
    brush_shell::bundled::install(bundled_command_map(applets));
}

/// Fast-path dispatcher for `rustbox --invoke-bundled <name> [args...]`.
pub fn maybe_dispatch_bundled() -> Option<i32> {
    brush_shell::bundled::maybe_dispatch()
}

/// Run `brush-shell` directly when RustBox was invoked via `argv[0]` (`sh`, `-sh`, `ash`, `bash`, `brush`).
pub fn run_via_argv0() -> ! {
    brush_shell::entry::run();
    unreachable!("brush_shell::entry::run always exits the process");
}

/// Run `brush-shell` when invoked in subcommand form (`rustbox sh [args...]`).
///
/// Replaces the current process in-place via `exec` with `argv[0]` set to the requested
/// shell applet name so `brush_shell::entry::run()` sees clean shell arguments, `$0`,
/// and login/POSIX flags without spawning an extra parent wrapper process.
pub fn run_subcommand(applet_name: &str, args: &[OsString], sh_mode: bool) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("rustbox: cannot determine path to running executable: {err}");
            return 126;
        }
    };

    let mut cmd = Command::new(exe);
    cmd.arg0(applet_name);

    // Enable POSIX `sh` compatibility mode when invoked as `sh`/`ash` unless the caller
    // is requesting help/version or already passed `--sh`.
    let is_meta_flag = args.first().is_some_and(|a| {
        let s = a.to_string_lossy();
        matches!(s.as_ref(), "-h" | "--help" | "-V" | "--version" | "--sh")
    });
    if sh_mode && !is_meta_flag {
        cmd.arg("--sh");
    }

    cmd.args(args);
    let err = cmd.exec();
    eprintln!("rustbox: failed to exec shell '{applet_name}': {err}");
    126
}
