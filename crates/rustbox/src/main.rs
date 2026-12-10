//! RustBox — A BusyBox-style multi-call binary in Rust.
//!
//! Integrates:
//! - `uutils/coreutils` (GNU coreutils in Rust)
//! - `reubeno/brush` (POSIX/Bash-compatible shell in Rust, wired with bundled RustBox applets)
//! - `rustbox-init` (BusyBox-compatible PID 1 `init`, `linuxrc`, `halt`, `poweroff`, `reboot`)

mod applets;
#[cfg(feature = "archive")]
mod archive;
#[cfg(any(
    feature = "coreutils-common",
    feature = "coreutils-tier1",
    feature = "coreutils-unix"
))]
mod coreutils;
#[cfg(feature = "utils")]
mod find;
mod installer;
#[cfg(feature = "shell")]
mod shell;
#[cfg(feature = "utils")]
mod sysutils;
#[cfg(feature = "text")]
mod grep;
#[cfg(feature = "text")]
mod sed;
#[cfg(feature = "coreutils-tier1")]
mod uptime;

use std::ffi::OsString;
use std::path::Path;
use std::process;

#[cfg(any(
    feature = "coreutils-common",
    feature = "coreutils-tier1",
    feature = "coreutils-unix"
))]
use applets::AppletCategory;
use applets::{Applet, AppletKind};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const BUILD_TIME: &str = env!("RUSTBOX_BUILD_TIME");
const GIT_SHA: &str = env!("RUSTBOX_GIT_SHA");
const BUILD_TARGET: &str = env!("RUSTBOX_TARGET");

fn main() {
    let applets = applets::all_applets();

    // Wire all direct RustBox applets (coreutils + init) into brush's bundled-command
    // mechanism, and handle `--invoke-bundled <applet> [args...]` on the fast path.
    #[cfg(feature = "shell")]
    {
        shell::install_bundled_applets(&applets);
        if let Some(code) = shell::maybe_dispatch_bundled() {
            process::exit(code);
        }
    }

    let raw_args: Vec<OsString> = std::env::args_os().collect();
    if raw_args.is_empty() {
        print_usage(&applets, "rustbox");
        process::exit(0);
    }

    // 1. Multi-call dispatch via argv[0] (supports symlinks, hardlinks, and login shells like `-sh`).
    let invoked_name = extract_invoked_name(&raw_args[0]);
    let stripped_name = invoked_name.strip_prefix('-').unwrap_or(&invoked_name);

    if let Some(applet) = applets::find_applet(&applets, stripped_name) {
        let code = dispatch_via_argv0(applet, raw_args);
        process::exit(code);
    }

    // 2. Direct invocation as `rustbox [OPTION | APPLET [ARGS...]]`.
    if raw_args.len() < 2 {
        print_usage(&applets, &invoked_name);
        process::exit(0);
    }

    let first = raw_args[1].to_string_lossy();
    match first.as_ref() {
        "-h" | "--help" => {
            print_usage(&applets, &invoked_name);
            process::exit(0);
        }
        "-v" => {
            print_short_version();
            process::exit(0);
        }
        "-V" | "--version" => {
            print_version(&applets);
            process::exit(0);
        }
        "--list" => {
            process::exit(installer::print_list(&applets, false));
        }
        "--list-full" => {
            process::exit(installer::print_list(&applets, true));
        }
        "--install" => {
            process::exit(installer::install_links(&applets, &raw_args[2..]));
        }
        name => {
            let Some(applet) = applets::find_applet(&applets, name) else {
                eprintln!("{name}: applet not found");
                process::exit(127);
            };
            let code = dispatch_subcommand(applet, &raw_args[1..]);
            process::exit(code);
        }
    }
}

fn dispatch_via_argv0(applet: &Applet, raw_args: Vec<OsString>) -> i32 {
    match applet.kind {
        AppletKind::Direct(func) => func(raw_args),
        #[cfg(feature = "shell")]
        AppletKind::Shell { .. } => shell::run_via_argv0(),
    }
}

fn dispatch_subcommand(applet: &Applet, sub_args: &[OsString]) -> i32 {
    match applet.kind {
        AppletKind::Direct(func) => {
            #[cfg(any(
                feature = "coreutils-common",
                feature = "coreutils-tier1",
                feature = "coreutils-unix"
            ))]
            if applet.category == AppletCategory::Coreutils {
                uucore::set_utility_is_second_arg();
            }
            func(sub_args.to_vec())
        }
        #[cfg(feature = "shell")]
        AppletKind::Shell { sh_mode } => {
            shell::run_subcommand(applet.name, &sub_args[1..], sh_mode)
        }
    }
}

fn extract_invoked_name(argv0: &OsString) -> String {
    let raw = argv0.to_string_lossy();
    let (is_login, path_str) = match raw.strip_prefix('-') {
        Some(rest) if !rest.is_empty() => (true, rest),
        _ => (false, raw.as_ref()),
    };

    let base = Path::new(path_str)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path_str);

    if is_login {
        format!("-{base}")
    } else {
        base.to_string()
    }
}

fn format_build_meta() -> String {
    if GIT_SHA == "unknown" {
        format!("built {BUILD_TIME}, {BUILD_TARGET}")
    } else {
        format!("{GIT_SHA}, built {BUILD_TIME}, {BUILD_TARGET}")
    }
}

fn print_short_version() {
    println!("RustBox v{VERSION} ({})", format_build_meta());
}

fn print_version(applets: &[Applet]) {
    let parts: &[&str] = &[
        #[cfg(any(
            feature = "coreutils-common",
            feature = "coreutils-tier1",
            feature = "coreutils-unix"
        ))]
        "uutils/coreutils",
        #[cfg(feature = "shell")]
        "reubeno/brush",
        #[cfg(feature = "init")]
        "rustbox-init",
        #[cfg(feature = "apt")]
        "rustbox-apt",
    ];

    println!(
        "RustBox v{VERSION} ({}; {}, {} applets)",
        format_build_meta(),
        parts.join(" + "),
        applets.len()
    );
}

fn print_usage(applets: &[Applet], binary_name: &str) {
    print_version(applets);
    println!(
        "\n\
         Usage: {binary_name} [function [arguments]...]\n\
         \x20  or: {binary_name} --list[-full]\n\
         \x20  or: {binary_name} --install [-s] [DIR]\n\
         \x20  or: function [arguments]...\n\
         \n\
         RustBox is a single multi-call binary combining Rust implementations of\n\
         coreutils (uutils), a POSIX/Bash shell (brush), and BusyBox-compatible init.\n\
         \n\
         Currently defined functions ({}):",
        applets.len()
    );

    // Format applets wrapped cleanly at ~78 columns, just like BusyBox.
    let mut line = String::from("        ");
    for (i, applet) in applets.iter().enumerate() {
        let sep = if i + 1 < applets.len() { ", " } else { "" };
        let token = format!("{}{sep}", applet.name);
        if line.len() + token.len() > 78 && !line.trim().is_empty() {
            println!("{line}");
            line.clear();
            line.push_str("        ");
        }
        line.push_str(&token);
    }
    if !line.trim().is_empty() {
        println!("{line}");
    }
}
