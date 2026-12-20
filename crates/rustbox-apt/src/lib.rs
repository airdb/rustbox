//! `rustbox-apt`: Pure-Rust APT (`apt`, `apt-get`), `dpkg`, `dpkg-maintscript-helper`, and `update-alternatives` applets for RustBox.

pub mod alternatives;
pub mod cli;
pub mod config;
pub mod db;
pub mod deb;
pub mod deb822;
pub mod debconf;
pub mod divert;
pub mod maintscript;
pub mod pgp;
pub mod query;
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

/// Entry point for the `dpkg-divert` applet.
pub fn dpkg_divert_main(args: Vec<OsString>) -> i32 {
    divert::run_dpkg_divert(args)
}

/// Entry point for the `dpkg-maintscript-helper` applet.
pub fn dpkg_maintscript_helper_main(args: Vec<OsString>) -> i32 {
    maintscript::run_maintscript_helper(args)
}

/// Entry point for the `dpkg-query` applet.
pub fn dpkg_query_main(args: Vec<OsString>) -> i32 {
    query::run_dpkg_query(args)
}

/// Entry point for the `dpkg-realpath` applet.
pub fn dpkg_realpath_main(args: Vec<OsString>) -> i32 {
    maintscript::run_dpkg_realpath(args)
}

/// Entry point for the `dpkg-statoverride` applet.
pub fn dpkg_statoverride_main(args: Vec<OsString>) -> i32 {
    maintscript::run_dpkg_statoverride(args)
}

/// Entry point for the `dpkg-trigger` applet.
pub fn dpkg_trigger_main(args: Vec<OsString>) -> i32 {
    divert::run_dpkg_trigger(args)
}

/// Entry point for the `invoke-rc.d` applet.
pub fn invoke_rc_d_main(args: Vec<OsString>) -> i32 {
    maintscript::run_invoke_rc_d(args)
}

/// Entry point for the `update-rc.d` applet.
pub fn update_rc_d_main(args: Vec<OsString>) -> i32 {
    maintscript::run_update_rc_d(args)
}

/// Entry point for the `deb-systemd-helper` applet.
pub fn deb_systemd_helper_main(args: Vec<OsString>) -> i32 {
    maintscript::run_deb_systemd_helper(args)
}

/// Entry point for the `deb-systemd-invoke` applet.
pub fn deb_systemd_invoke_main(args: Vec<OsString>) -> i32 {
    maintscript::run_deb_systemd_invoke(args)
}

/// Entry point for the `update-alternatives` applet.
pub fn update_alternatives_main(args: Vec<OsString>) -> i32 {
    alternatives::run_update_alternatives(args)
}
