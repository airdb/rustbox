//! Container-friendly pure-Rust `systemctl` applet for RustBox.
//!
//! Works without `systemd` as PID 1 (ideal for `FROM scratch` Docker containers
//! and `rustbox-init` systems):
//! - Parses systemd `.service` unit files (`/etc/systemd/system`, `/lib/systemd/system`,
//!   `/usr/lib/systemd/system`) and executes `ExecStart`/`ExecStop`/`ExecReload` directly,
//!   including `User=`/`Group=` credential drops and `EnvironmentFile=` loading.
//! - Falls back to SysV `/etc/init.d/<name>` scripts only when no `.service` unit file exists.
//! - Tracks managed service PIDs & logs in `/run/rustbox-svc/` (and respects unit `PIDFile=`).
//! - Delegates `systemctl reboot|poweroff|halt` directly to `rustbox-init::power`.

mod runtime;
mod status;
mod unit;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::power::{self, PowerAction};

pub use unit::{ServiceUnit, parse_service_unit};

use runtime::{
    is_service_alive, read_live_pid, run_oneshot_command, should_skip_missing_ignored,
    signal_service_process, spawn_service_process, wait_for_pidfile,
};
use status::{append_service_journal, cmd_system_status, cmd_unit_status};
use unit::{discover_units, load_service_unit, strip_exec_prefix, unit_symlink_target};

pub(super) struct SvcConfig {
    pub(super) root: PathBuf,
}

impl Default for SvcConfig {
    fn default() -> Self {
        let root = std::env::var_os("RUSTBOX_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        Self { root }
    }
}

impl SvcConfig {
    pub(super) fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }

    pub(super) fn run_dir(&self) -> PathBuf {
        self.path("run/rustbox-svc")
    }

    pub(super) fn pid_path(&self, svc: &str) -> PathBuf {
        self.run_dir().join(format!("{svc}.pid"))
    }

    pub(super) fn log_path(&self, svc: &str) -> PathBuf {
        self.run_dir().join(format!("{svc}.log"))
    }

    pub(super) fn wants_link(&self, svc: &str) -> PathBuf {
        self.path(&format!(
            "etc/systemd/system/multi-user.target.wants/{svc}.service"
        ))
    }

    pub(super) fn init_d_script(&self, svc: &str) -> PathBuf {
        self.path(&format!("etc/init.d/{svc}"))
    }
}

/// Entry point for the `systemctl` applet.
pub fn systemctl_main(args: Vec<OsString>) -> i32 {
    let mut cfg = SvcConfig::default();
    let mut positional: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                print_systemctl_usage();
                return 0;
            }
            "--version" => {
                println!(
                    "systemctl (RustBox {} container-compat)",
                    env!("CARGO_PKG_VERSION")
                );
                return 0;
            }
            "--root" => {
                let Some(val) = iter.next() else {
                    eprintln!("systemctl: --root requires a directory");
                    return 1;
                };
                cfg.root = PathBuf::from(val);
            }
            opt if opt.starts_with("--root=") => {
                cfg.root = PathBuf::from(&opt["--root=".len()..]);
            }
            "--no-pager" | "--full" | "-l" | "--plain" | "--no-legend" | "-q" | "--quiet"
            | "--now" | "--all" | "-a" => {
                // Common systemctl display/quiet flags accepted gracefully.
            }
            opt if opt.starts_with("--type=") || opt.starts_with("--state=") => {}
            opt if opt.starts_with('-') => {
                // Ignore unrecognized display flags rather than breaking scripts.
            }
            _ => positional.push(s),
        }
    }

    let Some((cmd, rest)) = positional.split_first() else {
        return cmd_system_status(&cfg);
    };

    match cmd.as_str() {
        "status" => {
            if rest.is_empty() {
                cmd_system_status(&cfg)
            } else {
                let mut rc = 0;
                for unit in rest {
                    let code = cmd_unit_status(&cfg, &normalize_unit_name(unit));
                    if code != 0 {
                        rc = code;
                    }
                }
                rc
            }
        }
        "start" => run_for_units(rest, |u| cmd_start(&cfg, u)),
        "stop" => run_for_units(rest, |u| cmd_stop(&cfg, u)),
        "restart" => run_for_units(rest, |u| {
            let _ = cmd_stop(&cfg, u);
            cmd_start(&cfg, u)
        }),
        "reload" => run_for_units(rest, |u| cmd_reload(&cfg, u)),
        "is-active" => {
            let Some(unit) = rest.first() else {
                eprintln!("systemctl: is-active requires a unit name");
                return 1;
            };
            let name = normalize_unit_name(unit);
            if read_live_pid(&cfg, &name).is_some() {
                println!("active");
                0
            } else {
                println!("inactive");
                3
            }
        }
        "is-enabled" => {
            let Some(unit) = rest.first() else {
                eprintln!("systemctl: is-enabled requires a unit name");
                return 1;
            };
            let name = normalize_unit_name(unit);
            if cfg.wants_link(&name).symlink_metadata().is_ok() {
                println!("enabled");
                0
            } else {
                println!("disabled");
                1
            }
        }
        "enable" => run_for_units(rest, |u| cmd_enable(&cfg, u)),
        "disable" => run_for_units(rest, |u| cmd_disable(&cfg, u)),
        "list-units" | "list-unit-files" => cmd_list_units(&cfg),
        "daemon-reload" => 0,
        "reboot" => power::run_power_applet(PowerAction::Reboot, vec![OsString::from("reboot")]),
        "poweroff" => {
            power::run_power_applet(PowerAction::PowerOff, vec![OsString::from("poweroff")])
        }
        "halt" => power::run_power_applet(PowerAction::Halt, vec![OsString::from("halt")]),
        other => {
            eprintln!("systemctl: unsupported operation '{other}'");
            1
        }
    }
}

fn run_for_units<F>(units: &[String], mut f: F) -> i32
where
    F: FnMut(&str) -> i32,
{
    if units.is_empty() {
        eprintln!("systemctl: missing unit name");
        return 1;
    }
    let mut rc = 0;
    for u in units {
        let code = f(&normalize_unit_name(u));
        if code != 0 {
            rc = code;
        }
    }
    rc
}

fn cmd_start(cfg: &SvcConfig, name: &str) -> i32 {
    if let Some(pid) = read_live_pid(cfg, name) {
        println!("{name}.service is already running (pid {pid})");
        return 0;
    }

    if let Some(unit) = load_service_unit(cfg, name)
        && let Some(ref exec_start) = unit.exec_start
    {
        if let Err(err) = fs::create_dir_all(cfg.run_dir()) {
            eprintln!("systemctl: failed to create {}: {err}", cfg.run_dir().display());
            return 1;
        }

        let desc = if unit.description.is_empty() {
            name.to_string()
        } else {
            format!("{name}.service - {}", unit.description)
        };
        append_service_journal(cfg, name, &format!("Starting {desc}..."));

        // Run ExecStartPre commands sequentially.
        for pre in &unit.exec_start_pre {
            let (ignore_err, cmd_str) = strip_exec_prefix(pre);
            if should_skip_missing_ignored(cfg, ignore_err, cmd_str) {
                continue;
            }
            let ok = run_oneshot_command(cfg, cmd_str, &unit, None);
            if !ok && !ignore_err {
                append_service_journal(
                    cfg,
                    name,
                    &format!("Failed to start {desc} (ExecStartPre failed)."),
                );
                eprintln!("systemctl: ExecStartPre failed for {name}.service: {cmd_str}");
                return 1;
            }
        }

        let (_, start_cmd) = strip_exec_prefix(exec_start);
        match spawn_service_process(cfg, name, start_cmd, &unit) {
            Ok(pid) => {
                // For `Type=forking` with `PIDFile=...`, prefer the daemon's own PIDFile if it appears.
                let final_pid = if unit.service_type == "forking"
                    && let Some(ref pf) = unit.pid_file
                {
                    wait_for_pidfile(&cfg.path(pf), Duration::from_secs(3)).unwrap_or(pid)
                } else {
                    pid
                };
                let _ = fs::write(cfg.pid_path(name), format!("{final_pid}\n"));
                append_service_journal(cfg, name, &format!("Started {desc}."));
                return 0;
            }
            Err(err) => {
                append_service_journal(cfg, name, &format!("Failed to start {desc}: {err}."));
                eprintln!("systemctl: failed to start {name}.service: {err}");
                return 1;
            }
        }
    }

    let script = cfg.init_d_script(name);
    if script.is_file() {
        return match Command::new(&script)
            .arg("start")
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .status()
        {
            Ok(s) => s.code().unwrap_or(1),
            Err(err) => {
                eprintln!("systemctl: failed to run '{}': {err}", script.display());
                1
            }
        };
    }

    eprintln!("Failed to start {name}.service: Unit {name}.service not found.");
    5
}

fn cmd_stop(cfg: &SvcConfig, name: &str) -> i32 {
    let unit = load_service_unit(cfg, name);
    let initial_pid = read_live_pid(cfg, name);
    let desc = unit
        .as_ref()
        .filter(|u| !u.description.is_empty())
        .map(|u| format!("{name}.service - {}", u.description))
        .unwrap_or_else(|| format!("{name}.service"));

    if initial_pid.is_some() {
        append_service_journal(cfg, name, &format!("Stopping {desc}..."));
    }

    if let Some(ref unit) = unit
        && let Some(ref exec_stop) = unit.exec_stop
    {
        let (ignore_err, stop_cmd) = strip_exec_prefix(exec_stop);
        // Skip optional/missing helpers like `-/sbin/start-stop-daemon` cleanly so we fall
        // straight through to direct SIGTERM/SIGKILL on the tracked PID without noisy stderr.
        if !should_skip_missing_ignored(cfg, ignore_err, stop_cmd) {
            let _ = run_oneshot_command(cfg, stop_cmd, unit, initial_pid);
        }
    }

    if let Some(pid) = read_live_pid(cfg, name) {
        let pgid_managed = unsafe { libc::getpgid(pid) } == pid;
        signal_service_process(pid, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !is_service_alive(pid, pgid_managed) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if is_service_alive(pid, pgid_managed) {
            signal_service_process(pid, libc::SIGKILL);
        }
        let _ = fs::remove_file(cfg.pid_path(name));
        append_service_journal(cfg, name, &format!("Stopped {desc}."));
        return 0;
    }

    let _ = fs::remove_file(cfg.pid_path(name));
    if initial_pid.is_some() {
        append_service_journal(cfg, name, &format!("Stopped {desc}."));
    }

    // Only fall back to SysV /etc/init.d/<name> when no systemd .service unit exists.
    if unit.is_none() {
        let script = cfg.init_d_script(name);
        if script.is_file() {
            return match Command::new(&script)
                .arg("stop")
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status()
            {
                Ok(s) => s.code().unwrap_or(0),
                Err(_) => 0,
            };
        }
    }

    0
}

fn cmd_reload(cfg: &SvcConfig, name: &str) -> i32 {
    let unit = load_service_unit(cfg, name);
    let live_pid = read_live_pid(cfg, name);

    if let Some(ref unit) = unit
        && let Some(ref exec_reload) = unit.exec_reload
    {
        let (ignore_err, reload_cmd) = strip_exec_prefix(exec_reload);
        if !should_skip_missing_ignored(cfg, ignore_err, reload_cmd) {
            return if run_oneshot_command(cfg, reload_cmd, unit, live_pid) || ignore_err {
                0
            } else {
                1
            };
        }
    }
    if let Some(pid) = live_pid {
        unsafe {
            libc::kill(pid, libc::SIGHUP);
        }
        return 0;
    }
    if unit.is_none() {
        let script = cfg.init_d_script(name);
        if script.is_file() {
            return Command::new(&script)
                .arg("reload")
                .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
                .status()
                .ok()
                .and_then(|s| s.code())
                .unwrap_or(1);
        }
    }
    eprintln!("Failed to reload {name}.service: Unit not active or not found.");
    1
}

fn cmd_enable(cfg: &SvcConfig, name: &str) -> i32 {
    let Some(unit) = load_service_unit(cfg, name) else {
        eprintln!("Failed to enable unit: Unit file {name}.service does not exist.");
        return 1;
    };
    let link = cfg.wants_link(name);
    if let Some(parent) = link.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        eprintln!("systemctl: failed to create '{}': {err}", parent.display());
        return 1;
    }
    if link.symlink_metadata().is_ok() {
        let _ = fs::remove_file(&link);
    }
    let target = unit_symlink_target(cfg, &unit.path);
    match unix_fs::symlink(&target, &link) {
        Ok(()) => {
            println!("Created symlink {} -> {}.", link.display(), target.display());
            0
        }
        Err(err) => {
            eprintln!("systemctl: failed to create symlink: {err}");
            1
        }
    }
}

fn cmd_disable(cfg: &SvcConfig, name: &str) -> i32 {
    let link = cfg.wants_link(name);
    if link.symlink_metadata().is_ok() {
        if let Err(err) = fs::remove_file(&link) {
            eprintln!("systemctl: failed to remove '{}': {err}", link.display());
            return 1;
        }
        println!("Removed {}.", link.display());
    }
    0
}

fn cmd_list_units(cfg: &SvcConfig) -> i32 {
    let units = discover_units(cfg);
    println!(
        "{:<30} {:<8} {:<10} {:<10} DESCRIPTION",
        "UNIT", "LOAD", "ACTIVE", "SUB"
    );
    for (name, desc) in &units {
        let (active, sub) = if read_live_pid(cfg, name).is_some() {
            ("active", "running")
        } else {
            ("inactive", "dead")
        };
        println!(
            "{:<30} {:<8} {:<10} {:<10} {}",
            format!("{name}.service"),
            "loaded",
            active,
            sub,
            desc
        );
    }
    println!("\n{} loaded units listed.", units.len());
    0
}

fn normalize_unit_name(raw: &str) -> String {
    raw.trim()
        .strip_suffix(".service")
        .unwrap_or(raw.trim())
        .to_string()
}

fn print_systemctl_usage() {
    println!(
        "Usage: systemctl [OPTIONS] COMMAND [UNIT...]\n\
         \n\
         Container-friendly systemctl replacement (rustbox-init).\n\
         Runs systemd .service units and /etc/init.d scripts without requiring systemd as PID 1.\n\
         \n\
         Commands:\n\
         \x20 status [UNIT...]        Show system overview or unit status\n\
         \x20 start UNIT...           Start one or more services\n\
         \x20 stop UNIT...            Stop one or more services\n\
         \x20 restart UNIT...         Restart one or more services\n\
         \x20 reload UNIT...          Reload one or more services\n\
         \x20 is-active UNIT          Check if a service is running (exit 0/3)\n\
         \x20 is-enabled UNIT         Check if a service is enabled (exit 0/1)\n\
         \x20 enable|disable UNIT...  Enable or disable unit wants symlinks\n\
         \x20 list-units              List discovered services\n\
         \x20 daemon-reload           No-op compatibility hook\n\
         \x20 reboot|poweroff|halt    Trigger system power transition via rustbox-init"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn systemctl_start_status_stop_lifecycle_in_temp_root() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-svc-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let unit_dir = tmp.join("etc/systemd/system");
        fs::create_dir_all(&unit_dir).unwrap();
        fs::create_dir_all(tmp.join("etc/default")).unwrap();
        fs::write(tmp.join("etc/default/demo"), "DEMO_GREETING=\"hello-env\"\n").unwrap();

        let env_marker = tmp.join("env.out");
        let child_pid_file = tmp.join("child.pid");
        fs::write(
            unit_dir.join("demo.service"),
            format!(
                "[Unit]\nDescription=Demo Sleep Service\n\
                 [Service]\nType=simple\n\
                 EnvironmentFile=/etc/default/demo\n\
                 EnvironmentFile=-/etc/default/optional-missing\n\
                 ExecStart=/bin/sh -c 'echo \"$DEMO_GREETING\" > {env_marker}; /bin/sleep 30 & echo $! > {child_pid}; wait'\n",
                env_marker = env_marker.display(),
                child_pid = child_pid_file.display()
            ),
        )
        .unwrap();

        let root_arg = format!("--root={}", tmp.display());
        let os = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();

        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 3);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "start", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "status", "demo.service"])), 0);

        // Wait briefly for the service shell to write EnvironmentFile value and child sleep PID.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && (!env_marker.exists() || !child_pid_file.exists()) {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            fs::read_to_string(&env_marker).unwrap_or_default().trim(),
            "hello-env"
        );
        let spawned_child_pid: i32 = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(runtime::is_pid_alive(spawned_child_pid));

        // Verify `enable --root=...` writes root-relative target path without host temp prefix.
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "enable", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-enabled", "demo"])), 0);
        let cfg = SvcConfig { root: tmp.clone() };
        let link_target = fs::read_link(cfg.wants_link("demo")).unwrap();
        assert_eq!(link_target, PathBuf::from("/etc/systemd/system/demo.service"));

        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "disable", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "stop", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 3);
        // Verify process-group signaling also terminated the child `sleep 30`.
        assert!(
            !runtime::is_pid_alive(spawned_child_pid),
            "background child process was left orphaned after systemctl stop"
        );
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "status"])), 0);

        // Verify missing `-`-prefixed ExecStop (e.g. `-/sbin/start-stop-daemon`) is skipped cleanly
        // and PIDFile fallback detects externally started processes.
        fs::write(
            unit_dir.join("pidfile-demo.service"),
            "[Unit]\nDescription=PIDFile Demo\n[Service]\nType=forking\nPIDFile=/run/pidfile-demo.pid\nExecStop=-/nonexistent/start-stop-daemon --stop\n",
        )
        .unwrap();
        assert!(should_skip_missing_ignored(
            &cfg,
            true,
            "/nonexistent/start-stop-daemon --stop"
        ));
        assert!(!should_skip_missing_ignored(
            &cfg,
            false,
            "/nonexistent/start-stop-daemon --stop"
        ));

        fs::create_dir_all(tmp.join("run")).unwrap();
        fs::write(tmp.join("run/pidfile-demo.pid"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(read_live_pid(&cfg, "pidfile-demo"), Some(std::process::id() as i32));
        assert_eq!(
            systemctl_main(os(&["systemctl", &root_arg, "is-active", "pidfile-demo"])),
            0
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
