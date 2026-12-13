//! Main BusyBox-compatible PID 1 `init` state machine.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use crate::inittab::{self, Action, DEFAULT_INITTAB_PATH, InittabEntry};
use crate::power::{self, PowerAction};
use crate::process;
use crate::signals::SignalMonitor;
use crate::watchdog::{DEFAULT_WATCHDOG_PATH, DEFAULT_WATCHDOG_TIMEOUT_SECS, Watchdog};

const DEFAULT_PATH: &str = "/sbin:/usr/sbin:/bin:/usr/bin";
const DEFAULT_SHELL: &str = "/bin/sh";
const FAST_EXIT_THRESHOLD: Duration = Duration::from_secs(1);
const BASE_RESPAWN_COOLDOWN: Duration = Duration::from_secs(1);
const MAX_RESPAWN_COOLDOWN: Duration = Duration::from_secs(5);
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Runtime configuration for `rustbox-init`.
#[derive(Debug, Clone)]
pub struct InitConfig {
    pub inittab_path: PathBuf,
    pub check_pid1: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub default_shell: String,
    pub shutdown_grace: Duration,
    pub watchdog_path: Option<PathBuf>,
    pub watchdog_timeout_secs: u32,
}

impl Default for InitConfig {
    fn default() -> Self {
        let no_pid1 = std::env::var("RUSTBOX_INIT_NO_PID1_CHECK")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let default_shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_SHELL.to_string());
        let watchdog_path = match std::env::var("RUSTBOX_WATCHDOG") {
            Ok(v) if v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") => {
                None
            }
            Ok(v) if !v.is_empty() => Some(PathBuf::from(v)),
            _ => Some(PathBuf::from(DEFAULT_WATCHDOG_PATH)),
        };
        let watchdog_timeout_secs = std::env::var("RUSTBOX_WATCHDOG_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_WATCHDOG_TIMEOUT_SECS);

        Self {
            inittab_path: PathBuf::from(DEFAULT_INITTAB_PATH),
            check_pid1: !no_pid1,
            dry_run: false,
            verbose: false,
            default_shell,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            watchdog_path,
            watchdog_timeout_secs,
        }
    }
}

/// Supervised entry state for `respawn` and `askfirst` actions.
#[derive(Debug)]
struct Supervised {
    entry: InittabEntry,
    pid: Option<i32>,
    last_started: Option<Instant>,
    next_allowed_start: Option<Instant>,
    consecutive_fast_exits: u32,
}

impl Supervised {
    fn new(entry: InittabEntry) -> Self {
        Self {
            entry,
            pid: None,
            last_started: None,
            next_allowed_start: None,
            consecutive_fast_exits: 0,
        }
    }

    fn key(&self) -> (&Option<String>, Action, &str) {
        (&self.entry.terminal, self.entry.action, &self.entry.command)
    }
}

/// Parse CLI arguments and run `init` / `linuxrc`.
pub fn init_main(args: Vec<OsString>) -> i32 {
    let mut config = InitConfig::default();
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "-h" | "--help" => {
                print_init_usage();
                return 0;
            }
            "-f" | "--inittab" => {
                let Some(path) = iter.next() else {
                    eprintln!("init: option '{s}' requires a path");
                    return 1;
                };
                config.inittab_path = PathBuf::from(path);
            }
            "--shell" => {
                let Some(sh) = iter.next() else {
                    eprintln!("init: option '--shell' requires a path");
                    return 1;
                };
                config.default_shell = sh.to_string_lossy().into_owned();
            }
            "--no-pid1-check" => {
                config.check_pid1 = false;
            }
            "--dry-run" | "--check" => {
                config.dry_run = true;
                config.check_pid1 = false;
            }
            "-v" | "--verbose" => {
                config.verbose = true;
            }
            "--shutdown-grace-ms" => {
                let Some(ms) = iter.next() else {
                    eprintln!("init: option '--shutdown-grace-ms' requires milliseconds");
                    return 1;
                };
                match ms.to_string_lossy().parse::<u64>() {
                    Ok(v) => config.shutdown_grace = Duration::from_millis(v),
                    Err(_) => {
                        eprintln!("init: invalid milliseconds '{}'", ms.to_string_lossy());
                        return 1;
                    }
                }
            }
            "--watchdog" => {
                let Some(path) = iter.next() else {
                    eprintln!("init: option '--watchdog' requires a device path");
                    return 1;
                };
                config.watchdog_path = Some(PathBuf::from(path));
            }
            "--no-watchdog" => {
                config.watchdog_path = None;
            }
            "--watchdog-timeout" => {
                let Some(secs) = iter.next() else {
                    eprintln!("init: option '--watchdog-timeout' requires seconds");
                    return 1;
                };
                match secs.to_string_lossy().parse::<u32>() {
                    Ok(v) if v > 0 => config.watchdog_timeout_secs = v,
                    _ => {
                        eprintln!("init: invalid watchdog timeout '{}'", secs.to_string_lossy());
                        return 1;
                    }
                }
            }
            other if other.starts_with('-') => {
                eprintln!("init: unrecognized option '{other}'");
                return 1;
            }
            _ => {
                // BusyBox ignores extra kernel boot arguments passed to init (e.g. "single", "3").
            }
        }
    }

    run_init(config)
}

/// Execute the `init` lifecycle according to `config`.
pub fn run_init(config: InitConfig) -> i32 {
    let my_pid = unsafe { libc::getpid() };
    let is_pid1 = my_pid == 1;

    if config.check_pid1 && !is_pid1 {
        eprintln!("init: must be run as PID 1");
        return 1;
    }

    let (mut entries, loaded_from_file) = inittab::load_inittab(&config.inittab_path);

    if config.dry_run {
        print_inittab_plan(&config, &entries, loaded_from_file);
        return 0;
    }

    setup_environment(&config, is_pid1);

    if is_pid1 {
        power::disable_ctrl_alt_del();
    }

    let signals = match SignalMonitor::install() {
        Ok(m) => m,
        Err(err) => {
            eprintln!("init: failed to install signal handlers: {err}");
            return 1;
        }
    };

    log_info(
        &config,
        &format!(
            "starting rustbox-init (pid={my_pid}, inittab={}, entries={})",
            if loaded_from_file {
                config.inittab_path.display().to_string()
            } else {
                "<built-in defaults>".to_string()
            },
            entries.len()
        ),
    );

    // Phase 1: sysinit (sequential, blocking)
    run_blocking_phase(&config, &entries, Action::Sysinit);

    // Arm hardware watchdog after sysinit (once /dev is mounted) when running as PID 1.
    let mut watchdog: Option<Watchdog> = if is_pid1 {
        config.watchdog_path.as_ref().and_then(|path| {
            if !path.exists() {
                return None;
            }
            match Watchdog::open(path, config.watchdog_timeout_secs) {
                Ok(wdt) => {
                    log_info(
                        &config,
                        &format!(
                            "armed hardware watchdog {} (timeout={}s, ping={}s)",
                            path.display(),
                            wdt.timeout_secs(),
                            wdt.ping_interval().as_secs()
                        ),
                    );
                    Some(wdt)
                }
                Err(err) => {
                    log_info(
                        &config,
                        &format!("hardware watchdog {} unavailable: {err}", path.display()),
                    );
                    None
                }
            }
        })
    } else {
        None
    };

    // Phase 2: wait (sequential, blocking)
    run_blocking_phase(&config, &entries, Action::Wait);

    // Phase 3: once (asynchronous, non-blocking)
    let mut once_pids: HashSet<i32> = HashSet::new();
    for entry in entries.iter().filter(|e| e.action == Action::Once) {
        match process::spawn_entry(entry, &config.default_shell) {
            Ok(Some(pid)) => {
                log_info(
                    &config,
                    &format!("started once pid={pid}: {}", entry.command),
                );
                once_pids.insert(pid);
            }
            Ok(None) => {
                log_info(
                    &config,
                    &format!(
                        "skipping once (missing tty {:?}): {}",
                        entry.terminal, entry.command
                    ),
                );
            }
            Err(err) => {
                eprintln!("init: failed to start once '{}': {err}", entry.command);
            }
        }
    }

    // Phase 4: supervised respawn / askfirst entries
    let mut supervised: Vec<Supervised> = entries
        .iter()
        .filter(|e| e.action.is_supervised())
        .cloned()
        .map(Supervised::new)
        .collect();

    let mut paused = false;

    loop {
        let now = Instant::now();

        if !paused {
            for proc in &mut supervised {
                if proc.pid.is_some() {
                    continue;
                }
                if let Some(allowed) = proc.next_allowed_start
                    && now < allowed
                {
                    continue;
                }

                match process::spawn_entry(&proc.entry, &config.default_shell) {
                    Ok(Some(pid)) => {
                        log_info(
                            &config,
                            &format!(
                                "started {} pid={pid}: {}",
                                proc.entry.action, proc.entry.command
                            ),
                        );
                        proc.pid = Some(pid);
                        proc.last_started = Some(Instant::now());
                        proc.next_allowed_start = None;
                    }
                    Ok(None) => {
                        // Missing TTY device: back off so we do not busy-spin.
                        proc.next_allowed_start = Some(Instant::now() + MAX_RESPAWN_COOLDOWN);
                    }
                    Err(err) => {
                        eprintln!(
                            "init: failed to start {} '{}': {err}",
                            proc.entry.action, proc.entry.command
                        );
                        proc.consecutive_fast_exits = proc.consecutive_fast_exits.saturating_add(1);
                        let backoff = compute_backoff(proc.consecutive_fast_exits);
                        proc.next_allowed_start = Some(Instant::now() + backoff);
                    }
                }
            }
        }

        // Compute poll timeout based on earliest pending respawn cooldown and watchdog ping interval.
        let respawn_timeout = if paused {
            None
        } else {
            supervised
                .iter()
                .filter(|p| p.pid.is_none())
                .filter_map(|p| p.next_allowed_start)
                .min()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        };
        let wdt_timeout = watchdog.as_ref().map(Watchdog::time_until_next_ping);
        let timeout = match (respawn_timeout, wdt_timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        signals.wait_timeout(timeout);

        if let Some(ref mut wdt) = watchdog {
            let _ = wdt.maybe_ping(false);
        }

        // Reap all exited/orphaned children.
        for (pid, status) in process::reap_all_children() {
            once_pids.remove(&pid);
            if let Some(proc) = supervised.iter_mut().find(|p| p.pid == Some(pid)) {
                proc.pid = None;
                let runtime = proc
                    .last_started
                    .map(|t| t.elapsed())
                    .unwrap_or(Duration::ZERO);
                if runtime < FAST_EXIT_THRESHOLD {
                    proc.consecutive_fast_exits = proc.consecutive_fast_exits.saturating_add(1);
                    let backoff = compute_backoff(proc.consecutive_fast_exits);
                    proc.next_allowed_start = Some(Instant::now() + backoff);
                } else {
                    proc.consecutive_fast_exits = 0;
                    proc.next_allowed_start = None;
                }
                log_info(
                    &config,
                    &format!(
                        "process exited pid={pid} status={status} ({})",
                        proc.entry.command
                    ),
                );
            }
        }

        let events = signals.take_events();

        if events.pause {
            log_info(&config, "SIGTSTP received: pausing respawning");
            paused = true;
        }
        if events.resume {
            log_info(&config, "SIGCONT received: resuming respawning");
            paused = false;
        }

        if events.reload {
            log_info(&config, "SIGHUP received: reloading inittab");
            let (new_entries, _) = inittab::load_inittab(&config.inittab_path);
            reload_supervised(&config, &mut supervised, &new_entries);
            entries = new_entries;
        }

        if events.ctrlaltdel {
            log_info(&config, "SIGINT received: running ctrlaltdel actions");
            run_blocking_phase(&config, &entries, Action::CtrlAltDel);
        }

        if events.restart {
            log_info(&config, "SIGQUIT received: restarting init");
            terminate_children(&config, &supervised, &once_pids, is_pid1);
            if let Some(restart_entry) = entries.iter().find(|e| e.action == Action::Restart) {
                let err = process::exec_restart(restart_entry, &config.default_shell);
                eprintln!(
                    "init: failed to exec restart command '{}': {err}",
                    restart_entry.command
                );
            } else {
                eprintln!("init: no 'restart' action configured in inittab");
            }
        }

        let power_action = if events.poweroff {
            Some(PowerAction::PowerOff)
        } else if events.halt {
            Some(PowerAction::Halt)
        } else if events.reboot {
            Some(PowerAction::Reboot)
        } else {
            None
        };

        if let Some(action) = power_action {
            log_info(
                &config,
                &format!("initiating graceful {}", action.name()),
            );
            run_blocking_phase(&config, &entries, Action::Shutdown);
            terminate_children(&config, &supervised, &once_pids, is_pid1);
            power::sync_filesystems();
            if let Some(wdt) = watchdog.take() {
                wdt.disarm_and_close();
            }

            if is_pid1 {
                if let Err(err) = power::perform_kernel_reboot(action) {
                    eprintln!("init: kernel {} failed: {err}", action.name());
                }
                // On Linux PID 1, reboot(2) does not return on success. If running inside
                // a container where CAP_SYS_BOOT is absent, exit cleanly instead of panicking.
                return 0;
            }
            return 0;
        }
    }
}

fn setup_environment(config: &InitConfig, is_pid1: bool) {
    // SAFETY: `init` is strictly single-threaded, so mutating env vars here is race-free.
    unsafe {
        if is_pid1 || std::env::var_os("HOME").is_none() {
            let home = if std::path::Path::new("/root").is_dir() {
                "/root"
            } else {
                "/"
            };
            std::env::set_var("HOME", home);
        }
        if is_pid1 || std::env::var_os("PATH").is_none() {
            std::env::set_var("PATH", DEFAULT_PATH);
        }
        if is_pid1 || std::env::var_os("SHELL").is_none() {
            std::env::set_var("SHELL", &config.default_shell);
        }
        if is_pid1 || std::env::var_os("USER").is_none() {
            std::env::set_var("USER", "root");
        }
        if std::env::var_os("TERM").is_none() {
            std::env::set_var("TERM", "linux");
        }
    }
    if is_pid1 {
        unsafe {
            libc::umask(0o022);
        }
    }
}

fn run_blocking_phase(config: &InitConfig, entries: &[InittabEntry], action: Action) {
    for entry in entries.iter().filter(|e| e.action == action) {
        log_info(config, &format!("running {action}: {}", entry.command));
        match process::spawn_entry(entry, &config.default_shell) {
            Ok(Some(pid)) => {
                let _ = process::wait_for_pid(pid);
            }
            Ok(None) => {
                log_info(
                    config,
                    &format!("skipping {action} (missing tty {:?})", entry.terminal),
                );
            }
            Err(err) => {
                eprintln!("init: failed to run {action} '{}': {err}", entry.command);
            }
        }
    }
}

fn reload_supervised(
    config: &InitConfig,
    supervised: &mut Vec<Supervised>,
    new_entries: &[InittabEntry],
) {
    let desired: Vec<InittabEntry> = new_entries
        .iter()
        .filter(|e| e.action.is_supervised())
        .cloned()
        .collect();

    // Stop supervised entries that were removed from inittab.
    let mut kept = Vec::new();
    for proc in supervised.drain(..) {
        let still_present = desired
            .iter()
            .any(|d| (&d.terminal, d.action, d.command.as_str()) == proc.key());
        if still_present {
            kept.push(proc);
        } else if let Some(pid) = proc.pid {
            log_info(
                config,
                &format!("stopping removed entry pid={pid}: {}", proc.entry.command),
            );
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    // Add newly introduced entries.
    for entry in desired {
        let exists = kept
            .iter()
            .any(|k| k.key() == (&entry.terminal, entry.action, entry.command.as_str()));
        if !exists {
            kept.push(Supervised::new(entry));
        }
    }

    *supervised = kept;
}

fn terminate_children(
    config: &InitConfig,
    supervised: &[Supervised],
    once_pids: &HashSet<i32>,
    is_pid1: bool,
) {
    let child_pids: Vec<i32> = supervised
        .iter()
        .filter_map(|p| p.pid)
        .chain(once_pids.iter().copied())
        .collect();

    if is_pid1 {
        log_info(config, "sending SIGTERM to all processes");
        unsafe {
            libc::kill(-1, libc::SIGTERM);
        }
    } else if !child_pids.is_empty() {
        log_info(config, "sending SIGTERM to managed children");
        for &pid in &child_pids {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    } else {
        return;
    }

    // Poll/reap during grace window until all children exit or grace period expires.
    let deadline = Instant::now() + config.shutdown_grace;
    let mut remaining: HashSet<i32> = child_pids.into_iter().collect();
    while Instant::now() < deadline {
        for (pid, _) in process::reap_all_children() {
            remaining.remove(&pid);
        }
        if !is_pid1 && remaining.is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }

    if is_pid1 {
        log_info(config, "sending SIGKILL to all processes");
        unsafe {
            libc::kill(-1, libc::SIGKILL);
        }
    } else if !remaining.is_empty() {
        log_info(config, "sending SIGKILL to remaining children");
        for &pid in &remaining {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }

    thread::sleep(Duration::from_millis(100));
    let _ = process::reap_all_children();
}

fn compute_backoff(consecutive_fast_exits: u32) -> Duration {
    let secs = BASE_RESPAWN_COOLDOWN
        .as_secs()
        .saturating_mul(u64::from(consecutive_fast_exits.max(1)))
        .min(MAX_RESPAWN_COOLDOWN.as_secs());
    Duration::from_secs(secs)
}

fn log_info(config: &InitConfig, msg: &str) {
    if config.verbose {
        eprintln!("init: {msg}");
    }
}

fn print_inittab_plan(config: &InitConfig, entries: &[InittabEntry], loaded_from_file: bool) {
    println!(
        "RustBox init dry-run (source: {})",
        if loaded_from_file {
            config.inittab_path.display().to_string()
        } else {
            format!(
                "<built-in defaults; '{}' not found>",
                config.inittab_path.display()
            )
        }
    );
    println!("Default shell: {}", config.default_shell);
    println!("Entries ({}):", entries.len());
    for (idx, e) in entries.iter().enumerate() {
        let tty = e.terminal.as_deref().unwrap_or("<console>");
        println!("  {:>2}. [{:<10}] tty={:<12} cmd={}", idx + 1, e.action, tty, e.command);
    }
}

fn print_init_usage() {
    println!(
        "Usage: init [OPTIONS]\n\
         \n\
         BusyBox-compatible PID 1 init daemon (rustbox-init).\n\
         \n\
         Options:\n\
         \x20 -f, --inittab PATH       Use custom inittab file (default: /etc/inittab)\n\
         \x20 --shell PATH             Fallback shell for complex commands (default: /bin/sh)\n\
         \x20 --no-pid1-check          Allow running as non-PID 1 (safe dev/test mode)\n\
         \x20 --dry-run, --check       Parse and print inittab execution plan, then exit\n\
         \x20 --shutdown-grace-ms MS   Grace period between SIGTERM and SIGKILL (default: 2000)\n\
         \x20 --watchdog PATH          Hardware watchdog device (default: /dev/watchdog, PID 1)\n\
         \x20 --no-watchdog            Disable hardware watchdog keepalive\n\
         \x20 --watchdog-timeout SECS  Watchdog hardware timeout in seconds (default: 30)\n\
         \x20 -v, --verbose            Log lifecycle events to stderr\n\
         \x20 -h, --help               Show this help message\n\
         \n\
         Signals:\n\
         \x20 SIGINT   Execute ctrlaltdel actions\n\
         \x20 SIGUSR1  Halt system\n\
         \x20 SIGUSR2  Power off system\n\
         \x20 SIGTERM  Reboot system\n\
         \x20 SIGHUP   Reload inittab\n\
         \x20 SIGQUIT  Execute restart action\n\
         \x20 SIGTSTP  Pause respawning (SIGCONT resumes)"
    );
}
