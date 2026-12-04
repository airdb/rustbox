//! Container-aware `uptime` wrapper around `uu_uptime`.
//!
//! Preserves upstream `uutils/coreutils` `uptime` output (host/kernel uptime, users, load average),
//! and when running inside a Linux container (Docker/Podman/Kubernetes/PID namespace), appends a
//! second line reporting the container's own uptime and start timestamp computed from `/proc/1/stat`
//! and `/proc/uptime`.

use std::ffi::OsString;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::coreutils::{finalize_uutil, prepare_uutil};

/// Container uptime summary derived from PID 1 start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerUptime {
    pub uptime_secs: u64,
    pub started_at_unix: i64,
}

/// Entry point for the `uptime` applet.
pub fn uptime_main(args: Vec<OsString>) -> i32 {
    let mut show_help_or_version = false;
    let mut pretty = false;
    let mut since = false;

    for arg in args.iter().skip(1) {
        match arg.to_string_lossy().as_ref() {
            "-h" | "--help" | "-V" | "--version" => show_help_or_version = true,
            "-p" | "--pretty" => pretty = true,
            "-s" | "--since" => since = true,
            _ => {}
        }
    }

    prepare_uutil("uu_uptime");
    let code = uu_uptime::uumain(args.into_iter());
    finalize_uutil();

    if code == 0 && !show_help_or_version {
        if let Some(info) = detect_container_uptime() {
            print_container_uptime(info, pretty, since);
            let _ = std::io::stdout().flush();
        }
    }

    code
}

fn print_container_uptime(info: ContainerUptime, pretty: bool, since: bool) {
    let started = format_local_timestamp(info.started_at_unix);
    if since {
        println!("{started} (container)");
    } else if pretty {
        println!("up {} (container)", format_uptime_pretty(info.uptime_secs));
    } else {
        println!(
            "started {}, container up {}",
            started,
            format_uptime_short(info.uptime_secs)
        );
    }
}

/// Parse kernel uptime seconds from `/proc/uptime` (first whitespace-separated float).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_uptime(content: &str) -> Option<f64> {
    content.split_whitespace().next()?.parse::<f64>().ok()
}

/// Parse PID 1 `starttime` (field 22, in clock ticks since kernel boot) from `/proc/1/stat`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_stat_starttime(content: &str) -> Option<u64> {
    // Field 2 is `(comm)`, which may contain spaces or parentheses; locate the final `)`.
    let after_comm = content.rsplit_once(')')?.1;
    // Field 3 (`state`) is index 0 -> field 22 (`starttime`) is index 19.
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Compute [`ContainerUptime`] from raw kernel uptime, PID 1 start ticks, clock ticks/sec, and now.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn compute_container_uptime(
    kernel_uptime_secs: f64,
    pid1_start_ticks: u64,
    clk_tck: u64,
    now_unix: i64,
    in_container_env: bool,
) -> Option<ContainerUptime> {
    if clk_tck == 0 {
        return None;
    }
    let pid1_start_secs = pid1_start_ticks as f64 / clk_tck as f64;
    // On a bare-metal host/VM, PID 1 starts within ~1-2s of kernel boot.
    // Inside a container (new PID namespace), either container markers exist or PID 1 started well after boot.
    if !in_container_env && pid1_start_secs < 5.0 {
        return None;
    }

    let container_secs = (kernel_uptime_secs - pid1_start_secs).max(0.0).floor() as u64;
    let started_at_unix = now_unix.saturating_sub(container_secs as i64);
    Some(ContainerUptime {
        uptime_secs: container_secs,
        started_at_unix,
    })
}

#[cfg(target_os = "linux")]
fn detect_container_uptime() -> Option<ContainerUptime> {
    use std::fs;
    use std::path::Path;

    let uptime_txt = fs::read_to_string("/proc/uptime").ok()?;
    let stat_txt = fs::read_to_string("/proc/1/stat").ok()?;
    let kernel_uptime = parse_proc_uptime(&uptime_txt)?;
    let pid1_ticks = parse_proc_stat_starttime(&stat_txt)?;

    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let clk_tck = if clk_tck > 0 { clk_tck as u64 } else { 100 };

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;

    let in_container_env = Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var_os("container").is_some()
        || fs::read_to_string("/proc/1/cgroup")
            .map(|c| {
                c.contains("docker")
                    || c.contains("containerd")
                    || c.contains("kubepods")
                    || c.contains("podman")
                    || c.contains("lxc")
            })
            .unwrap_or(false);

    compute_container_uptime(kernel_uptime, pid1_ticks, clk_tck, now_unix, in_container_env)
}

#[cfg(not(target_os = "linux"))]
fn detect_container_uptime() -> Option<ContainerUptime> {
    // Non-Linux hosts (e.g. macOS): no Linux container PID 1 namespace.
    let _ = (SystemTime::now(), Duration::ZERO, UNIX_EPOCH);
    None
}

/// Format duration with day/hour/min/sec precision
/// (e.g. `6 sec`, `1 min 20 sec`, `1 day 6 min 20 sec`, `11 days 2 hours 6 min 20 sec`).
pub fn format_uptime_short(total_secs: u64) -> String {
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{} {}", days, if days == 1 { "day" } else { "days" }));
    }
    if hours > 0 {
        parts.push(format!(
            "{} {}",
            hours,
            if hours == 1 { "hour" } else { "hours" }
        ));
    }
    if mins > 0 {
        parts.push(format!("{mins} min"));
    }
    if secs > 0 || parts.is_empty() {
        parts.push(format!("{secs} sec"));
    }
    parts.join(" ")
}

/// Format duration in `uptime -p` style (e.g. `42 seconds`, `2 hours, 15 minutes`).
pub fn format_uptime_pretty(total_secs: u64) -> String {
    if total_secs < 60 {
        let unit = if total_secs == 1 { "second" } else { "seconds" };
        return format!("{total_secs} {unit}");
    }
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{} {}", days, if days == 1 { "day" } else { "days" }));
    }
    if hours > 0 {
        parts.push(format!(
            "{} {}",
            hours,
            if hours == 1 { "hour" } else { "hours" }
        ));
    }
    if mins > 0 || parts.is_empty() {
        parts.push(format!(
            "{} {}",
            mins,
            if mins == 1 { "minute" } else { "minutes" }
        ));
    }
    parts.join(", ")
}

/// Format Unix timestamp as local `YYYY-MM-DD HH:MM:SS` via POSIX `localtime_r`.
fn format_local_timestamp(unix_secs: i64) -> String {
    #[allow(deprecated)]
    let t = unix_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: valid pointers to stack `time_t` and `tm`.
    let res = unsafe { libc::localtime_r(&raw const t, &raw mut tm) };
    if res.is_null() {
        return format!("{unix_secs}");
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_uptime_and_stat_with_spaces_in_comm() {
        assert_eq!(parse_proc_uptime("1847490.42 7123456.10\n"), Some(1847490.42));

        // Synthetic /proc/1/stat where comm contains spaces and a `)`.
        let stat = "1 (my (init) proc) S 0 1 1 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 184725000 1024000 50";
        assert_eq!(parse_proc_stat_starttime(stat), Some(184725000));

        // Container started 240 seconds ago (1847490 - 1847250 = 240s).
        let info = compute_container_uptime(1847490.42, 184725000, 100, 1_700_000_240, true)
            .expect("container uptime");
        assert_eq!(info.uptime_secs, 240);
        assert_eq!(info.started_at_unix, 1_700_000_000);

        // Bare-metal host where PID 1 started at tick 12 (0.12s) and no container marker exists.
        assert_eq!(
            compute_container_uptime(1847490.42, 12, 100, 1_700_000_240, false),
            None
        );
    }

    #[test]
    fn formats_short_and_pretty_durations() {
        assert_eq!(format_uptime_short(0), "0 sec");
        assert_eq!(format_uptime_short(6), "6 sec");
        assert_eq!(format_uptime_short(80), "1 min 20 sec");
        assert_eq!(format_uptime_short(380), "6 min 20 sec");
        assert_eq!(format_uptime_short(86_400 + 380), "1 day 6 min 20 sec");
        assert_eq!(format_uptime_short(11 * 86_400 + 380), "11 days 6 min 20 sec");
        assert_eq!(
            format_uptime_short(86_400 + 3_600 + 60 + 5),
            "1 day 1 hour 1 min 5 sec"
        );
        assert_eq!(format_uptime_pretty(90_060), "1 day, 1 hour, 1 minute");
    }
}
