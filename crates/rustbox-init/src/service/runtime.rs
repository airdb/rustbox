//! Process launching, credential resolution (`User=`/`Group=`), process-group signaling,
//! and `/proc` runtime metrics collection for `systemctl`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::SvcConfig;
use super::unit::{ServiceUnit, load_service_unit, load_unit_environment, strip_exec_prefix};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServiceCredentials {
    pub(super) uid: libc::uid_t,
    pub(super) gid: libc::gid_t,
    pub(super) supplementary_gids: Vec<libc::gid_t>,
}

/// Resolve `User=` and `Group=` directives against `<root>/etc/passwd` and `<root>/etc/group`.
pub(super) fn resolve_service_credentials(
    cfg: &SvcConfig,
    unit: &ServiceUnit,
) -> io::Result<Option<ServiceCredentials>> {
    if unit.user.is_none() && unit.group.is_none() {
        return Ok(None);
    }

    let passwd_text = fs::read_to_string(cfg.path("etc/passwd")).unwrap_or_default();
    let group_text = fs::read_to_string(cfg.path("etc/group")).unwrap_or_default();

    let (uid, user_primary_gid, username) = if let Some(ref user_spec) = unit.user {
        if let Ok(num_uid) = user_spec.parse::<u32>() {
            let entry = lookup_passwd_by_uid(&passwd_text, num_uid);
            let default_gid = entry.as_ref().map(|e| e.gid).unwrap_or(num_uid);
            let uname = entry.map(|e| e.name);
            (num_uid, Some(default_gid), uname)
        } else {
            let entry = lookup_passwd_by_name(&passwd_text, user_spec).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unknown User '{user_spec}' in /etc/passwd"),
                )
            })?;
            (entry.uid, Some(entry.gid), Some(entry.name))
        }
    } else {
        (unsafe { libc::geteuid() } as u32, None, None)
    };

    let gid = if let Some(ref group_spec) = unit.group {
        if let Ok(num_gid) = group_spec.parse::<u32>() {
            num_gid
        } else {
            lookup_group_gid(&group_text, group_spec).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("unknown Group '{group_spec}' in /etc/group"),
                )
            })?
        }
    } else {
        user_primary_gid.unwrap_or_else(|| unsafe { libc::getegid() } as u32)
    };

    let mut supp_gids = vec![gid as libc::gid_t];
    if let Some(pgid) = user_primary_gid {
        let pgid_t = pgid as libc::gid_t;
        if !supp_gids.contains(&pgid_t) {
            supp_gids.push(pgid_t);
        }
    }
    if let Some(ref uname) = username {
        for g in lookup_supplementary_gids(&group_text, uname, gid) {
            let g_t = g as libc::gid_t;
            if !supp_gids.contains(&g_t) {
                supp_gids.push(g_t);
            }
        }
    }

    Ok(Some(ServiceCredentials {
        uid: uid as libc::uid_t,
        gid: gid as libc::gid_t,
        supplementary_gids: supp_gids,
    }))
}

struct PasswdRecord {
    name: String,
    uid: u32,
    gid: u32,
}

fn parse_passwd_record(line: &str) -> Option<PasswdRecord> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() < 4 {
        return None;
    }
    Some(PasswdRecord {
        name: parts[0].to_string(),
        uid: parts[2].parse::<u32>().ok()?,
        gid: parts[3].parse::<u32>().ok()?,
    })
}

fn lookup_passwd_by_name(passwd_text: &str, name: &str) -> Option<PasswdRecord> {
    passwd_text
        .lines()
        .filter_map(parse_passwd_record)
        .find(|r| r.name == name)
}

fn lookup_passwd_by_uid(passwd_text: &str, uid: u32) -> Option<PasswdRecord> {
    passwd_text
        .lines()
        .filter_map(parse_passwd_record)
        .find(|r| r.uid == uid)
}

fn lookup_group_gid(group_text: &str, group_name: &str) -> Option<u32> {
    for line in group_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() >= 3 && parts[0] == group_name {
            return parts[2].parse::<u32>().ok();
        }
    }
    None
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

/// Apply pre-resolved credentials inside `pre_exec` using only async-signal-safe syscalls.
unsafe fn apply_credentials_in_child(creds: &ServiceCredentials) -> io::Result<()> {
    // Only drop privileges when running as root (matches non-root test/container ergonomics).
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    // Best-effort setgroups (some restricted user namespaces disallow setgroups).
    unsafe {
        let _ = libc::setgroups(
            creds.supplementary_gids.len() as _,
            creds.supplementary_gids.as_ptr(),
        );
    }
    if unsafe { libc::setgid(creds.gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setuid(creds.uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn spawn_service_process(
    cfg: &SvcConfig,
    name: &str,
    cmd_str: &str,
    unit: &ServiceUnit,
) -> io::Result<i32> {
    let env_vars = load_unit_environment(cfg, unit)?;
    let creds = resolve_service_credentials(cfg, unit)?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(cfg.log_path(name))?;
    let log_err = log_file.try_clone()?;

    let mut cmd = build_shell_command(cmd_str, unit, &env_vars);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    // Detach into its own session (so the service survives shell exit and gets its own PGID)
    // and optionally drop privileges per `User=`/`Group=`.
    // SAFETY: closure invokes only async-signal-safe POSIX functions (`setsid`, `geteuid`,
    // `setgroups`, `setgid`, `setuid`).
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            if let Some(ref c) = creds {
                apply_credentials_in_child(c)?;
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    Ok(child.id() as i32)
}

pub(super) fn should_skip_missing_ignored(cfg: &SvcConfig, ignore_err: bool, cmd_str: &str) -> bool {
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

pub(super) fn run_oneshot_command(
    cfg: &SvcConfig,
    cmd_str: &str,
    unit: &ServiceUnit,
    main_pid: Option<i32>,
) -> bool {
    let env_vars = match load_unit_environment(cfg, unit) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("systemctl: failed to load environment for {}: {err}", unit.name);
            return false;
        }
    };
    let creds = match resolve_service_credentials(cfg, unit) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("systemctl: failed to resolve credentials for {}: {err}", unit.name);
            return false;
        }
    };

    let mut cmd = build_shell_command(cmd_str, unit, &env_vars);
    if let Some(pid) = main_pid {
        cmd.env("MAINPID", pid.to_string());
    }
    if let Some(c) = creds {
        // SAFETY: closure invokes only async-signal-safe credential syscalls.
        unsafe {
            cmd.pre_exec(move || apply_credentials_in_child(&c));
        }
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

fn build_shell_command(
    cmd_str: &str,
    unit: &ServiceUnit,
    env_vars: &[(String, String)],
) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", cmd_str])
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    if let Some(ref wd) = unit.working_dir
        && Path::new(wd).is_dir()
    {
        cmd.current_dir(wd);
    }
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd
}

pub(super) fn wait_for_pidfile(path: &Path, timeout: Duration) -> Option<i32> {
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

pub(super) fn read_live_pid(cfg: &SvcConfig, name: &str) -> Option<i32> {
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

/// Signal a service process — if `pid` is its own process-group leader (as created by
/// `setsid()` in `spawn_service_process`), signal the entire process group `-pid` so child
/// processes spawned by `/bin/sh -c` are cleaned up together without orphans.
pub(super) fn signal_service_process(pid: i32, sig: libc::c_int) {
    if pid <= 0 {
        return;
    }
    let pgid = unsafe { libc::getpgid(pid) };
    if pgid == pid {
        unsafe {
            let _ = libc::kill(-pid, sig);
        }
    } else {
        unsafe {
            let _ = libc::kill(pid, sig);
        }
    }
}

/// Check whether `pid` (or any remaining process in its dedicated process group) is still alive.
pub(super) fn is_service_alive(pid: i32, pgid_managed: bool) -> bool {
    if is_pid_alive(pid) {
        return true;
    }
    if pgid_managed && pid > 0 {
        let rc = unsafe { libc::kill(-pid, 0) };
        if rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
            return true;
        }
    }
    false
}

pub(super) fn is_pid_alive(pid: i32) -> bool {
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

pub(super) struct ServiceRuntimeInfo {
    pub(super) main_pid: i32,
    pub(super) main_comm: String,
    pub(super) started_unix: Option<i64>,
    pub(super) elapsed_secs: Option<u64>,
    pub(super) total_tasks: u64,
    pub(super) tasks_limit: Option<u64>,
    pub(super) total_memory_bytes: u64,
    pub(super) peak_memory_bytes: u64,
    pub(super) total_cpu_secs: Option<f64>,
    pub(super) cgroup: String,
    pub(super) processes: Vec<(i32, String)>,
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

pub(super) fn collect_service_runtime(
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn resolves_user_and_group_credentials_from_root_etc() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-svc-creds-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("etc")).unwrap();
        fs::write(
            tmp.join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\nwww-data:x:33:33:www-data:/var/www:/usr/sbin/nologin\n",
        )
        .unwrap();
        fs::write(
            tmp.join("etc/group"),
            "root:x:0:\nwww-data:x:33:\nlogs:x:44:www-data\n",
        )
        .unwrap();

        let cfg = SvcConfig { root: tmp.clone() };
        let mut unit = ServiceUnit {
            name: "nginx".to_string(),
            path: PathBuf::from("/lib/systemd/system/nginx.service"),
            user: Some("www-data".to_string()),
            group: Some("logs".to_string()),
            ..Default::default()
        };

        let creds = resolve_service_credentials(&cfg, &unit).unwrap().unwrap();
        assert_eq!(creds.uid, 33);
        assert_eq!(creds.gid, 44);
        assert!(creds.supplementary_gids.contains(&44));
        assert!(creds.supplementary_gids.contains(&33));

        unit.user = Some("nonexistent-user".to_string());
        assert!(resolve_service_credentials(&cfg, &unit).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parses_proc_metrics_helpers() {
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
    }
}
