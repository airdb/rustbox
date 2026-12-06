//! BusyBox-compatible `halt`, `poweroff`, and `reboot` applets plus Linux kernel
//! `reboot(2)` helpers.

use std::ffi::OsString;
use std::io;
use std::thread;
use std::time::Duration;

/// System power state transition requested by `halt`, `poweroff`, or `reboot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Halt,
    PowerOff,
    Reboot,
}

impl PowerAction {
    /// Applet name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Halt => "halt",
            Self::PowerOff => "poweroff",
            Self::Reboot => "reboot",
        }
    }

    /// Signal sent to PID 1 (`init`) matching BusyBox `init/halt.c`.
    pub const fn init_signal(self) -> libc::c_int {
        match self {
            Self::Halt => libc::SIGUSR1,
            Self::PowerOff => libc::SIGUSR2,
            Self::Reboot => libc::SIGTERM,
        }
    }
}

/// Disable immediate kernel reboot on Ctrl+Alt+Del so the kernel delivers `SIGINT`
/// to PID 1 instead. No-op on non-Linux targets.
pub fn disable_ctrl_alt_del() {
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::reboot(libc::RB_DISABLE_CAD);
    }
}

/// Flush filesystem buffers via POSIX `sync(2)`.
pub fn sync_filesystems() {
    unsafe {
        libc::sync();
    }
}

/// Perform the final kernel `reboot(2)` syscall on Linux.
/// On non-Linux systems, returns `ErrorKind::Unsupported`.
pub fn perform_kernel_reboot(action: PowerAction) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let cmd = match action {
            PowerAction::Halt => libc::RB_HALT_SYSTEM,
            PowerAction::PowerOff => libc::RB_POWER_OFF,
            PowerAction::Reboot => libc::RB_AUTOBOOT,
        };
        if unsafe { libc::reboot(cmd) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "kernel {} syscall is only supported on Linux",
                action.name()
            ),
        ))
    }
}

/// Signal the running `init` process (PID 1 by default, or `$RUSTBOX_INIT_PID` for local testing).
pub fn signal_init(action: PowerAction) -> io::Result<i32> {
    let target_pid: i32 = std::env::var("RUSTBOX_INIT_PID")
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(1);

    let rc = unsafe { libc::kill(target_pid, action.init_signal()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(target_pid)
}

/// Shared CLI implementation for `halt`, `poweroff`, and `reboot`.
pub fn run_power_applet(action: PowerAction, args: Vec<OsString>) -> i32 {
    let name = action.name();
    let mut delay_secs: u64 = 0;
    let mut force = false;
    let mut no_sync = false;
    let mut wtmp_only = false;

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "-h" | "--help" => {
                print_power_usage(name);
                return 0;
            }
            "-f" => force = true,
            "-n" => no_sync = true,
            "-w" => wtmp_only = true,
            "-d" => {
                let Some(val) = iter.next() else {
                    eprintln!("{name}: option '-d' requires an argument");
                    return 1;
                };
                match val.to_string_lossy().parse::<u64>() {
                    Ok(secs) => delay_secs = secs,
                    Err(_) => {
                        eprintln!("{name}: invalid delay '{}'", val.to_string_lossy());
                        return 1;
                    }
                }
            }
            opt if opt.starts_with('-') && opt.len() > 2 && !opt.starts_with("--") => {
                // Support combined short flags like `-nf` or `-fn`.
                for ch in opt[1..].chars() {
                    match ch {
                        'f' => force = true,
                        'n' => no_sync = true,
                        'w' => wtmp_only = true,
                        _ => {
                            eprintln!("{name}: unrecognized option '-{ch}'");
                            return 1;
                        }
                    }
                }
            }
            other => {
                eprintln!("{name}: unrecognized argument '{other}'");
                return 1;
            }
        }
    }

    if delay_secs > 0 {
        thread::sleep(Duration::from_secs(delay_secs));
    }

    if !no_sync {
        sync_filesystems();
    }

    if wtmp_only {
        return 0;
    }

    if force {
        if let Err(err) = perform_kernel_reboot(action) {
            eprintln!("{name}: force {} failed: {err}", action.name());
            return 1;
        }
        return 0;
    }

    match signal_init(action) {
        Ok(target_pid) => {
            #[cfg(target_os = "linux")]
            if target_pid == 1
                && std::env::var_os("RUSTBOX_INIT_PID").is_none()
                && let Ok(comm) = std::fs::read_to_string("/proc/1/comm")
            {
                let pid1 = comm.trim();
                if !matches!(pid1, "init" | "rustbox" | "linuxrc" | "systemd") {
                    eprintln!(
                        "{name}: sent signal to PID 1 ({pid1}), which may ignore it in this container/MicroVM.\n\
                         {name}: use '{name} -f' (or 'poweroff -f') to call kernel reboot(2) directly, or stop the main app process."
                    );
                }
            }
            let _ = target_pid;
            0
        }
        Err(err) => {
            eprintln!("{name}: failed to signal init: {err}");
            1
        }
    }
}

fn print_power_usage(name: &str) {
    println!(
        "Usage: {name} [-d DELAY] [-n] [-f] [-w]\n\
         \n\
         BusyBox-compatible {name} applet (rustbox-init).\n\
         \n\
         Options:\n\
         \x20 -d SEC    Delay interval before {name}\n\
         \x20 -n        Do not sync filesystems before {name}\n\
         \x20 -f        Force immediate kernel {name} without signaling init\n\
         \x20 -w        Only write wtmp shutdown record (no-op)\n\
         \x20 -h,--help Show this help message\n\
         \n\
         Environment:\n\
         \x20 RUSTBOX_INIT_PID  Override target init PID (default: 1) for local testing"
    );
}
