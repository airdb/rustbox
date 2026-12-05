//! `rustbox-apt`: Pure-Rust APT (`apt`, `apt-get`), `dpkg`, `dpkg-maintscript-helper`, and `update-alternatives` applets for RustBox.

pub mod alternatives;
pub mod cli;
pub mod config;
pub mod db;
pub mod deb;
pub mod deb822;
pub mod maintscript;
pub mod repo;
pub mod resolver;
pub mod sources;

use std::ffi::OsString;

/// Entry point for the `apt` applet.
pub fn apt_main(args: Vec<OsString>) -> i32 {
    cli::run_apt(args, "apt")
}

/// Entry point for the `apt-get` applet.
pub fn apt_get_main(args: Vec<OsString>) -> i32 {
    cli::run_apt(args, "apt-get")
}

/// Entry point for the `dpkg` applet.
pub fn dpkg_main(args: Vec<OsString>) -> i32 {
    cli::run_dpkg(args)
}

/// Entry point for the `dpkg-maintscript-helper` applet.
pub fn dpkg_maintscript_helper_main(args: Vec<OsString>) -> i32 {
    maintscript::run_maintscript_helper(args)
}

/// Entry point for the `update-alternatives` applet.
pub fn update_alternatives_main(args: Vec<OsString>) -> i32 {
    alternatives::run_update_alternatives(args)
}
