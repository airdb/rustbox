//! BusyBox-compatible `mount` and `umount` applets implemented purely on top of
//! Linux `mount(2)` / `umount2(2)` syscalls (with zero external crate dependencies).

use std::ffi::OsString;
use std::fs;
use std::io;

// Standard Linux `<linux/mount.h>` flag bitmasks, defined platform-independently
// so option parsing is unit-testable on macOS as well as Linux.
const MS_RDONLY: u64 = 1;
const MS_NOSUID: u64 = 2;
const MS_NODEV: u64 = 4;
const MS_NOEXEC: u64 = 8;
const MS_SYNCHRONOUS: u64 = 16;
const MS_REMOUNT: u64 = 32;
const MS_MANDLOCK: u64 = 64;
const MS_DIRSYNC: u64 = 128;
const MS_NOATIME: u64 = 1024;
const MS_NODIRATIME: u64 = 2048;
const MS_BIND: u64 = 4096;
const MS_MOVE: u64 = 8192;
const MS_REC: u64 = 16384;
const MS_SILENT: u64 = 32768;
const MS_RELATIME: u64 = 1 << 21;
const MS_STRICTATIME: u64 = 1 << 24;
const MS_LAZYTIME: u64 = 1 << 25;

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast)]
const _: () = {
    assert!(MS_RDONLY == libc::MS_RDONLY as u64);
    assert!(MS_NOSUID == libc::MS_NOSUID as u64);
    assert!(MS_NODEV == libc::MS_NODEV as u64);
    assert!(MS_NOEXEC == libc::MS_NOEXEC as u64);
    assert!(MS_SYNCHRONOUS == libc::MS_SYNCHRONOUS as u64);
    assert!(MS_REMOUNT == libc::MS_REMOUNT as u64);
    assert!(MS_DIRSYNC == libc::MS_DIRSYNC as u64);
    assert!(MS_NOATIME == libc::MS_NOATIME as u64);
    assert!(MS_NODIRATIME == libc::MS_NODIRATIME as u64);
    assert!(MS_BIND == libc::MS_BIND as u64);
    assert!(MS_MOVE == libc::MS_MOVE as u64);
    assert!(MS_REC == libc::MS_REC as u64);
    assert!(MS_SILENT == libc::MS_SILENT as u64);
    assert!(MS_RELATIME == libc::MS_RELATIME as u64);
    assert!(MS_STRICTATIME == libc::MS_STRICTATIME as u64);
};

/// Parsed representation of `-o` mount options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMountOpts {
    pub flags: u64,
    pub data: String,
    pub noauto: bool,
    pub nofail: bool,
}

/// Parse comma-separated mount options (e.g. `rw,nosuid,nodev,mode=0755`) into
/// Linux `MS_*` bitflags and filesystem-specific data string.
pub fn parse_mount_options(opts: &str) -> ParsedMountOpts {
    let mut flags: u64 = 0;
    let mut data_parts: Vec<&str> = Vec::new();
    let mut noauto = false;
    let mut nofail = false;

    for raw in opts.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        match token {
            "defaults" | "auto" | "user" | "nouser" | "users" | "owner" | "group" | "_netdev"
            | "x-systemd.automount" => {}
            "noauto" => noauto = true,
            "nofail" => nofail = true,
            "ro" => flags |= MS_RDONLY,
            "rw" => flags &= !MS_RDONLY,
            "nosuid" => flags |= MS_NOSUID,
            "suid" => flags &= !MS_NOSUID,
            "nodev" => flags |= MS_NODEV,
            "dev" => flags &= !MS_NODEV,
            "noexec" => flags |= MS_NOEXEC,
            "exec" => flags &= !MS_NOEXEC,
            "sync" => flags |= MS_SYNCHRONOUS,
            "async" => flags &= !MS_SYNCHRONOUS,
            "remount" => flags |= MS_REMOUNT,
            "mand" => flags |= MS_MANDLOCK,
            "nomand" => flags &= !MS_MANDLOCK,
            "dirsync" => flags |= MS_DIRSYNC,
            "noatime" => flags |= MS_NOATIME,
            "atime" => flags &= !MS_NOATIME,
            "nodiratime" => flags |= MS_NODIRATIME,
            "diratime" => flags &= !MS_NODIRATIME,
            "bind" => flags |= MS_BIND,
            "rbind" => flags |= MS_BIND | MS_REC,
            "move" => flags |= MS_MOVE,
            "silent" => flags |= MS_SILENT,
            "loud" => flags &= !MS_SILENT,
            "relatime" => flags |= MS_RELATIME,
            "norelatime" => flags &= !MS_RELATIME,
            "strictatime" => flags |= MS_STRICTATIME,
            "nostrictatime" => flags &= !MS_STRICTATIME,
            "lazytime" => flags |= MS_LAZYTIME,
            "nolazytime" => flags &= !MS_LAZYTIME,
            other => data_parts.push(other),
        }
    }

    ParsedMountOpts {
        flags,
        data: data_parts.join(","),
        noauto,
        nofail,
    }
}

/// A parsed line from `/etc/fstab` or `/proc/mounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountTableEntry {
    pub source: String,
    pub target: String,
    pub fstype: String,
    pub options: String,
}

/// Unescape octal sequences (`\040`, `\011`, `\012`, `\134`) used in `/proc/mounts` and `/etc/fstab`.
fn unescape_mount_field(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `/etc/fstab` or `/proc/mounts` content into structured entries.
pub fn parse_mount_table(content: &str) -> Vec<MountTableEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split_whitespace();
        let (Some(src), Some(tgt), Some(fstype)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let options = fields.next().unwrap_or("defaults");
        entries.push(MountTableEntry {
            source: unescape_mount_field(src),
            target: unescape_mount_field(tgt),
            fstype: unescape_mount_field(fstype),
            options: unescape_mount_field(options),
        });
    }
    entries
}

/// Entry point for the `mount` applet.
pub fn mount_main(args: Vec<OsString>) -> i32 {
    let mut mount_all = false;
    let mut fstype: Option<String> = None;
    let mut raw_opts: Vec<String> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut fake = false;

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                print_mount_usage();
                return 0;
            }
            "-a" | "--all" => mount_all = true,
            "-r" | "--read-only" => raw_opts.push("ro".to_string()),
            "-w" | "--read-write" => raw_opts.push("rw".to_string()),
            "-f" | "--fake" => fake = true,
            "-n" | "--no-mtab" | "-v" | "--verbose" => {}
            "-B" | "--bind" => raw_opts.push("bind".to_string()),
            "-R" | "--rbind" => raw_opts.push("rbind".to_string()),
            "-M" | "--move" => raw_opts.push("move".to_string()),
            "-t" | "--types" => {
                let Some(val) = iter.next() else {
                    eprintln!("mount: option '{s}' requires an argument");
                    return 1;
                };
                fstype = Some(val.to_string_lossy().into_owned());
            }
            "-o" | "--options" => {
                let Some(val) = iter.next() else {
                    eprintln!("mount: option '{s}' requires an argument");
                    return 1;
                };
                raw_opts.push(val.to_string_lossy().into_owned());
            }
            "--" => {
                for rest in iter {
                    positional.push(rest.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with("-t") && opt.len() > 2 => {
                fstype = Some(opt[2..].to_string());
            }
            opt if opt.starts_with("-o") && opt.len() > 2 => {
                raw_opts.push(opt[2..].to_string());
            }
            opt if opt.starts_with('-') && opt.len() > 1 => {
                eprintln!("mount: unrecognized option '{opt}'");
                return 1;
            }
            _ => positional.push(s),
        }
    }

    if !mount_all && positional.is_empty() {
        return print_mounted_filesystems(fstype.as_deref());
    }

    if mount_all {
        return mount_all_from_fstab(fstype.as_deref(), &raw_opts, fake);
    }

    let combined_opts = raw_opts.join(",");
    let parsed_opts = parse_mount_options(&combined_opts);

    if positional.len() == 1 {
        let target = &positional[0];
        if (parsed_opts.flags & MS_REMOUNT) != 0 {
            if fake {
                return 0;
            }
            return match perform_mount(None, target, fstype.as_deref(), &parsed_opts) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("mount: remounting {target} failed: {err}");
                    1
                }
            };
        }
        return mount_single_from_fstab(target, fstype.as_deref(), &raw_opts, fake);
    }

    if positional.len() > 2 {
        eprintln!("mount: too many arguments");
        return 1;
    }

    let source = resolve_mount_source(&positional[0]);
    let target = &positional[1];
    if fake {
        return 0;
    }

    match perform_mount(Some(&source), target, fstype.as_deref(), &parsed_opts) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("mount: mounting {source} on {target} failed: {err}");
            1
        }
    }
}

fn print_mounted_filesystems(filter_type: Option<&str>) -> i32 {
    use std::io::Write;

    let content = fs::read_to_string("/proc/mounts")
        .or_else(|_| fs::read_to_string("/etc/mtab"));
    let Ok(content) = content else {
        eprintln!("mount: cannot read /proc/mounts");
        return 1;
    };
    let mut out = io::stdout().lock();
    for entry in parse_mount_table(&content) {
        if let Some(ft) = filter_type
            && entry.fstype != ft
        {
            continue;
        }
        if let Err(err) = writeln!(
            out,
            "{} on {} type {} ({})",
            entry.source, entry.target, entry.fstype, entry.options
        ) {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return 0;
            }
            eprintln!("mount: write error: {err}");
            return 1;
        }
    }
    0
}

fn mount_all_from_fstab(filter_type: Option<&str>, extra_opts: &[String], fake: bool) -> i32 {
    let Ok(content) = fs::read_to_string("/etc/fstab") else {
        eprintln!("mount: cannot read /etc/fstab");
        return 1;
    };
    let mut exit_code = 0;
    for entry in parse_mount_table(&content) {
        if entry.fstype == "swap" || entry.fstype == "ignore" {
            continue;
        }
        if let Some(ft) = filter_type
            && !fstab_type_matches(&entry.fstype, ft)
        {
            continue;
        }
        let mut combined = entry.options.clone();
        for o in extra_opts {
            if !combined.is_empty() {
                combined.push(',');
            }
            combined.push_str(o);
        }
        let parsed = parse_mount_options(&combined);
        if parsed.noauto {
            continue;
        }
        if fake {
            continue;
        }
        let resolved_source = resolve_mount_source(&entry.source);
        if let Err(err) = perform_mount(
            Some(&resolved_source),
            &entry.target,
            Some(&entry.fstype),
            &parsed,
        ) {
            // `EBUSY` on `-a` usually means already mounted (e.g. /proc, /sys, /).
            if err.raw_os_error() == Some(libc::EBUSY) || parsed.nofail {
                continue;
            }
            eprintln!(
                "mount: mounting {} on {} failed: {err}",
                entry.source, entry.target
            );
            exit_code = 1;
        }
    }
    exit_code
}

fn mount_single_from_fstab(
    query: &str,
    override_type: Option<&str>,
    extra_opts: &[String],
    fake: bool,
) -> i32 {
    let Ok(content) = fs::read_to_string("/etc/fstab") else {
        eprintln!("mount: cannot find {query} in /etc/fstab");
        return 1;
    };
    let Some(entry) = parse_mount_table(&content)
        .into_iter()
        .find(|e| e.target == query || e.source == query)
    else {
        eprintln!("mount: can't find {query} in /etc/fstab");
        return 1;
    };

    let mut combined = entry.options;
    for o in extra_opts {
        if !combined.is_empty() {
            combined.push(',');
        }
        combined.push_str(o);
    }
    let parsed = parse_mount_options(&combined);
    if fake {
        return 0;
    }

    let ft = override_type.unwrap_or(&entry.fstype);
    let resolved_source = resolve_mount_source(&entry.source);
    match perform_mount(Some(&resolved_source), &entry.target, Some(ft), &parsed) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!(
                "mount: mounting {} on {} failed: {err}",
                entry.source, entry.target
            );
            1
        }
    }
}

/// Parse `UUID=`, `LABEL=`, `PARTLABEL=`, or `PARTUUID=` mount source specifiers into
/// their canonical `/dev/disk/by-*` path (if well-formed).
fn parse_device_tag_path(source: &str) -> Option<String> {
    let (subdir, raw_val) = if let Some(v) = source.strip_prefix("UUID=") {
        ("by-uuid", v)
    } else if let Some(v) = source.strip_prefix("LABEL=") {
        ("by-label", v)
    } else if let Some(v) = source.strip_prefix("PARTLABEL=") {
        ("by-partlabel", v)
    } else {
        let v = source.strip_prefix("PARTUUID=")?;
        ("by-partuuid", v)
    };
    let val = raw_val.trim().trim_matches('"').trim_matches('\'');
    if val.is_empty() || val.contains('/') || val.contains('\0') {
        return None;
    }
    Some(format!("/dev/disk/{subdir}/{val}"))
}

/// Resolve `UUID=`, `LABEL=`, `PARTLABEL=`, or `PARTUUID=` mount sources to a block device path,
/// checking `/dev/disk/by-*` first and falling back to `blkid -t <SPEC> -o device` on udev-less systems.
pub fn resolve_mount_source(source: &str) -> String {
    let Some(by_disk_path) = parse_device_tag_path(source) else {
        return source.to_string();
    };
    if std::path::Path::new(&by_disk_path).exists() {
        return by_disk_path;
    }
    if let Ok(out) = std::process::Command::new("blkid")
        .args(["-t", source, "-o", "device"])
        .output()
        && out.status.success()
        && let Some(dev) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
    {
        return dev.to_string();
    }
    by_disk_path
}

/// Match an fstab filesystem type against a `-t` filter (supports `no<type>` and comma-separated lists).
fn fstab_type_matches(entry_type: &str, filter: &str) -> bool {
    if let Some(negated) = filter.strip_prefix("no") {
        !negated.split(',').any(|t| t == entry_type)
    } else {
        filter.split(',').any(|t| t == entry_type)
    }
}

#[cfg(target_os = "linux")]
fn perform_mount(
    source: Option<&str>,
    target: &str,
    fstype: Option<&str>,
    opts: &ParsedMountOpts,
) -> io::Result<()> {
    use std::ffi::CString;
    use std::ptr;

    let c_target = CString::new(target)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target contains NUL byte"))?;
    let c_source = match source {
        Some(s) => Some(CString::new(s).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "source contains NUL byte")
        })?),
        None => None,
    };
    let c_data = if opts.data.is_empty() {
        None
    } else {
        Some(CString::new(opts.data.as_str()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "mount data contains NUL byte")
        })?)
    };

    let src_ptr = c_source.as_ref().map_or(ptr::null(), |c| c.as_ptr());
    let data_ptr = c_data
        .as_ref()
        .map_or(ptr::null(), |c| c.as_ptr().cast::<libc::c_void>());
    #[allow(clippy::unnecessary_cast)]
    let flags = opts.flags as libc::c_ulong;

    // Bind, move, and remount operations do not require a filesystem type.
    let no_fs_needed = (opts.flags & (MS_BIND | MS_MOVE | MS_REMOUNT)) != 0;
    if no_fs_needed {
        let c_fs = match fstype.filter(|t| *t != "auto" && !t.is_empty()) {
            Some(t) => Some(CString::new(t).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "fstype contains NUL byte")
            })?),
            None => None,
        };
        let fs_ptr = c_fs.as_ref().map_or(ptr::null(), |c| c.as_ptr());
        let rc = unsafe { libc::mount(src_ptr, c_target.as_ptr(), fs_ptr, flags, data_ptr) };
        return if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
    }

    match fstype.filter(|t| *t != "auto" && !t.is_empty()) {
        Some(explicit_fs) => {
            let c_fs = CString::new(explicit_fs).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "fstype contains NUL byte")
            })?;
            let rc =
                unsafe { libc::mount(src_ptr, c_target.as_ptr(), c_fs.as_ptr(), flags, data_ptr) };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
        None => {
            // Probe block filesystems advertised by `/proc/filesystems` (falling back to common ones).
            let candidates = discover_block_filesystems();
            let mut last_err = io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not determine filesystem type",
            );
            for fs_name in candidates {
                let Ok(c_fs) = CString::new(fs_name.as_str()) else {
                    continue;
                };
                let rc = unsafe {
                    libc::mount(src_ptr, c_target.as_ptr(), c_fs.as_ptr(), flags, data_ptr)
                };
                if rc == 0 {
                    return Ok(());
                }
                let err = io::Error::last_os_error();
                let code = err.raw_os_error().unwrap_or(0);
                // Only keep probing on filesystem-mismatch errors.
                if code != libc::EINVAL && code != libc::ENODEV {
                    return Err(err);
                }
                last_err = err;
            }
            Err(last_err)
        }
    }
}

#[cfg(target_os = "linux")]
fn discover_block_filesystems() -> Vec<String> {
    let mut list = Vec::new();
    if let Ok(content) = fs::read_to_string("/proc/filesystems") {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("nodev") {
                continue;
            }
            if let Some(fs_name) = trimmed.split_whitespace().last() {
                list.push(fs_name.to_string());
            }
        }
    }
    if list.is_empty() {
        for fallback in ["ext4", "ext3", "ext2", "vfat", "squashfs", "iso9660", "xfs", "btrfs"] {
            list.push(fallback.to_string());
        }
    }
    list
}

#[cfg(not(target_os = "linux"))]
fn perform_mount(
    _source: Option<&str>,
    _target: &str,
    _fstype: Option<&str>,
    _opts: &ParsedMountOpts,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "kernel mount(2) is only supported on Linux",
    ))
}

/// Entry point for the `umount` applet.
pub fn umount_main(args: Vec<OsString>) -> i32 {
    let mut unmount_all = false;
    let mut force = false;
    let mut lazy = false;
    let mut remount_ro_on_busy = false;
    let mut targets: Vec<String> = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        match s.as_str() {
            "-h" | "--help" => {
                print_umount_usage();
                return 0;
            }
            "-a" | "--all" => unmount_all = true,
            "-f" | "--force" => force = true,
            "-l" | "--lazy" => lazy = true,
            "-r" | "--read-only" => remount_ro_on_busy = true,
            "-n" | "--no-mtab" | "-v" | "--verbose" | "-d" => {}
            "--" => {
                for rest in iter {
                    targets.push(rest.to_string_lossy().into_owned());
                }
                break;
            }
            opt if opt.starts_with('-') && opt.len() > 2 && !opt.starts_with("--") => {
                for ch in opt[1..].chars() {
                    match ch {
                        'a' => unmount_all = true,
                        'f' => force = true,
                        'l' => lazy = true,
                        'r' => remount_ro_on_busy = true,
                        'n' | 'v' | 'd' => {}
                        _ => {
                            eprintln!("umount: unrecognized option '-{ch}'");
                            return 1;
                        }
                    }
                }
            }
            opt if opt.starts_with('-') && opt.len() > 1 => {
                eprintln!("umount: unrecognized option '{opt}'");
                return 1;
            }
            _ => targets.push(s),
        }
    }

    if unmount_all {
        return umount_all_mounts(force, lazy, remount_ro_on_busy);
    }

    if targets.is_empty() {
        eprintln!("umount: missing target operand");
        return 1;
    }

    let mut exit_code = 0;
    for target in &targets {
        if let Err(err) = perform_umount(target, force, lazy, remount_ro_on_busy) {
            eprintln!("umount: {target}: {err}");
            exit_code = 1;
        }
    }
    exit_code
}

fn umount_all_mounts(force: bool, lazy: bool, remount_ro_on_busy: bool) -> i32 {
    let Ok(content) = fs::read_to_string("/proc/mounts") else {
        eprintln!("umount: cannot read /proc/mounts");
        return 1;
    };
    let entries = parse_mount_table(&content);
    let mut exit_code = 0;

    // Unmount in reverse order so nested mountpoints are detached before parents.
    for entry in entries.into_iter().rev() {
        let target = entry.target.as_str();
        // Keep core pseudo-filesystems and in-memory runtime mounts until the kernel halts.
        if matches!(target, "/proc" | "/sys" | "/dev" | "/dev/pts" | "/run") {
            continue;
        }
        if target == "/" {
            if remount_ro_on_busy {
                let ro_opts = ParsedMountOpts {
                    flags: MS_REMOUNT | MS_RDONLY,
                    data: String::new(),
                    noauto: false,
                    nofail: false,
                };
                if let Err(err) = perform_mount(None, "/", None, &ro_opts) {
                    eprintln!("umount: remounting / read-only failed: {err}");
                    exit_code = 1;
                }
            }
            continue;
        }
        if let Err(err) = perform_umount(target, force, lazy, remount_ro_on_busy) {
            eprintln!("umount: {target}: {err}");
            exit_code = 1;
        }
    }
    exit_code
}

#[cfg(target_os = "linux")]
fn perform_umount(target: &str, force: bool, lazy: bool, remount_ro_on_busy: bool) -> io::Result<()> {
    use std::ffi::CString;

    let c_target = CString::new(target)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target contains NUL byte"))?;
    let mut flags: libc::c_int = 0;
    if force {
        flags |= libc::MNT_FORCE;
    }
    if lazy {
        flags |= libc::MNT_DETACH;
    }

    let rc = unsafe { libc::umount2(c_target.as_ptr(), flags) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if remount_ro_on_busy && err.raw_os_error() == Some(libc::EBUSY) {
        let ro_opts = ParsedMountOpts {
            flags: MS_REMOUNT | MS_RDONLY,
            data: String::new(),
            noauto: false,
            nofail: false,
        };
        return perform_mount(None, target, None, &ro_opts);
    }
    Err(err)
}

#[cfg(not(target_os = "linux"))]
fn perform_umount(
    _target: &str,
    _force: bool,
    _lazy: bool,
    _remount_ro_on_busy: bool,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "kernel umount2(2) is only supported on Linux",
    ))
}

fn print_mount_usage() {
    println!(
        "Usage: mount [-a] [-r|-w] [-t TYPE] [-o OPT,...] [SOURCE] [TARGET]\n\
         \n\
         BusyBox-compatible mount applet (rustbox-init).\n\
         \n\
         Options:\n\
         \x20 -a, --all           Mount all filesystems listed in /etc/fstab\n\
         \x20 -t, --types TYPE    Filesystem type (e.g. proc, sysfs, devtmpfs, ext4, tmpfs)\n\
         \x20 -o, --options OPT   Comma-separated mount options (rw, ro, remount, nosuid, nodev, ...)\n\
         \x20 -r, --read-only     Mount filesystem read-only (same as -o ro)\n\
         \x20 -w, --read-write    Mount filesystem read-write (same as -o rw)\n\
         \x20 -B, --bind          Bind-mount a directory (same as -o bind)\n\
         \x20 -R, --rbind         Recursively bind-mount a directory\n\
         \x20 -M, --move          Move an existing mount point\n\
         \x20 -f, --fake          Dry-run without invoking mount(2)\n\
         \x20 -h, --help          Show this help message"
    );
}

fn print_umount_usage() {
    println!(
        "Usage: umount [-a] [-f] [-l] [-r] [TARGET...]\n\
         \n\
         BusyBox-compatible umount applet (rustbox-init).\n\
         \n\
         Options:\n\
         \x20 -a, --all           Unmount all filesystems in /proc/mounts (in reverse order)\n\
         \x20 -f, --force         Force unmount (MNT_FORCE)\n\
         \x20 -l, --lazy          Lazy detach (MNT_DETACH)\n\
         \x20 -r, --read-only     Remount read-only if unmounting fails with EBUSY\n\
         \x20 -h, --help          Show this help message"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mount_options_handles_flags_and_fs_data() {
        let parsed = parse_mount_options("defaults,nosuid,nodev,noexec,mode=0755,gid=5");
        assert_eq!(parsed.flags, MS_NOSUID | MS_NODEV | MS_NOEXEC);
        assert_eq!(parsed.data, "mode=0755,gid=5");
        assert!(!parsed.noauto);
        assert!(!parsed.nofail);

        let remount = parse_mount_options("ro,remount,rw,noauto,nofail");
        assert_eq!(remount.flags, MS_REMOUNT);
        assert_eq!(remount.data, "");
        assert!(remount.noauto);
        assert!(remount.nofail);

        let rbind = parse_mount_options("rbind,relatime");
        assert_eq!(rbind.flags, MS_BIND | MS_REC | MS_RELATIME);
    }

    #[test]
    fn parse_mount_table_handles_comments_and_octal_escapes() {
        let fstab = "\
# comment line
proc        /proc        proc      defaults,nosuid,nodev,noexec  0  0
/dev/vda2   /mnt/my\\040dir ext4    rw,relatime                   0  1
";
        let entries = parse_mount_table(fstab);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].source, "proc");
        assert_eq!(entries[0].target, "/proc");
        assert_eq!(entries[0].fstype, "proc");
        assert_eq!(entries[1].target, "/mnt/my dir");
        assert_eq!(entries[1].fstype, "ext4");
    }

    #[test]
    fn fstab_type_matching_supports_lists_and_negation() {
        assert!(fstab_type_matches("ext4", "ext4,vfat"));
        assert!(!fstab_type_matches("tmpfs", "ext4,vfat"));
        assert!(fstab_type_matches("ext4", "noproc,sysfs"));
        assert!(!fstab_type_matches("proc", "noproc,sysfs"));
    }

    #[test]
    fn resolves_uuid_label_and_partlabel_mount_sources() {
        assert_eq!(
            parse_device_tag_path("UUID=1234-ABCD").as_deref(),
            Some("/dev/disk/by-uuid/1234-ABCD")
        );
        assert_eq!(
            parse_device_tag_path("LABEL=\"rustbox-data\"").as_deref(),
            Some("/dev/disk/by-label/rustbox-data")
        );
        assert_eq!(
            parse_device_tag_path("PARTLABEL=rootfs-a").as_deref(),
            Some("/dev/disk/by-partlabel/rootfs-a")
        );
        assert_eq!(
            parse_device_tag_path("PARTUUID=abcd-ef01").as_deref(),
            Some("/dev/disk/by-partuuid/abcd-ef01")
        );
        assert_eq!(parse_device_tag_path("LABEL=../escape"), None);
        assert_eq!(parse_device_tag_path("/dev/vda2"), None);
        assert_eq!(resolve_mount_source("/dev/vda2"), "/dev/vda2");
    }

    #[test]
    fn help_and_fake_flags_succeed_cross_platform() {
        assert_eq!(
            mount_main(vec![OsString::from("mount"), OsString::from("--help")]),
            0
        );
        assert_eq!(
            mount_main(vec![
                OsString::from("mount"),
                OsString::from("-f"),
                OsString::from("-t"),
                OsString::from("tmpfs"),
                OsString::from("tmpfs"),
                OsString::from("/tmp"),
            ]),
            0
        );
        assert_eq!(
            umount_main(vec![OsString::from("umount"), OsString::from("--help")]),
            0
        );
    }
}
