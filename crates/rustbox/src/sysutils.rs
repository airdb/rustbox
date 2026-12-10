//! Pure-Rust system utility applets: `ps`, `free`, `which`, `clear`, and PAM-free `su`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

// ============================================================================
// clear
// ============================================================================

pub fn clear_main(args: Vec<OsString>) -> i32 {
    let mut skip_scrollback = false;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].to_string_lossy();
        match a.as_ref() {
            "-x" => skip_scrollback = true,
            "-T" => {
                // Accept `-T TERM` for ncurses `clear` compatibility.
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: clear [-x] [-T TERM]\nClear the terminal screen.");
                return 0;
            }
            _ => {}
        }
        i += 1;
    }

    let seq = if skip_scrollback {
        "\x1b[H\x1b[2J"
    } else {
        "\x1b[H\x1b[2J\x1b[3J"
    };
    let mut stdout = io::stdout().lock();
    if let Err(e) = stdout.write_all(seq.as_bytes()).and_then(|_| stdout.flush()) {
        eprintln!("clear: {e}");
        return 1;
    }
    0
}

// ============================================================================
// which
// ============================================================================

pub fn which_main(args: Vec<OsString>) -> i32 {
    let mut show_all = false;
    let mut silent = false;
    let mut targets: Vec<String> = Vec::new();
    let mut stop_flags = false;

    for raw in args.iter().skip(1) {
        let a = raw.to_string_lossy();
        if !stop_flags && a.starts_with('-') && a != "-" {
            if a == "--" {
                stop_flags = true;
                continue;
            }
            if a == "-h" || a == "--help" {
                println!("Usage: which [-a] [-s] COMMAND...\nLocate a command in PATH.");
                return 0;
            }
            for c in a[1..].chars() {
                match c {
                    'a' => show_all = true,
                    's' => silent = true,
                    other => {
                        eprintln!("which: invalid option '-{other}'");
                        return 2;
                    }
                }
            }
            continue;
        }
        targets.push(a.into_owned());
    }

    if targets.is_empty() {
        return 1;
    }

    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path_env).collect();

    let mut all_found = true;
    for name in &targets {
        let matches = find_in_path(name, &dirs, show_all);
        if matches.is_empty() {
            all_found = false;
        } else if !silent {
            for m in matches {
                println!("{}", m.display());
            }
        }
    }

    if all_found { 0 } else { 1 }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn find_in_path(name: &str, dirs: &[PathBuf], all: bool) -> Vec<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable_file(&p) {
            vec![p]
        } else {
            Vec::new()
        };
    }

    let mut found = Vec::new();
    for dir in dirs {
        let candidate = if dir.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            dir.join(name)
        };
        if is_executable_file(&candidate) {
            found.push(candidate);
            if !all {
                break;
            }
        }
    }
    found
}

// ============================================================================
// free
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FreeUnit {
    Bytes,
    Kibi,
    Mebi,
    Gibi,
    Human,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MemInfo {
    mem_total_kb: u64,
    mem_free_kb: u64,
    mem_available_kb: Option<u64>,
    buffers_kb: u64,
    cached_kb: u64,
    sreclaimable_kb: u64,
    shmem_kb: u64,
    swap_total_kb: u64,
    swap_free_kb: u64,
}

impl MemInfo {
    fn buff_cache_kb(&self) -> u64 {
        self.buffers_kb
            .saturating_add(self.cached_kb)
            .saturating_add(self.sreclaimable_kb)
    }

    fn used_kb(&self) -> u64 {
        self.mem_total_kb
            .saturating_sub(self.mem_free_kb)
            .saturating_sub(self.buff_cache_kb())
    }

    fn available_kb(&self) -> u64 {
        self.mem_available_kb
            .unwrap_or_else(|| self.mem_free_kb.saturating_add(self.buff_cache_kb()))
    }

    fn swap_used_kb(&self) -> u64 {
        self.swap_total_kb.saturating_sub(self.swap_free_kb)
    }
}

pub fn free_main(args: Vec<OsString>) -> i32 {
    let mut unit = FreeUnit::Kibi;
    let mut si = false;

    for raw in args.iter().skip(1) {
        match raw.to_string_lossy().as_ref() {
            "-h" | "--human" => unit = FreeUnit::Human,
            "-b" | "--bytes" => unit = FreeUnit::Bytes,
            "-k" | "--kibi" | "--kilo" => unit = FreeUnit::Kibi,
            "-m" | "--mebi" | "--mega" => unit = FreeUnit::Mebi,
            "-g" | "--gibi" | "--giga" => unit = FreeUnit::Gibi,
            "--si" => si = true,
            "--help" => {
                println!(
                    "Usage: free [-b|-k|-m|-g|-h] [--si]\n\
                     Display amount of free and used memory in the system."
                );
                return 0;
            }
            other => {
                eprintln!("free: unrecognized option '{other}'");
                return 1;
            }
        }
    }

    let text = match fs::read_to_string("/proc/meminfo") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("free: cannot read /proc/meminfo: {e}");
            return 1;
        }
    };

    let info = parse_meminfo(&text);
    print!("{}", format_free_table(&info, unit, si));
    0
}

fn parse_meminfo(text: &str) -> MemInfo {
    let mut info = MemInfo::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key {
            "MemTotal" => info.mem_total_kb = val,
            "MemFree" => info.mem_free_kb = val,
            "MemAvailable" => info.mem_available_kb = Some(val),
            "Buffers" => info.buffers_kb = val,
            "Cached" => info.cached_kb = val,
            "SReclaimable" => info.sreclaimable_kb = val,
            "Shmem" => info.shmem_kb = val,
            "SwapTotal" => info.swap_total_kb = val,
            "SwapFree" => info.swap_free_kb = val,
            _ => {}
        }
    }
    info
}

fn format_mem_value(kb: u64, unit: FreeUnit, si: bool) -> String {
    let bytes = kb.saturating_mul(1024);
    let base: f64 = if si { 1000.0 } else { 1024.0 };
    match unit {
        FreeUnit::Bytes => bytes.to_string(),
        FreeUnit::Kibi => {
            if si {
                (bytes / 1000).to_string()
            } else {
                kb.to_string()
            }
        }
        FreeUnit::Mebi => {
            let div = if si { 1_000_000 } else { 1024 * 1024 };
            (bytes / div).to_string()
        }
        FreeUnit::Gibi => {
            let div = if si { 1_000_000_000 } else { 1024 * 1024 * 1024 };
            (bytes / div).to_string()
        }
        FreeUnit::Human => {
            let units = if si {
                ["B", "K", "M", "G", "T"]
            } else {
                ["B", "Ki", "Mi", "Gi", "Ti"]
            };
            let mut val = bytes as f64;
            let mut idx = 0usize;
            while val >= base && idx + 1 < units.len() {
                val /= base;
                idx += 1;
            }
            if idx == 0 {
                format!("{bytes}B")
            } else if val >= 10.0 {
                format!("{val:.0}{}", units[idx])
            } else {
                format!("{val:.1}{}", units[idx])
            }
        }
    }
}

fn format_free_table(info: &MemInfo, unit: FreeUnit, si: bool) -> String {
    let fmt = |kb| format_mem_value(kb, unit, si);
    let mut out = String::new();
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}{:>11}{:>11}{:>11}\n",
        "", "total", "used", "free", "shared", "buff/cache", "available"
    ));
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}{:>11}{:>11}{:>11}\n",
        "Mem:",
        fmt(info.mem_total_kb),
        fmt(info.used_kb()),
        fmt(info.mem_free_kb),
        fmt(info.shmem_kb),
        fmt(info.buff_cache_kb()),
        fmt(info.available_kb()),
    ));
    out.push_str(&format!(
        "{:<14}{:>11}{:>11}{:>11}\n",
        "Swap:",
        fmt(info.swap_total_kb),
        fmt(info.swap_used_kb()),
        fmt(info.swap_free_kb),
    ));
    out
}

// ============================================================================
// ps
// ============================================================================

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

// ============================================================================
// su (PAM-free BusyBox-compatible user switch)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct PasswdEntry {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
    shell: String,
}

fn parse_passwd_line(line: &str) -> Option<PasswdEntry> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() < 7 {
        return None;
    }
    Some(PasswdEntry {
        name: parts[0].to_string(),
        uid: parts[2].parse::<u32>().ok()?,
        gid: parts[3].parse::<u32>().ok()?,
        home: if parts[5].is_empty() {
            "/".to_string()
        } else {
            parts[5].to_string()
        },
        shell: if parts[6].is_empty() {
            "/bin/sh".to_string()
        } else {
            parts[6].to_string()
        },
    })
}

fn lookup_passwd_user(passwd_text: &str, username: &str) -> Option<PasswdEntry> {
    passwd_text
        .lines()
        .filter_map(parse_passwd_line)
        .find(|e| e.name == username)
}

fn lookup_supplementary_gids(group_text: &str, username: &str, primary_gid: u32) -> Vec<u32> {
    let mut gids = vec![primary_gid];
    for line in group_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() < 4 {
            continue;
        }
        let Ok(gid) = parts[2].parse::<u32>() else {
            continue;
        };
        if parts[3].split(',').any(|m| m.trim() == username) && !gids.contains(&gid) {
            gids.push(gid);
        }
    }
    gids
}

#[derive(Debug, Default)]
struct SuOpts {
    login: bool,
    preserve_env: bool,
    shell_override: Option<String>,
    command: Option<String>,
    target_user: String,
    extra_args: Vec<String>,
}

fn parse_su_args(args: &[String]) -> Result<SuOpts, String> {
    let mut opts = SuOpts {
        target_user: "root".to_string(),
        ..SuOpts::default()
    };
    let mut saw_user = false;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        match a.as_str() {
            "-" | "-l" | "--login" => opts.login = true,
            "-m" | "-p" | "--preserve-environment" => opts.preserve_env = true,
            "-s" | "--shell" => {
                let val = args.get(i).ok_or("option '-s' requires an argument")?;
                i += 1;
                opts.shell_override = Some(val.clone());
            }
            "-c" | "--command" => {
                let val = args.get(i).ok_or("option '-c' requires an argument")?;
                i += 1;
                opts.command = Some(val.clone());
            }
            "--" => {
                opts.extra_args.extend_from_slice(&args[i..]);
                break;
            }
            s if s.starts_with("--shell=") => {
                opts.shell_override = Some(s["--shell=".len()..].to_string());
            }
            s if s.starts_with("--command=") => {
                opts.command = Some(s["--command=".len()..].to_string());
            }
            s if s.starts_with('-') => return Err(format!("unrecognized option '{s}'")),
            user => {
                if !saw_user {
                    opts.target_user = user.to_string();
                    saw_user = true;
                } else {
                    opts.extra_args.push(user.to_string());
                }
            }
        }
    }
    Ok(opts)
}

pub fn su_main(args: Vec<OsString>) -> i32 {
    let str_args: Vec<String> = args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    if str_args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "Usage: su [-l|-] [-m|-p] [-s SHELL] [-c COMMAND] [USER]\n\
             Run a shell or command as another user (PAM-free; requires root to switch UID)."
        );
        return 0;
    }

    let opts = match parse_su_args(&str_args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("su: {e}");
            return 1;
        }
    };

    let passwd_text = match fs::read_to_string("/etc/passwd") {
        Ok(t) => t,
        Err(e) => {
            eprintln!("su: cannot read /etc/passwd: {e}");
            return 1;
        }
    };
    let Some(entry) = lookup_passwd_user(&passwd_text, &opts.target_user) else {
        eprintln!("su: user {} does not exist", opts.target_user);
        return 1;
    };

    let current_euid = unsafe { libc::geteuid() };
    if current_euid != 0 && current_euid != entry.uid {
        eprintln!("su: must be root to switch to user '{}'", entry.name);
        return 1;
    }

    let group_text = fs::read_to_string("/etc/group").unwrap_or_default();
    let supp_gids = lookup_supplementary_gids(&group_text, &entry.name, entry.gid);

    if current_euid == 0 {
        let libc_gids: Vec<libc::gid_t> = supp_gids.iter().map(|&g| g as libc::gid_t).collect();
        // Best-effort setgroups (some restricted user namespaces disallow setgroups).
        unsafe {
            let _ = libc::setgroups(libc_gids.len() as _, libc_gids.as_ptr());
        }
        if unsafe { libc::setgid(entry.gid as libc::gid_t) } != 0 {
            eprintln!("su: cannot set gid {}: {}", entry.gid, io::Error::last_os_error());
            return 1;
        }
        if unsafe { libc::setuid(entry.uid as libc::uid_t) } != 0 {
            eprintln!("su: cannot set uid {}: {}", entry.uid, io::Error::last_os_error());
            return 1;
        }
    }

    let shell = opts
        .shell_override
        .unwrap_or_else(|| entry.shell.clone());

    let mut cmd = Command::new(&shell);
    if opts.login {
        let base = Path::new(&shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sh");
        cmd.arg0(format!("-{base}"));
        if let Err(e) = std::env::set_current_dir(&entry.home) {
            eprintln!("su: warning: cannot change directory to '{}': {e}", entry.home);
        }
    }

    if !opts.preserve_env {
        if opts.login {
            let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".to_string());
            cmd.env_clear();
            cmd.env("TERM", term);
            let default_path = if entry.uid == 0 {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
            } else {
                "/usr/local/bin:/usr/bin:/bin"
            };
            cmd.env("PATH", default_path);
        }
        cmd.env("HOME", &entry.home);
        cmd.env("USER", &entry.name);
        cmd.env("LOGNAME", &entry.name);
        cmd.env("SHELL", &shell);
    }

    if let Some(ref c) = opts.command {
        cmd.arg("-c").arg(c);
    }
    for extra in &opts.extra_args {
        cmd.arg(extra);
    }

    let err = cmd.exec();
    eprintln!("su: failed to execute '{shell}': {err}");
    126
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_meminfo_and_formats_free_table() {
        let sample = "\
MemTotal:       262144 kB
MemFree:         65536 kB
MemAvailable:   196608 kB
Buffers:         16384 kB
Cached:          81920 kB
SwapCached:          0 kB
Shmem:            4096 kB
SReclaimable:    16384 kB
SwapTotal:      131072 kB
SwapFree:       100000 kB
";
        let info = parse_meminfo(sample);
        assert_eq!(info.mem_total_kb, 262_144);
        assert_eq!(info.buff_cache_kb(), 16_384 + 81_920 + 16_384);
        assert_eq!(info.used_kb(), 262_144 - 65_536 - (16_384 + 81_920 + 16_384));
        assert_eq!(info.available_kb(), 196_608);
        assert_eq!(info.swap_used_kb(), 31_072);

        let table = format_free_table(&info, FreeUnit::Human, false);
        assert!(table.contains("Mem:"));
        assert!(table.contains("256Mi"));
        assert!(table.contains("Swap:"));
    }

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

    #[test]
    fn parses_passwd_group_and_su_args() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nshell:*:1000:1000:Terminal:/home/shell:/bin/bash\n";
        let group = "root:x:0:\nsudo:x:27:shell\nusers:x:100:alice,shell\n";
        let entry = lookup_passwd_user(passwd, "shell").expect("find shell");
        assert_eq!(entry.uid, 1000);
        assert_eq!(entry.gid, 1000);
        assert_eq!(entry.home, "/home/shell");
        assert_eq!(entry.shell, "/bin/bash");

        let gids = lookup_supplementary_gids(group, "shell", entry.gid);
        assert_eq!(gids, vec![1000, 27, 100]);

        let opts = parse_su_args(&[
            "-".to_string(),
            "shell".to_string(),
            "-c".to_string(),
            "id".to_string(),
        ])
        .unwrap();
        assert!(opts.login);
        assert_eq!(opts.target_user, "shell");
        assert_eq!(opts.command.as_deref(), Some("id"));
    }

    #[test]
    fn which_finds_executable_in_custom_dir() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-which-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let bin = tmp.join("demo-tool");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        let matches = find_in_path("demo-tool", std::slice::from_ref(&tmp), false);
        assert_eq!(matches, vec![bin]);

        let _ = fs::remove_dir_all(&tmp);
    }
}
