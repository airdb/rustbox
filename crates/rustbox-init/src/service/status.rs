//! Status rendering, service journal logging, and systemd-style formatting helpers.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::inittab;

use super::SvcConfig;
use super::runtime::{collect_service_runtime, read_live_pid};
use super::unit::{discover_units, load_service_unit};

pub(super) fn cmd_system_status(cfg: &SvcConfig) -> i32 {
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

pub(super) fn cmd_unit_status(cfg: &SvcConfig, name: &str) -> i32 {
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

pub(super) fn append_service_journal(cfg: &SvcConfig, name: &str, message: &str) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_systemd_status_fields() {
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
