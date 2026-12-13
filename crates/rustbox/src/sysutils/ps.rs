//! Pure-Rust `ps` applet backed by `/proc`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use super::free::parse_meminfo;
use super::su::parse_passwd_line;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PsFormat {
    Compact,
    Full,
    User,
    Custom,
}

#[derive(Debug, Clone)]
struct ProcEntry {
    pid: u32,
    ppid: u32,
    uid: u32,
    user: String,
    state: char,
    vsize_kb: u64,
    rss_kb: u64,
    cpu_secs: u64,
    comm: String,
    cmdline: String,
}

pub fn ps_main(args: Vec<OsString>) -> i32 {
    let mut format = PsFormat::Compact;
    let mut custom_cols: Vec<String> = Vec::new();

    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].to_string_lossy();
        i += 1;
        match a.as_ref() {
            "--help" => {
                println!(
                    "Usage: ps [aux | -ef | -e | -A | -o COLS]\n\
                     Report a snapshot of the current processes (reads /proc)."
                );
                return 0;
            }
            "-o" | "--format" => {
                let Some(val) = args.get(i) else {
                    eprintln!("ps: option '-o' requires an argument");
                    return 1;
                };
                i += 1;
                format = PsFormat::Custom;
                for col in val.to_string_lossy().split([',', ' ']) {
                    if !col.is_empty() {
                        custom_cols.push(col.to_ascii_lowercase());
                    }
                }
            }
            s if s.starts_with("-o") => {
                format = PsFormat::Custom;
                for col in s[2..].split([',', ' ']) {
                    if !col.is_empty() {
                        custom_cols.push(col.to_ascii_lowercase());
                    }
                }
            }
            "aux" | "-aux" | "au" | "ux" | "-u" => format = PsFormat::User,
            "-ef" | "-fe" | "-f" | "-Af" | "-fA" => format = PsFormat::Full,
            "-e" | "-A" | "-a" | "a" | "x" | "ax" | "-ax" | "w" | "ww" | "-w" => {
                if format == PsFormat::Compact {
                    format = PsFormat::Compact;
                }
            }
            other if other.starts_with('-') => {
                if other.contains('f') {
                    format = PsFormat::Full;
                } else if other.contains('u') {
                    format = PsFormat::User;
                }
            }
            _ => {}
        }
    }

    if !Path::new("/proc").is_dir() {
        eprintln!("ps: /proc is not mounted or unsupported on this platform");
        return 1;
    }

    let uid_map = load_uid_names("/etc/passwd");
    let total_mem_kb = fs::read_to_string("/proc/meminfo")
        .ok()
        .map(|s| parse_meminfo(&s).mem_total_kb)
        .unwrap_or(0);
    let clk_tck = proc_clk_tck();

    let mut procs = read_proc_entries(&uid_map, clk_tck);
    procs.sort_by_key(|p| p.pid);

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    match format {
        PsFormat::Compact => {
            let _ = writeln!(out, "{:>5} {:<8} {:<4} {:>8} CMD", "PID", "USER", "STAT", "TIME");
            for p in &procs {
                let _ = writeln!(
                    out,
                    "{:>5} {:<8} {:<4} {:>8} {}",
                    p.pid,
                    truncate_str(&p.user, 8),
                    p.state,
                    format_cpu_time(p.cpu_secs),
                    p.display_cmd()
                );
            }
        }
        PsFormat::Full => {
            let _ = writeln!(
                out,
                "{:<10} {:>6} {:>6} {:<4} {:>8} CMD",
                "UID", "PID", "PPID", "STAT", "TIME"
            );
            for p in &procs {
                let _ = writeln!(
                    out,
                    "{:<10} {:>6} {:>6} {:<4} {:>8} {}",
                    truncate_str(&p.user, 10),
                    p.pid,
                    p.ppid,
                    p.state,
                    format_cpu_time(p.cpu_secs),
                    p.display_cmd()
                );
            }
        }
        PsFormat::User => {
            let _ = writeln!(
                out,
                "{:<10} {:>6} {:>5} {:>8} {:>8} {:<4} {:>8} COMMAND",
                "USER", "PID", "%MEM", "VSZ", "RSS", "STAT", "TIME"
            );
            for p in &procs {
                let mem_pct = if total_mem_kb > 0 {
                    (p.rss_kb as f64 / total_mem_kb as f64) * 100.0
                } else {
                    0.0
                };
                let _ = writeln!(
                    out,
                    "{:<10} {:>6} {:>5.1} {:>8} {:>8} {:<4} {:>8} {}",
                    truncate_str(&p.user, 10),
                    p.pid,
                    mem_pct,
                    p.vsize_kb,
                    p.rss_kb,
                    p.state,
                    format_cpu_time(p.cpu_secs),
                    p.display_cmd()
                );
            }
        }
        PsFormat::Custom => {
            let headers: Vec<&str> = custom_cols
                .iter()
                .map(|c| match c.as_str() {
                    "pid" => "PID",
                    "ppid" => "PPID",
                    "uid" => "UID",
                    "user" => "USER",
                    "stat" | "state" => "STAT",
                    "rss" => "RSS",
                    "vsz" => "VSZ",
                    "time" => "TIME",
                    "comm" => "COMMAND",
                    "args" | "cmd" | "command" => "COMMAND",
                    other => other,
                })
                .collect();
            let _ = writeln!(out, "{}", headers.join(" "));
            for p in &procs {
                let vals: Vec<String> = custom_cols
                    .iter()
                    .map(|c| match c.as_str() {
                        "pid" => p.pid.to_string(),
                        "ppid" => p.ppid.to_string(),
                        "uid" => p.uid.to_string(),
                        "user" => p.user.clone(),
                        "stat" | "state" => p.state.to_string(),
                        "rss" => p.rss_kb.to_string(),
                        "vsz" => p.vsize_kb.to_string(),
                        "time" => format_cpu_time(p.cpu_secs),
                        "comm" => p.comm.clone(),
                        "args" | "cmd" | "command" => p.display_cmd().to_string(),
                        _ => "-".to_string(),
                    })
                    .collect();
                let _ = writeln!(out, "{}", vals.join(" "));
            }
        }
    }

    let _ = out.flush();
    0
}

impl ProcEntry {
    fn display_cmd(&self) -> &str {
        if self.cmdline.is_empty() {
            &self.comm
        } else {
            &self.cmdline
        }
    }
}

fn proc_clk_tck() -> u64 {
    let raw = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if raw > 0 { raw as u64 } else { 100 }
}

fn read_proc_entries(uid_map: &HashMap<u32, String>, clk_tck: u64) -> Vec<ProcEntry> {
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let page_kb = {
        let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if sz > 0 { (sz as u64) / 1024 } else { 4 }
    };
    let mut list = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let pdir = entry.path();
        let Ok(stat_raw) = fs::read_to_string(pdir.join("stat")) else {
            continue;
        };
        let Some(parsed) = parse_proc_stat_line(&stat_raw) else {
            continue;
        };
        let uid = fs::read_to_string(pdir.join("status"))
            .ok()
            .and_then(|s| parse_status_uid(&s))
            .unwrap_or(0);
        let user = uid_map
            .get(&uid)
            .cloned()
            .unwrap_or_else(|| uid.to_string());
        let cmdline = fs::read(pdir.join("cmdline"))
            .ok()
            .map(|b| decode_proc_cmdline(&b))
            .unwrap_or_default();
        let cpu_secs = (parsed.utime_ticks + parsed.stime_ticks) / clk_tck.max(1);
        list.push(ProcEntry {
            pid,
            ppid: parsed.ppid,
            uid,
            user,
            state: parsed.state,
            vsize_kb: parsed.vsize_bytes / 1024,
            rss_kb: parsed.rss_pages.saturating_mul(page_kb),
            cpu_secs,
            comm: format!("[{}]", parsed.comm),
            cmdline,
        });
    }
    list
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedProcStat {
    comm: String,
    state: char,
    ppid: u32,
    utime_ticks: u64,
    stime_ticks: u64,
    vsize_bytes: u64,
    rss_pages: u64,
}

fn parse_proc_stat_line(stat: &str) -> Option<ParsedProcStat> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat[open + 1..close].to_string();
    let after = stat[close + 1..].trim_start();
    let fields: Vec<&str> = after.split_whitespace().collect();
    // fields[0]=state(3), [1]=ppid(4), [11]=utime(14), [12]=stime(15), [20]=vsize(23), [21]=rss(24)
    if fields.len() < 22 {
        return None;
    }
    let state = fields[0].chars().next().unwrap_or('?');
    let ppid = fields[1].parse::<u32>().ok()?;
    let utime_ticks = fields[11].parse::<u64>().unwrap_or(0);
    let stime_ticks = fields[12].parse::<u64>().unwrap_or(0);
    let vsize_bytes = fields[20].parse::<u64>().unwrap_or(0);
    let rss_pages = fields[21].parse::<i64>().unwrap_or(0).max(0) as u64;
    Some(ParsedProcStat {
        comm,
        state,
        ppid,
        utime_ticks,
        stime_ticks,
        vsize_bytes,
        rss_pages,
    })
}

fn parse_status_uid(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse::<u32>().ok();
        }
    }
    None
}

fn decode_proc_cmdline(raw: &[u8]) -> String {
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    // Normalize RustBox's internal brush bundled fast-path (`<exe> --invoke-bundled <applet> [args...]`)
    // so `ps` displays the clean command (`ps aux`, `sleep 30`, etc.).
    if parts.len() >= 3 && parts[1] == "--invoke-bundled" {
        return parts[2..].join(" ");
    }
    parts.join(" ")
}

fn format_cpu_time(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }
}

fn load_uid_names(passwd_path: &str) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(passwd_path) else {
        return map;
    };
    for line in text.lines() {
        if let Some(entry) = parse_passwd_line(line) {
            map.entry(entry.uid).or_insert(entry.name);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat_and_status_uid() {
        let stat =
            "42 (nginx worker) S 1 42 42 0 -1 4194624 10 0 0 0 150 50 0 0 20 0 1 0 100 10485760 512";
        let parsed = parse_proc_stat_line(stat).expect("valid stat");
        assert_eq!(parsed.comm, "nginx worker");
        assert_eq!(parsed.state, 'S');
        assert_eq!(parsed.ppid, 1);
        assert_eq!(parsed.utime_ticks, 150);
        assert_eq!(parsed.stime_ticks, 50);
        assert_eq!(parsed.vsize_bytes, 10_485_760);
        assert_eq!(parsed.rss_pages, 512);

        let status = "Name:\tnginx\nUid:\t33\t33\t33\t33\n";
        assert_eq!(parse_status_uid(status), Some(33));
        assert_eq!(
            decode_proc_cmdline(b"/usr/sbin/nginx\0-g\0daemon off;\0"),
            "/usr/sbin/nginx -g daemon off;"
        );
        assert_eq!(
            decode_proc_cmdline(b"ps\0--invoke-bundled\0ps\0aux\0"),
            "ps aux"
        );
        assert_eq!(
            decode_proc_cmdline(b"/bin/rustbox\0--invoke-bundled\0sleep\x0030\0"),
            "sleep 30"
        );
    }
}
