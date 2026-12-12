//! `rustbox-init`: BusyBox-compatible PID 1 `init`, `linuxrc`, `halt`, `poweroff`, `reboot`,
//! `mount`, `umount`, plus container-friendly `systemctl` applet.

pub mod init;
pub mod inittab;
pub mod mount;
pub mod power;
mod process;
pub mod service;
mod signals;
pub mod watchdog;

use std::ffi::OsString;

use power::PowerAction;

/// Entry point for the `init` applet.
pub fn init_main(args: Vec<OsString>) -> i32 {
    init::init_main(args)
}

/// Entry point for the `linuxrc` applet (BusyBox alias for `init` used in initrd).
pub fn linuxrc_main(args: Vec<OsString>) -> i32 {
    init::init_main(args)
}

/// Entry point for the `halt` applet.
pub fn halt_main(args: Vec<OsString>) -> i32 {
    power::run_power_applet(PowerAction::Halt, args)
}

/// Entry point for the `poweroff` applet.
pub fn poweroff_main(args: Vec<OsString>) -> i32 {
    power::run_power_applet(PowerAction::PowerOff, args)
}

/// Entry point for the `reboot` applet.
pub fn reboot_main(args: Vec<OsString>) -> i32 {
    power::run_power_applet(PowerAction::Reboot, args)
}

/// Entry point for the container-friendly `systemctl` applet.
pub fn systemctl_main(args: Vec<OsString>) -> i32 {
    service::systemctl_main(args)
}

/// Entry point for the `mount` applet.
pub fn mount_main(args: Vec<OsString>) -> i32 {
    mount::mount_main(args)
}

/// Entry point for the `umount` applet.
pub fn umount_main(args: Vec<OsString>) -> i32 {
    mount::umount_main(args)
}
