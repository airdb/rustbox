//! Container-friendly pure-Rust `systemctl` applet for RustBox.
//!
//! Works without `systemd` as PID 1 (ideal for `FROM scratch` Docker containers
//! and `rustbox-init` systems):
//! - Parses systemd `.service` unit files (`/etc/systemd/system`, `/lib/systemd/system`,
//!   `/usr/lib/systemd/system`) and executes `ExecStart`/`ExecStop`/`ExecReload` directly.
//! - Falls back to SysV `/etc/init.d/<name>` scripts only when no `.service` unit file exists.
//! - Tracks managed service PIDs & logs in `/run/rustbox-svc/` (and respects unit `PIDFile=`).
//! - Delegates `systemctl reboot|poweroff|halt` directly to `rustbox-init::power`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs as unix_fs;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::inittab;
use crate::power::{self, PowerAction};

const UNIT_SEARCH_DIRS: &[&str] = &[
    "etc/systemd/system",
    "lib/systemd/system",
    "usr/lib/systemd/system",
];

/// Parsed subset of a systemd `[Unit]` + `[Service]` file.
#[derive(Debug, Clone, Default)]
pub struct ServiceUnit {
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub documentation: Vec<String>,
    pub service_type: String,
    pub exec_start_pre: Vec<String>,
    pub exec_start: Option<String>,
    pub exec_stop: Option<String>,
    pub exec_reload: Option<String>,
    pub pid_file: Option<String>,
    pub working_dir: Option<String>,
    pub environment: Vec<(String, String)>,
    pub wanted_by: Vec<String>,
}

struct SvcConfig {
    root: PathBuf,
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
    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel.trim_start_matches('/'))
    }

    fn run_dir(&self) -> PathBuf {
        self.path("run/rustbox-svc")
    }

    fn pid_path(&self, svc: &str) -> PathBuf {
        self.run_dir().join(format!("{svc}.pid"))
    }

    fn log_path(&self, svc: &str) -> PathBuf {
        self.run_dir().join(format!("{svc}.log"))
    }

    fn wants_link(&self, svc: &str) -> PathBuf {
        self.path(&format!(
            "etc/systemd/system/multi-user.target.wants/{svc}.service"
        ))
    }

    fn init_d_script(&self, svc: &str) -> PathBuf {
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
                println!("systemctl (RustBox {} container-compat)", env!("CARGO_PKG_VERSION"));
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

fn cmd_system_status(cfg: &SvcConfig) -> i32 {
    let host = read_hostname();
    let pid1_comm = fs::read_to_string("/proc/1/comm")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let units = discover_units(cfg);
    let running: Vec<(String, i32)> = units
        .keys()
        .filter_map(|name| read_live_pid(cfg, name).map(|pid| (name.clone(), pid)))
        .collect();

    println!("● {host}");
    println!("    State: running (RustBox container-compat; PID 1: {pid1_comm})");
    println!(
        "    Units: {} discovered, {} active",
        units.len(),
        running.len()
    );

    if !running.is_empty() {
        println!("   Active:");
        for (name, pid) in &running {
            println!("           ├─ {name}.service (pid {pid})");
        }
    }

    let inittab_path = cfg.path("etc/inittab");
    if inittab_path.is_file() {
        let (entries, _) = inittab::load_inittab(&inittab_path);
        let supervised: Vec<_> = entries.iter().filter(|e| e.action.is_supervised()).collect();
        if !supervised.is_empty() {
            println!("  Inittab: {} supervised entries (/etc/inittab)", supervised.len());
            for e in supervised {
                println!("           ├─ [{}] {}", e.action, e.command);
            }
        }
    }

    0
}

fn cmd_unit_status(cfg: &SvcConfig, name: &str) -> i32 {
    let unit = load_service_unit(cfg, name);
    let init_script = cfg.init_d_script(name);
    let live_pid = read_live_pid(cfg, name);

    if unit.is_none() && !init_script.is_file() && live_pid.is_none() {
        eprintln!("Unit {name}.service could not be found.");
        return 4;
    }

    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 };
    let (green, reset) = if is_tty {
        ("\x1b[1;32m", "\x1b[0m")
    } else {
        ("", "")
    };

    let desc = unit
        .as_ref()
        .map(|u| u.description.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or(name);
    let loaded_src = unit
        .as_ref()
        .map(|u| u.path.display().to_string())
        .unwrap_or_else(|| init_script.display().to_string());
    let enabled_str = if cfg.wants_link(name).symlink_metadata().is_ok() {
        "enabled"
    } else {
        "disabled"
    };
    let preset_str = if unit
        .as_ref()
        .is_some_and(|u| !u.wanted_by.is_empty())
    {
        "enabled"
    } else {
        "disabled"
    };

    let runtime = live_pid.map(|pid| collect_service_runtime(cfg, name, unit.as_ref(), pid));

    let (dot, active_line, exit_code) = match runtime.as_ref() {
        Some(rt) => {
            let since = match (rt.started_unix, rt.elapsed_secs) {
                (Some(ts), Some(el)) => {
                    format!(
                        " since {}; {}",
                        format_utc_timestamp(ts),
                        format_relative_ago(el)
                    )
                }
                _ => String::new(),
            };
            (
                format!("{green}●{reset}"),
                format!("{green}active (running){reset}{since}"),
                0,
            )
        }
        None => ("○".to_string(), "inactive (dead)".to_string(), 3),
    };

    println!("{dot} {name}.service - {desc}");
    println!("     Loaded: loaded ({loaded_src}; {enabled_str}; preset: {preset_str})");
    println!("     Active: {active_line}");

    if let Some(ref u) = unit {
        for (idx, doc) in u.documentation.iter().enumerate() {
            if idx == 0 {
                println!("       Docs: {doc}");
            } else {
                println!("             {doc}");
            }
        }
    }

    if let Some(rt) = runtime {
        println!("   Main PID: {} ({})", rt.main_pid, rt.main_comm);
        if rt.total_tasks > 0 {
            if let Some(limit) = rt.tasks_limit {
                println!("      Tasks: {} (limit: {limit})", rt.total_tasks);
            } else {
                println!("      Tasks: {}", rt.total_tasks);
            }
        }
        if rt.total_memory_bytes > 0 {
            if rt.peak_memory_bytes > 0 {
                println!(
                    "     Memory: {} (peak: {})",
                    format_bytes_systemd(rt.total_memory_bytes),
                    format_bytes_systemd(rt.peak_memory_bytes.max(rt.total_memory_bytes))
                );
            } else {
                println!("     Memory: {}", format_bytes_systemd(rt.total_memory_bytes));
            }
        }
        if let Some(cpu_secs) = rt.total_cpu_secs {
            println!("        CPU: {}", format_cpu_time(cpu_secs));
        }
        println!("     CGroup: {}", rt.cgroup);
        let max_pid_width = rt
            .processes
            .iter()
            .map(|(p, _)| p.to_string().len())
            .max()
            .unwrap_or(1);
        let last_idx = rt.processes.len().saturating_sub(1);
        for (idx, (pid, cmdline)) in rt.processes.iter().enumerate() {
            let branch = if idx == last_idx { "└─" } else { "├─" };
            println!("             {branch}{pid:>max_pid_width$} {cmdline}");
        }
    }

    let log_lines = collect_recent_service_logs(cfg, name, 10);
    if !log_lines.is_empty() {
        println!();
        for line in log_lines {
            println!("{line}");
        }
    }

    exit_code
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
            let ok = run_oneshot_command(cmd_str, &unit, None);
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
            let _ = run_oneshot_command(stop_cmd, unit, initial_pid);
        }
    }

    if let Some(pid) = read_live_pid(cfg, name) {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !is_pid_alive(pid) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if is_pid_alive(pid) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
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
            return if run_oneshot_command(reload_cmd, unit, live_pid) || ignore_err {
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
    match unix_fs::symlink(&unit.path, &link) {
        Ok(()) => {
            println!("Created symlink {} -> {}.", link.display(), unit.path.display());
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
        "{:<30} {:<8} {:<10} {:<10} {}",
        "UNIT", "LOAD", "ACTIVE", "SUB", "DESCRIPTION"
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

/// Discover all `.service` units and `/etc/init.d/*` scripts under `cfg.root`.
fn discover_units(cfg: &SvcConfig) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();

    for dir_rel in UNIT_SEARCH_DIRS {
        let dir = cfg.path(dir_rel);
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if let Some(stem) = s.strip_suffix(".service")
                && !stem.ends_with('@')
                && !map.contains_key(stem)
            {
                let desc = fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|t| parse_service_unit(stem, entry.path(), &t))
                    .map(|u| u.description)
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| stem.to_string());
                map.insert(stem.to_string(), desc);
            }
        }
    }

    let init_dir = cfg.path("etc/init.d");
    if let Ok(rd) = fs::read_dir(&init_dir) {
        for entry in rd.flatten() {
            if !entry.path().is_file() {
                continue;
            }
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if !s.starts_with('.') && s != "README" && s != "rcS" && !map.contains_key(s.as_ref()) {
                map.insert(s.to_string(), format!("SysV init script ({s})"));
            }
        }
    }

    map
}

fn load_service_unit(cfg: &SvcConfig, name: &str) -> Option<ServiceUnit> {
    let file_name = format!("{name}.service");
    for dir_rel in UNIT_SEARCH_DIRS {
        let p = cfg.path(dir_rel).join(&file_name);
        if p.is_file()
            && let Ok(text) = fs::read_to_string(&p)
        {
            return parse_service_unit(name, p, &text);
        }
    }
    None
}

/// Parse a systemd `.service` INI file into a [`ServiceUnit`].
pub fn parse_service_unit(name: &str, path: PathBuf, content: &str) -> Option<ServiceUnit> {
    let mut unit = ServiceUnit {
        name: name.to_string(),
        path,
        service_type: "simple".to_string(),
        ..Default::default()
    };

    let mut section = String::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        match (section.as_str(), key) {
            ("Unit", "Description") => unit.description = val.to_string(),
            ("Unit", "Documentation") => {
                for doc in val.split_whitespace() {
                    if !doc.is_empty() {
                        unit.documentation.push(doc.to_string());
                    }
                }
            }
            ("Service", "Type") => unit.service_type = val.to_string(),
            ("Service", "ExecStartPre") => {
                if !val.is_empty() {
                    unit.exec_start_pre.push(val.to_string());
                }
            }
            ("Service", "ExecStart") => {
                if !val.is_empty() {
                    unit.exec_start = Some(val.to_string());
                }
            }
            ("Service", "ExecStop") => {
                if !val.is_empty() {
                    unit.exec_stop = Some(val.to_string());
                }
            }
            ("Service", "ExecReload") => {
                if !val.is_empty() {
                    unit.exec_reload = Some(val.to_string());
                }
            }
            ("Service", "PIDFile") => unit.pid_file = Some(val.to_string()),
            ("Service", "WorkingDirectory") => unit.working_dir = Some(val.to_string()),
            ("Service", "Environment") => {
                for pair in parse_env_assignments(val) {
                    unit.environment.push(pair);
                }
            }
            ("Install", "WantedBy") => {
                for target in val.split_whitespace() {
                    if !target.is_empty() {
                        unit.wanted_by.push(target.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    Some(unit)
}

fn parse_env_assignments(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let trimmed = raw.trim().trim_matches('"');
    for token in trimmed.split_whitespace() {
        let clean = token.trim_matches('"');
        if let Some((k, v)) = clean.split_once('=') {
            out.push((k.to_string(), v.trim_matches('"').to_string()));
        }
    }
    out
}

/// Strip systemd `ExecStart=` prefix modifiers (`-`, `@`, `+`, `!`, `:`).
fn strip_exec_prefix(raw: &str) -> (bool, &str) {
    let mut s = raw.trim();
    let mut ignore_err = false;
    loop {
        if let Some(rest) = s.strip_prefix('-') {
            ignore_err = true;
            s = rest;
        } else if let Some(rest) = s
            .strip_prefix('@')
            .or_else(|| s.strip_prefix('+'))
            .or_else(|| s.strip_prefix('!'))
            .or_else(|| s.strip_prefix(':'))
        {
            s = rest;
        } else {
            break;
        }
    }
    (ignore_err, s.trim())
}

fn spawn_service_process(
    cfg: &SvcConfig,
    name: &str,
    cmd_str: &str,
    unit: &ServiceUnit,
) -> io::Result<i32> {
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cfg.log_path(name))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = build_shell_command(cmd_str, unit);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    // Detach into its own session so the service survives shell exit.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    Ok(child.id() as i32)
}

fn should_skip_missing_ignored(cfg: &SvcConfig, ignore_err: bool, cmd_str: &str) -> bool {
    if !ignore_err {
        return false;
    }
    let Some(first) = cmd_str.split_whitespace().next() else {
        return true;
    };
    if first.starts_with('/') {
        let host_exists = Path::new(first).exists();
        let rooted_exists = cfg.path(first).exists();
        return !host_exists && !rooted_exists;
    }
    false
}

fn run_oneshot_command(cmd_str: &str, unit: &ServiceUnit, main_pid: Option<i32>) -> bool {
    let mut cmd = build_shell_command(cmd_str, unit);
    if let Some(pid) = main_pid {
        cmd.env("MAINPID", pid.to_string());
    }
    match cmd.status() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            if s.signal() == Some(9) || s.code() == Some(137) {
                eprintln!(
                    "systemctl: command killed by SIGKILL (likely Out of Memory / OOM): {cmd_str}"
                );
            }
            false
        }
        Err(_) => false,
    }
}

fn build_shell_command(cmd_str: &str, unit: &ServiceUnit) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", cmd_str])
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    if let Some(ref wd) = unit.working_dir
        && Path::new(wd).is_dir()
    {
        cmd.current_dir(wd);
    }
    for (k, v) in &unit.environment {
        cmd.env(k, v);
    }
    cmd
}

fn wait_for_pidfile(path: &Path, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<i32>()
            && pid > 0
        {
            return Some(pid);
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

fn read_live_pid(cfg: &SvcConfig, name: &str) -> Option<i32> {
    let pid_path = cfg.pid_path(name);
    if let Ok(text) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = text.trim().parse::<i32>()
            && pid > 0
            && is_pid_alive(pid)
        {
            return Some(pid);
        }
        let _ = fs::remove_file(&pid_path);
    }

    // Fallback to the unit's own `PIDFile=` (e.g. `/run/nginx.pid`) so `systemctl status`
    // detects daemons even if they were started outside `systemctl`.
    if let Some(unit) = load_service_unit(cfg, name)
        && let Some(ref pf) = unit.pid_file
        && let Ok(text) = fs::read_to_string(cfg.path(pf))
        && let Ok(pid) = text.trim().parse::<i32>()
        && pid > 0
        && is_pid_alive(pid)
    {
        return Some(pid);
    }

    None
}

fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // Check zombie state on Linux `/proc/<pid>/stat` so reaped/zombie daemons count as dead.
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
        && let Some((_, after)) = stat.rsplit_once(')')
        && after.split_whitespace().next() == Some("Z")
    {
        return false;
    }

    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

struct ServiceRuntimeInfo {
    main_pid: i32,
    main_comm: String,
    started_unix: Option<i64>,
    elapsed_secs: Option<u64>,
    total_tasks: u64,
    tasks_limit: Option<u64>,
    total_memory_bytes: u64,
    peak_memory_bytes: u64,
    total_cpu_secs: Option<f64>,
    cgroup: String,
    processes: Vec<(i32, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcStatFields {
    pid: i32,
    comm: String,
    ppid: i32,
    utime: u64,
    stime: u64,
    num_threads: u64,
    start_ticks: u64,
}

fn collect_service_runtime(
    cfg: &SvcConfig,
    name: &str,
    unit: Option<&ServiceUnit>,
    main_pid: i32,
) -> ServiceRuntimeInfo {
    #[cfg(target_os = "linux")]
    if let Some(info) = collect_linux_proc_runtime(name, main_pid) {
        return info;
    }

    // Fallback (non-Linux or when /proc is unavailable): derive start time from PID file mtime.
    let (started_unix, elapsed_secs) = pidfile_mtime(cfg, name, unit);
    let fallback_cmd = unit
        .and_then(|u| u.exec_start.as_deref())
        .map(|s| strip_exec_prefix(s).1.to_string())
        .unwrap_or_else(|| name.to_string());

    ServiceRuntimeInfo {
        main_pid,
        main_comm: name.to_string(),
        started_unix,
        elapsed_secs,
        total_tasks: 1,
        tasks_limit: None,
        total_memory_bytes: 0,
        peak_memory_bytes: 0,
        total_cpu_secs: None,
        cgroup: format!("/rustbox.slice/{name}.service"),
        processes: vec![(main_pid, fallback_cmd)],
    }
}

fn pidfile_mtime(
    cfg: &SvcConfig,
    name: &str,
    unit: Option<&ServiceUnit>,
) -> (Option<i64>, Option<u64>) {
    let mut candidates = vec![cfg.pid_path(name)];
    if let Some(pf) = unit.and_then(|u| u.pid_file.as_deref()) {
        candidates.push(cfg.path(pf));
    }
    for path in candidates {
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(modified) = meta.modified()
            && let Ok(since_epoch) = modified.duration_since(UNIX_EPOCH)
        {
            let started = since_epoch.as_secs() as i64;
            let elapsed = SystemTime::now()
                .duration_since(modified)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            return (Some(started), Some(elapsed));
        }
    }
    (None, None)
}

#[cfg(target_os = "linux")]
fn collect_linux_proc_runtime(name: &str, main_pid: i32) -> Option<ServiceRuntimeInfo> {
    let mut stats_by_pid: BTreeMap<i32, ProcStatFields> = BTreeMap::new();
    let rd = fs::read_dir("/proc").ok()?;
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(parsed) = parse_proc_stat_line(&raw)
        {
            stats_by_pid.insert(pid, parsed);
        }
    }

    let main_stat = stats_by_pid.get(&main_pid)?.clone();
    let pids = collect_descendant_pids(main_pid, &stats_by_pid);

    let mut total_tasks = 0u64;
    let mut total_memory_bytes = 0u64;
    let mut peak_memory_bytes = 0u64;
    let mut total_cpu_ticks = 0u64;
    let mut processes = Vec::with_capacity(pids.len());

    for pid in pids {
        if let Some(st) = stats_by_pid.get(&pid) {
            total_tasks = total_tasks.saturating_add(st.num_threads.max(1));
            total_cpu_ticks = total_cpu_ticks
                .saturating_add(st.utime)
                .saturating_add(st.stime);

            if let Ok(status_txt) = fs::read_to_string(format!("/proc/{pid}/status")) {
                if let Some(rss_kb) = parse_status_kb_field(&status_txt, "VmRSS:") {
                    total_memory_bytes = total_memory_bytes.saturating_add(rss_kb * 1024);
                }
                if let Some(hwm_kb) = parse_status_kb_field(&status_txt, "VmHWM:") {
                    peak_memory_bytes = peak_memory_bytes.saturating_add(hwm_kb * 1024);
                }
            }

            let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
                .ok()
                .map(|raw| format_proc_cmdline(&raw))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("[{}]", st.comm));
            processes.push((pid, cmdline));
        }
    }

    let tasks_limit = fs::read_to_string("/sys/fs/cgroup/pids.max")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| {
            fs::read_to_string(format!("/proc/{main_pid}/limits"))
                .ok()
                .and_then(|raw| parse_max_processes_limit(&raw))
        });

    let clk_tck_raw = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let clk_tck = if clk_tck_raw > 0 {
        clk_tck_raw as f64
    } else {
        100.0
    };
    let total_cpu_secs = Some(total_cpu_ticks as f64 / clk_tck);

    let (started_unix, elapsed_secs) = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|uptime_secs| {
            let start_since_boot = main_stat.start_ticks as f64 / clk_tck;
            let elapsed = (uptime_secs - start_since_boot).max(0.0);
            let now_unix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            (Some(now_unix - elapsed as i64), Some(elapsed as u64))
        })
        .unwrap_or((None, None));

    let cgroup = fs::read_to_string(format!("/proc/{main_pid}/cgroup"))
        .ok()
        .and_then(|raw| parse_cgroup_path(&raw))
        .filter(|p| !p.is_empty() && p != "/")
        .unwrap_or_else(|| format!("/rustbox.slice/{name}.service"));

    Some(ServiceRuntimeInfo {
        main_pid,
        main_comm: main_stat.comm,
        started_unix,
        elapsed_secs,
        total_tasks,
        tasks_limit,
        total_memory_bytes,
        peak_memory_bytes,
        total_cpu_secs,
        cgroup,
        processes,
    })
}

#[allow(dead_code)]
fn parse_proc_stat_line(raw: &str) -> Option<ProcStatFields> {
    let l = raw.find('(')?;
    let r = raw.rfind(')')?;
    if r <= l {
        return None;
    }
    let pid = raw[..l].trim().parse::<i32>().ok()?;
    let comm = raw[l + 1..r].to_string();
    let fields: Vec<&str> = raw[r + 1..].split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    Some(ProcStatFields {
        pid,
        comm,
        ppid: fields[1].parse::<i32>().ok()?,
        utime: fields[11].parse::<u64>().ok()?,
        stime: fields[12].parse::<u64>().ok()?,
        num_threads: fields[17].parse::<u64>().ok()?,
        start_ticks: fields[19].parse::<u64>().ok()?,
    })
}

#[allow(dead_code)]
fn collect_descendant_pids(
    root_pid: i32,
    stats_by_pid: &BTreeMap<i32, ProcStatFields>,
) -> Vec<i32> {
    let mut children: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for st in stats_by_pid.values() {
        children.entry(st.ppid).or_default().push(st.pid);
    }
    for kids in children.values_mut() {
        kids.sort_unstable();
    }

    let mut ordered = Vec::new();
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);
    while let Some(pid) = queue.pop_front() {
        if !visited.insert(pid) {
            continue;
        }
        ordered.push(pid);
        if let Some(kids) = children.get(&pid) {
            for &child in kids {
                queue.push_back(child);
            }
        }
    }
    ordered
}

#[allow(dead_code)]
fn parse_status_kb_field(status_text: &str, key: &str) -> Option<u64> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

#[allow(dead_code)]
fn parse_max_processes_limit(limits_text: &str) -> Option<u64> {
    for line in limits_text.lines() {
        if let Some(rest) = line.strip_prefix("Max processes") {
            let soft = rest.split_whitespace().next()?;
            if let Ok(val) = soft.parse::<u64>() {
                return Some(val);
            }
        }
    }
    None
}

#[allow(dead_code)]
fn format_proc_cmdline(raw: &[u8]) -> String {
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() == 1 && parts[0].contains(' ') {
        return format!("\"{}\"", parts[0]);
    }
    parts.join(" ")
}

fn append_service_journal(cfg: &SvcConfig, name: &str, message: &str) {
    let _ = fs::create_dir_all(cfg.run_dir());
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cfg.log_path(name))
    else {
        return;
    };
    let ts = format_syslog_timestamp();
    let host = read_hostname();
    let _ = writeln!(f, "{ts} {host} systemd[1]: {message}");
}

fn collect_recent_service_logs(cfg: &SvcConfig, name: &str, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let candidates = [
        cfg.log_path(name),
        cfg.path(&format!("var/log/{name}/error.log")),
        cfg.path(&format!("var/log/{name}.log")),
    ];
    for path in candidates {
        if let Ok(content) = fs::read_to_string(&path) {
            for line in content.lines() {
                if !line.trim().is_empty() {
                    lines.push(line.to_string());
                }
            }
        }
    }
    if lines.len() > max_lines {
        lines.split_off(lines.len() - max_lines)
    } else {
        lines
    }
}

fn format_syslog_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    #[allow(deprecated)]
    let t = now as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&t, &mut tm) }.is_null() {
        return "Jan 01 00:00:00".to_string();
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mon = MONTHS.get(tm.tm_mon as usize).copied().unwrap_or("Jan");
    format!(
        "{mon} {:02} {:02}:{:02}:{:02}",
        tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec
    )
}

#[allow(dead_code)]
fn parse_cgroup_path(raw: &str) -> Option<String> {
    for line in raw.lines() {
        if let Some((_, path)) = line.rsplit_once(':') {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn format_utc_timestamp(unix_secs: i64) -> String {
    #[allow(deprecated)]
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::gmtime_r(&t, &mut tm) };
    if res.is_null() {
        return unix_secs.to_string();
    }
    const WDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let wday = WDAYS.get(tm.tm_wday as usize).copied().unwrap_or("Thu");
    format!(
        "{wday} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn format_relative_ago(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s ago");
    }
    if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        return if s == 0 {
            format!("{m}min ago")
        } else {
            format!("{m}min {s}s ago")
        };
    }
    if secs < 86_400 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        return if m == 0 {
            format!("{h}h ago")
        } else {
            format!("{h}h {m}min ago")
        };
    }
    let total_days = secs / 86_400;
    if total_days < 7 {
        let h = (secs % 86_400) / 3600;
        let d_label = if total_days == 1 { "day" } else { "days" };
        return if h == 0 {
            format!("{total_days} {d_label} ago")
        } else {
            format!("{total_days} {d_label} {h}h ago")
        };
    }
    let weeks = total_days / 7;
    let rem_days = total_days % 7;
    let w_label = if weeks == 1 { "week" } else { "weeks" };
    let d_label = if rem_days == 1 { "day" } else { "days" };
    if rem_days == 0 {
        format!("{weeks} {w_label} ago")
    } else {
        format!("{weeks} {w_label} {rem_days} {d_label} ago")
    }
}

fn format_bytes_systemd(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1}G", b / GIB)
    } else if b >= MIB {
        format!("{:.1}M", b / MIB)
    } else if b >= KIB {
        format!("{:.1}K", b / KIB)
    } else {
        format!("{bytes}B")
    }
}

fn format_cpu_time(secs: f64) -> String {
    if secs < 1.0 {
        return format!("{}ms", (secs * 1000.0).round() as u64);
    }
    if secs < 60.0 {
        return format!("{secs:.3}s");
    }
    if secs < 3600.0 {
        let mins = (secs / 60.0).floor() as u64;
        let rem = secs - (mins as f64 * 60.0);
        return format!("{mins}min {rem:.3}s");
    }
    let hours = (secs / 3600.0).floor() as u64;
    let after_h = secs - (hours as f64 * 3600.0);
    let mins = (after_h / 60.0).floor() as u64;
    let rem = after_h - (mins as f64 * 60.0);
    format!("{hours}h {mins}min {rem:.3}s")
}

fn normalize_unit_name(raw: &str) -> String {
    raw.trim()
        .strip_suffix(".service")
        .unwrap_or(raw.trim())
        .to_string()
}

fn read_hostname() -> String {
    if let Ok(h) = fs::read_to_string("/etc/hostname")
        && !h.trim().is_empty()
    {
        return h.trim().to_string();
    }
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        return String::from_utf8_lossy(&buf[..end]).into_owned();
    }
    "rustbox".to_string()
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

    #[test]
    fn parses_systemd_service_unit() {
        let sample = r#"
[Unit]
Description=A high performance web server
Documentation=man:nginx(8) https://nginx.org/en/docs/

[Service]
Type=forking
PIDFile=/run/nginx.pid
ExecStartPre=-/usr/sbin/nginx -t
ExecStart=/usr/sbin/nginx -g 'daemon on;'
ExecReload=/usr/sbin/nginx -s reload
ExecStop=/usr/sbin/nginx -s quit
Environment="FOO=bar"
"#;
        let unit = parse_service_unit("nginx", PathBuf::from("/lib/systemd/system/nginx.service"), sample)
            .unwrap();
        assert_eq!(unit.description, "A high performance web server");
        assert_eq!(
            unit.documentation,
            vec!["man:nginx(8)", "https://nginx.org/en/docs/"]
        );
        assert_eq!(unit.service_type, "forking");
        assert_eq!(unit.pid_file.as_deref(), Some("/run/nginx.pid"));
        assert_eq!(unit.exec_start_pre, vec!["-/usr/sbin/nginx -t"]);
        assert_eq!(
            unit.exec_start.as_deref(),
            Some("/usr/sbin/nginx -g 'daemon on;'")
        );
        assert_eq!(
            unit.environment,
            vec![("FOO".to_string(), "bar".to_string())]
        );

        let (ignore, cmd) = strip_exec_prefix("-/usr/sbin/nginx -t");
        assert!(ignore);
        assert_eq!(cmd, "/usr/sbin/nginx -t");
    }

    #[test]
    fn systemctl_start_status_stop_lifecycle_in_temp_root() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-svc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let unit_dir = tmp.join("etc/systemd/system");
        fs::create_dir_all(&unit_dir).unwrap();
        fs::write(
            unit_dir.join("demo.service"),
            "[Unit]\nDescription=Demo Sleep Service\n[Service]\nType=simple\nExecStart=/bin/sleep 30\n",
        )
        .unwrap();

        let root_arg = format!("--root={}", tmp.display());
        let os = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();

        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 3);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "start", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "status", "demo.service"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "enable", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-enabled", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "disable", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "stop", "demo"])), 0);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "demo"])), 3);
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "status"])), 0);

        // Verify missing `-`-prefixed ExecStop (e.g. `-/sbin/start-stop-daemon`) is skipped cleanly
        // and PIDFile fallback detects externally started processes.
        fs::write(
            unit_dir.join("pidfile-demo.service"),
            "[Unit]\nDescription=PIDFile Demo\n[Service]\nType=forking\nPIDFile=/run/pidfile-demo.pid\nExecStop=-/nonexistent/start-stop-daemon --stop\n",
        )
        .unwrap();
        let cfg = SvcConfig { root: tmp.clone() };
        assert!(should_skip_missing_ignored(&cfg, true, "/nonexistent/start-stop-daemon --stop"));
        assert!(!should_skip_missing_ignored(&cfg, false, "/nonexistent/start-stop-daemon --stop"));

        fs::create_dir_all(tmp.join("run")).unwrap();
        fs::write(tmp.join("run/pidfile-demo.pid"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(read_live_pid(&cfg, "pidfile-demo"), Some(std::process::id() as i32));
        assert_eq!(systemctl_main(os(&["systemctl", &root_arg, "is-active", "pidfile-demo"])), 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_proc_metrics_and_formats_systemd_status_fields() {
        let master_stat =
            "197 (nginx) S 1 197 197 0 -1 4194624 100 0 0 0 12 8 0 0 20 0 1 0 5000 123456 200";
        let worker_stat =
            "198 (nginx worker) S 197 197 197 0 -1 4194624 100 0 0 0 30 15 0 0 20 0 2 0 5010 123456 200";
        let unrelated_stat =
            "999 (other) S 1 999 999 0 -1 4194624 100 0 0 0 1 1 0 0 20 0 1 0 100 123456 200";

        let m = parse_proc_stat_line(master_stat).unwrap();
        let w = parse_proc_stat_line(worker_stat).unwrap();
        let u = parse_proc_stat_line(unrelated_stat).unwrap();
        assert_eq!(m.pid, 197);
        assert_eq!(m.comm, "nginx");
        assert_eq!(m.utime, 12);
        assert_eq!(m.stime, 8);
        assert_eq!(m.num_threads, 1);
        assert_eq!(m.start_ticks, 5000);
        assert_eq!(w.ppid, 197);
        assert_eq!(w.num_threads, 2);

        let mut map = BTreeMap::new();
        map.insert(m.pid, m);
        map.insert(w.pid, w);
        map.insert(u.pid, u);
        assert_eq!(collect_descendant_pids(197, &map), vec![197, 198]);

        let status_sample = "Name:\tnginx\nVmHWM:\t 12000 kB\nVmRSS:\t  8192 kB\n";
        assert_eq!(parse_status_kb_field(status_sample, "VmRSS:"), Some(8192));
        assert_eq!(parse_status_kb_field(status_sample, "VmHWM:"), Some(12000));
        assert_eq!(
            parse_max_processes_limit("Limit                     Soft Limit           Hard Limit           Units\nMax processes             26371                26371                processes\n"),
            Some(26371)
        );
        assert_eq!(
            format_proc_cmdline(b"/usr/bin/dockerd\0-H\0fd://\0"),
            "/usr/bin/dockerd -H fd://"
        );
        assert_eq!(
            format_proc_cmdline(b"sshd: [accepted]\0\0"),
            "\"sshd: [accepted]\""
        );
        assert_eq!(
            parse_cgroup_path("0::/system.slice/docker.service\n").as_deref(),
            Some("/system.slice/docker.service")
        );

        assert_eq!(format_bytes_systemd(512), "512B");
        assert_eq!(format_bytes_systemd(8 * 1024 * 1024), "8.0M");
        assert_eq!(format_bytes_systemd(332_503_450), "317.1M");

        assert_eq!(format_cpu_time(0.140), "140ms");
        assert_eq!(format_cpu_time(12.345), "12.345s");
        assert_eq!(format_cpu_time(6534.033), "1h 48min 54.033s");

        assert_eq!(format_relative_ago(42), "42s ago");
        assert_eq!(format_relative_ago(192), "3min 12s ago");
        assert_eq!(format_relative_ago(11 * 86_400 + 3600), "1 week 4 days ago");
        assert_eq!(format_utc_timestamp(0), "Thu 1970-01-01 00:00:00 UTC");
    }
}
