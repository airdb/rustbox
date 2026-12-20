//! Pure-Rust `.deb` package reader and filesystem extractor.
//!
//! A Debian `.deb` package is a standard Unix `ar` archive containing:
//! 1. `debian-binary` (format version, typically `2.0\n`)
//! 2. `control.tar.{gz,xz,zst,}` (package metadata `./control` and maintainer scripts)
//! 3. `data.tar.{gz,xz,zst,}` (payload files extracted into `config.root_dir`)

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Cursor, Read, Write};
use std::os::unix::fs::{self as unix_fs, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::read::GzDecoder;
use ruzstd::decoding::StreamingDecoder;
use tar::{Archive as TarArchive, EntryType};

use crate::config::AptConfig;
use crate::db::{DpkgDb, is_valid_package_name, sanitize_archive_path};
use crate::deb822::{Stanza, parse_stanzas};

/// Parsed metadata and extracted file manifest from installing a `.deb` package.
#[derive(Debug)]
pub struct InstallReport {
    pub package: String,
    pub version: String,
    pub files_extracted: usize,
    pub postinst_path: Option<std::path::PathBuf>,
}

/// Inspect and extract a `.deb` archive into `config.root_dir`, updating `db`,
/// and immediately run post-install configuration hooks.
pub fn install_deb(
    config: &AptConfig,
    db: &mut DpkgDb,
    deb_path: &Path,
) -> io::Result<InstallReport> {
    let report = unpack_deb(config, db, deb_path)?;
    configure_packages(config, std::slice::from_ref(&report));
    Ok(report)
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

struct ParsedControl {
    stanza: Stanza,
    pkg_name: String,
    pkg_ver: String,
    scripts: ControlFiles,
}

fn parse_and_validate_control(control_name: &str, control_raw: &[u8]) -> io::Result<ParsedControl> {
    let control_tar = decompress_by_name(control_name, control_raw)?;
    let (stanza, scripts) = read_control_tar(&control_tar)?;

    let pkg_name = stanza
        .get("Package")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "control missing Package field"))?
        .to_string();
    if !is_valid_package_name(&pkg_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid Debian package name '{pkg_name}'"),
        ));
    }
    let pkg_ver = stanza.get("Version").unwrap_or("0").to_string();

    Ok(ParsedControl {
        stanza,
        pkg_name,
        pkg_ver,
        scripts,
    })
}

/// Unpack a `.deb` archive into `config.root_dir` and update `db` without running
/// `postinst` hooks yet. Call [`configure_packages`] once all `.deb`s in a batch are unpacked.
///
/// Validates `control.tar.*` before touching the filesystem, then streams `data.tar.*`
/// directly from disk/decompressor into the filesystem in O(1) RAM so large Debian packages
/// (`git`, `python3`, `nodejs`, etc.) unpack safely inside small-memory containers and MicroVMs
/// without triggering OOM.
pub fn unpack_deb(
    config: &AptConfig,
    db: &mut DpkgDb,
    deb_path: &Path,
) -> io::Result<InstallReport> {
    let file = File::open(deb_path)?;
    let mut archive = ar::Archive::new(BufReader::with_capacity(64 * 1024, file));

    let mut parsed_control: Option<ParsedControl> = None;
    let mut installed_files: Option<Vec<String>> = None;
    let mut deferred_data: Option<(String, TempFileGuard)> = None;

    while let Some(entry_res) = archive.next_entry() {
        let mut entry = entry_res?;
        let name = String::from_utf8_lossy(entry.header().identifier())
            .trim_end_matches('/')
            .to_string();

        if name.starts_with("control.tar") {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            // 1. Parse and validate control.tar.* immediately before extracting any payload files.
            parsed_control = Some(parse_and_validate_control(&name, &buf)?);
        } else if name.starts_with("data.tar") {
            if parsed_control.is_some() {
                // Standard `.deb` order (`control.tar.*` precedes `data.tar.*`):
                // control is already validated, so stream `data.tar.*` directly in O(1) RAM.
                installed_files = Some(extract_data_stream(config, &name, entry)?);
            } else {
                // Rare out-of-order `.deb`: spill `data.tar.*` to a temp file in O(1) RAM
                // and extract only after `control.tar.*` has been validated.
                let tmp_path = unique_unpack_temp_path(config, &name);
                if let Some(parent) = tmp_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let guard = TempFileGuard::new(tmp_path.clone());
                let mut writer = BufWriter::with_capacity(64 * 1024, File::create(&tmp_path)?);
                io::copy(&mut entry, &mut writer)?;
                writer.flush()?;
                deferred_data = Some((name, guard));
            }
        }
    }

    let ParsedControl {
        stanza: control_stanza,
        pkg_name,
        pkg_ver,
        scripts,
    } = parsed_control.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("'{}' is missing control.tar.*", deb_path.display()),
        )
    })?;

    // 2. Extract deferred data.tar.* if it appeared before control.tar.* (before writing
    //    dpkg metadata so a missing or corrupt data archive leaves no stale scripts behind).
    let installed_files = match (installed_files, deferred_data) {
        (Some(files), _) => files,
        (None, Some((data_name, tmp_guard))) => {
            let tmp_path = tmp_guard.path().expect("temp file guard holds path");
            File::open(tmp_path).and_then(|f| {
                extract_data_stream(config, &data_name, BufReader::with_capacity(64 * 1024, f))
            })?
        }
        (None, None) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("'{}' is missing data.tar.*", deb_path.display()),
            ));
        }
    };
    let files_extracted = installed_files.len();

    // 3. Save maintainer scripts & control metadata (`templates`, `config`, `conffiles`, ...)
    //    under /var/lib/dpkg/info/<pkg>.<file>.
    fs::create_dir_all(config.dpkg_info_dir())?;
    let mut postinst_path = None;
    for (script_name, script_bytes) in scripts {
        let dest = config.dpkg_info_dir().join(format!("{pkg_name}.{script_name}"));
        fs::write(&dest, &script_bytes)?;
        let mode = if matches!(
            script_name.as_str(),
            "preinst" | "postinst" | "prerm" | "postrm" | "config"
        ) {
            0o755
        } else {
            0o644
        };
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(mode));
        if script_name == "postinst" {
            postinst_path = Some(dest);
        }
    }

    // 4. Record in /var/lib/dpkg/status and /var/lib/dpkg/info/<pkg>.list.
    db.record_install(config, control_stanza, &installed_files)?;

    Ok(InstallReport {
        package: pkg_name,
        version: pkg_ver,
        files_extracted,
        postinst_path,
    })
}

/// Run `/sbin/ldconfig` (if present) and `postinst configure` for a batch of unpacked packages.
/// Returns the names of any packages whose `postinst` exited with a non-zero status.
pub fn configure_packages(config: &AptConfig, reports: &[InstallReport]) -> Vec<String> {
    let mut warnings = Vec::new();
    if config.no_scripts || config.root_dir != Path::new("/") {
        return warnings;
    }

    refresh_ldconfig();

    for rep in reports {
        if let Some(ref script) = rep.postinst_path {
            println!("Setting up {} ({}) ...", rep.package, rep.version);
            let mut ok = run_maint_script(&rep.package, "postinst", script, "configure", config.verbose);
            if rep.package == "ca-certificates"
                && ensure_ca_certificates_bundle(&config.root_dir).unwrap_or(0) > 0
            {
                ok = true;
            }
            if !ok {
                warnings.push(rep.package.clone());
            }
        } else if rep.package == "ca-certificates" {
            let _ = ensure_ca_certificates_bundle(&config.root_dir);
        }
    }

    if !warnings.is_empty() {
        eprintln!(
            "W: {} package(s) reported warnings during postinst ({}).\n\
             \x20  To view full script trace, run:\n\
             \x20    dpkg -v --configure {}\n\
             \x20  Or if a Debian Essential tool (e.g. find, awk, tar) is missing:\n\
             \x20    apt bootstrap -y && dpkg --configure -a",
            warnings.len(),
            warnings.join(", "),
            warnings.join(" ")
        );
    }

    warnings
}

/// Run `postinst configure` for an already-installed package (used by `dpkg --configure`).
pub fn configure_installed_package(config: &AptConfig, pkg_name: &str, version: &str) -> bool {
    if config.no_scripts || config.root_dir != Path::new("/") || !is_valid_package_name(pkg_name) {
        return true;
    }
    refresh_ldconfig();
    let script = config.dpkg_info_dir().join(format!("{pkg_name}.postinst"));
    if script.is_file() {
        println!("Setting up {pkg_name} ({version}) ...");
        let mut ok = run_maint_script(pkg_name, "postinst", &script, "configure", config.verbose);
        if pkg_name == "ca-certificates"
            && ensure_ca_certificates_bundle(&config.root_dir).unwrap_or(0) > 0
        {
            ok = true;
        }
        return ok;
    }
    if pkg_name == "ca-certificates" {
        let _ = ensure_ca_certificates_bundle(&config.root_dir);
    }
    true
}

/// Run `prerm remove` for a package before deleting its files (best-effort).
pub fn run_prerm(config: &AptConfig, pkg_name: &str) {
    if config.no_scripts || config.root_dir != Path::new("/") || !is_valid_package_name(pkg_name) {
        return;
    }
    let script = config.dpkg_info_dir().join(format!("{pkg_name}.prerm"));
    if script.is_file() {
        let _ = run_maint_script(pkg_name, "prerm", &script, "remove", config.verbose);
    }
}

/// Decompress a `.gz`, `.xz`, `.lzma`, `.zst`, or uncompressed payload based on filename extension.
pub fn decompress_by_name(name: &str, raw: &[u8]) -> io::Result<Vec<u8>> {
    if name.ends_with(".gz") {
        let mut decoder = GzDecoder::new(Cursor::new(raw));
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        Ok(out)
    } else if name.ends_with(".xz") {
        let mut reader = BufReader::new(Cursor::new(raw));
        let mut out = Vec::new();
        lzma_rs::xz_decompress(&mut reader, &mut out)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("xz decode error: {e}")))?;
        Ok(out)
    } else if name.ends_with(".lzma") {
        let mut reader = BufReader::new(Cursor::new(raw));
        let mut out = Vec::new();
        lzma_rs::lzma_decompress(&mut reader, &mut out)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("lzma decode error: {e}")))?;
        Ok(out)
    } else if name.ends_with(".zst") {
        let mut decoder = StreamingDecoder::new(Cursor::new(raw)).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("zstd init error: {e}"))
        })?;
        let mut out = Vec::new();
        decoder.read_to_end(&mut out)?;
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

type ControlFiles = Vec<(String, Vec<u8>)>;

fn read_control_tar(tar_bytes: &[u8]) -> io::Result<(Stanza, ControlFiles)> {
    let mut tar = TarArchive::new(Cursor::new(tar_bytes));
    let mut control_stanza: Option<Stanza> = None;
    let mut scripts = Vec::new();

    for entry_res in tar.entries()? {
        let mut entry = entry_res?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if fname == "control" {
            let mut text = String::new();
            entry.read_to_string(&mut text)?;
            control_stanza = parse_stanzas(&text).into_iter().next();
        } else if is_valid_control_filename(fname) {
            // Preserve all control archive files (preinst, postinst, prerm, postrm,
            // config, templates, conffiles, triggers, shlibs, symbols, md5sums, ...).
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            scripts.push((fname.to_string(), data));
        }
    }

    let stanza = control_stanza.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "control archive did not contain a valid control file",
        )
    })?;
    Ok((stanza, scripts))
}

fn is_valid_control_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Core RustBox paths that `.deb` extraction must never overwrite so RustBox's
/// multi-call binary, PID 1 init, mount/power applets, and pure-Rust APT/dpkg stack remain intact.
fn is_protected_rustbox_path(rel: &str) -> bool {
    matches!(
        rel,
        "bin/rustbox"
            | "bin/mount"
            | "bin/umount"
            | "bin/systemctl"
            | "linuxrc"
            | "sbin/init"
            | "sbin/halt"
            | "sbin/poweroff"
            | "sbin/reboot"
            | "usr/bin/apt"
            | "usr/bin/apt-get"
            | "usr/bin/deb-systemd-helper"
            | "usr/bin/deb-systemd-invoke"
            | "usr/bin/dpkg"
            | "usr/bin/dpkg-divert"
            | "usr/bin/dpkg-maintscript-helper"
            | "usr/bin/dpkg-query"
            | "usr/bin/dpkg-realpath"
            | "usr/bin/dpkg-statoverride"
            | "usr/bin/dpkg-trigger"
            | "usr/bin/mount"
            | "usr/bin/systemctl"
            | "usr/bin/umount"
            | "usr/bin/update-alternatives"
            | "usr/bin/uptime"
            | "usr/sbin/halt"
            | "usr/sbin/init"
            | "usr/sbin/invoke-rc.d"
            | "usr/sbin/poweroff"
            | "usr/sbin/reboot"
            | "usr/sbin/update-rc.d"
    )
}

fn unique_unpack_temp_path(config: &AptConfig, tag: &str) -> PathBuf {
    let dir = config.archives_dir();
    let safe_tag = tag.replace(['/', '\\'], "_");
    dir.join(format!(".unpack-{}-{safe_tag}.tmp", std::process::id()))
}

fn extract_data_stream<R: Read>(
    config: &AptConfig,
    data_name: &str,
    reader: R,
) -> io::Result<Vec<String>> {
    if data_name.ends_with(".gz") {
        let decoder = GzDecoder::new(BufReader::with_capacity(64 * 1024, reader));
        extract_data_tar_reader(config, decoder)
    } else if data_name.ends_with(".zst") {
        let decoder = StreamingDecoder::new(BufReader::with_capacity(64 * 1024, reader)).map_err(
            |e| io::Error::new(io::ErrorKind::InvalidData, format!("zstd init error: {e}")),
        )?;
        extract_data_tar_reader(config, decoder)
    } else if data_name.ends_with(".xz") || data_name.ends_with(".lzma") {
        // `lzma_rs` pushes into a `Write`; stream-decompress to a temp tar file on disk so
        // peak RAM stays tiny even for 100+ MB packages.
        let tmp_tar = unique_unpack_temp_path(config, "data.tar");
        if let Some(parent) = tmp_tar.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_guard = TempFileGuard::new(tmp_tar);
        let tmp_path = tmp_guard.path().expect("temp file guard holds path");
        {
            let mut buf_reader = BufReader::with_capacity(64 * 1024, reader);
            let mut writer = BufWriter::with_capacity(64 * 1024, File::create(tmp_path)?);
            if data_name.ends_with(".xz") {
                lzma_rs::xz_decompress(&mut buf_reader, &mut writer).map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("xz decode error: {e}"))
                })?;
            } else {
                lzma_rs::lzma_decompress(&mut buf_reader, &mut writer).map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("lzma decode error: {e}"))
                })?;
            }
            writer.flush()?;
        }
        let file = File::open(tmp_path)?;
        extract_data_tar_reader(config, BufReader::with_capacity(64 * 1024, file))
    } else {
        extract_data_tar_reader(config, BufReader::with_capacity(64 * 1024, reader))
    }
}

fn extract_data_tar_reader<R: Read>(config: &AptConfig, reader: R) -> io::Result<Vec<String>> {
    let mut tar = TarArchive::new(reader);
    let mut installed_files = Vec::new();
    let canon_root = fs::canonicalize(&config.root_dir).unwrap_or_else(|_| config.root_dir.clone());

    for entry_res in tar.entries()? {
        let mut entry = entry_res?;
        let raw_path = entry.path()?.into_owned();
        let Some(rel_path) = sanitize_archive_path(&raw_path) else {
            continue;
        };
        let rel_str = rel_path.to_string_lossy().into_owned();

        // Never overwrite the running RustBox binary or its core init/apt/dpkg entrypoints.
        if is_protected_rustbox_path(&rel_str) {
            eprintln!("rustbox-apt: preserving /{rel_str} (skipped overwrite)");
            continue;
        }

        let dst = config.root_dir.join(&rel_path);
        // Defend against tar symlink-slip escapes (e.g. symlink `a -> /outside` followed by `a/file`).
        if !parent_stays_within_root(&canon_root, &dst) {
            eprintln!("rustbox-apt: skipping path escaping root via symlink: {rel_str}");
            continue;
        }
        let entry_type = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);

        match entry_type {
            EntryType::Directory => {
                // Respect Debian usrmerge symlinked directories (e.g. `/lib -> usr/lib`):
                // if `dst` already exists as a symlink to a directory, do NOT replace it!
                if let Ok(meta) = fs::symlink_metadata(&dst) {
                    if meta.file_type().is_symlink() {
                        if let Ok(target_meta) = fs::metadata(&dst)
                            && target_meta.is_dir()
                        {
                            installed_files.push(rel_str);
                            continue;
                        }
                    } else if meta.is_dir() {
                        installed_files.push(rel_str);
                        continue;
                    }
                }
                fs::create_dir_all(&dst)?;
                installed_files.push(rel_str);
            }
            EntryType::Regular | EntryType::Continuous => {
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Ok(meta) = fs::symlink_metadata(&dst)
                    && (meta.is_file() || meta.file_type().is_symlink())
                {
                    let _ = fs::remove_file(&dst);
                }
                let mut out = File::create(&dst)?;
                io::copy(&mut entry, &mut out)?;
                let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(mode & 0o7777));
                installed_files.push(rel_str);
            }
            EntryType::Symlink => {
                if let Some(link_target) = entry.link_name()? {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if let Ok(meta) = fs::symlink_metadata(&dst) {
                        if meta.is_dir() && !meta.file_type().is_symlink() {
                            // Do not clobber an existing real directory with a symlink.
                            continue;
                        }
                        let _ = fs::remove_file(&dst);
                    }
                    unix_fs::symlink(&link_target, &dst)?;
                    installed_files.push(rel_str);
                }
            }
            EntryType::Link => {
                if let Some(link_target) = entry.link_name()?
                    && let Some(clean_target) = sanitize_archive_path(&link_target)
                {
                    let src = config.root_dir.join(&clean_target);
                    // Defend against hardlink-via-symlink escapes (e.g. symlink `a -> /outside`
                    // followed by hardlink `a/secret -> loot`).
                    if !path_stays_within_root(&canon_root, &src) {
                        eprintln!(
                            "rustbox-apt: skipping hardlink source escaping root via symlink: {}",
                            clean_target.display()
                        );
                        continue;
                    }
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if dst.symlink_metadata().is_ok() {
                        let _ = fs::remove_file(&dst);
                    }
                    if src.exists() {
                        fs::hard_link(&src, &dst)?;
                        installed_files.push(rel_str);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(installed_files)
}

/// Check that the deepest existing ancestor of `dst` canonicalizes inside `canon_root`.
fn parent_stays_within_root(canon_root: &Path, dst: &Path) -> bool {
    let mut cur = dst.parent();
    while let Some(dir) = cur {
        if let Ok(canon_dir) = fs::canonicalize(dir) {
            return canon_dir.starts_with(canon_root);
        }
        cur = dir.parent();
    }
    true
}

/// Check that `path` itself (if it exists, following symlinks) and its existing parent
/// canonicalize strictly inside `canon_root`.
fn path_stays_within_root(canon_root: &Path, path: &Path) -> bool {
    if !parent_stays_within_root(canon_root, path) {
        return false;
    }
    match fs::canonicalize(path) {
        Ok(canon_path) => canon_path.starts_with(canon_root),
        Err(_) => true,
    }
}

fn refresh_ldconfig() {
    for ldconfig in ["/sbin/ldconfig", "/usr/sbin/ldconfig"] {
        if Path::new(ldconfig).is_file() {
            let _ = Command::new(ldconfig).status();
            break;
        }
    }
}

fn run_maint_script(
    pkg_name: &str,
    script_kind: &str,
    script_path: &Path,
    action: &str,
    verbose: bool,
) -> bool {
    if !script_path.is_file() {
        return true;
    }
    if verbose {
        eprintln!(
            "rustbox-apt: running /bin/sh -x {} {action} (pkg={pkg_name})",
            script_path.display()
        );
    }
    let mut cmd = Command::new("/bin/sh");
    if verbose {
        cmd.arg("-x");
        cmd.env("DEBCONF_DEBUG", "developer");
    }
    cmd.arg(script_path)
        .arg(action)
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("DPKG_MAINTSCRIPT_PACKAGE", pkg_name)
        .env("DPKG_MAINTSCRIPT_NAME", script_kind)
        .env("DPKG_RUNNING_VERSION", "1.22.0");

    let status = if crate::debconf::should_use_builtin_frontend(script_path) {
        let templates_path = script_path
            .parent()
            .map(|dir| dir.join(format!("{pkg_name}.templates")));
        if verbose {
            eprintln!(
                "rustbox-apt: using built-in zero-Perl debconf frontend for {pkg_name}.{script_kind}"
            );
        }
        crate::debconf::run_with_debconf_frontend(cmd, templates_path.as_deref())
    } else {
        cmd.status()
    };

    match status {
        Ok(s) if s.success() => true,
        Ok(s) => {
            if s.signal() == Some(9) || s.code() == Some(137) {
                let oom_hint = read_cgroup_oom_kills()
                    .filter(|&n| n > 0)
                    .map(|n| format!(" (OOM Killer; cgroup oom_kill={n})"))
                    .unwrap_or_else(|| " (likely Out of Memory / OOM)".to_string());
                eprintln!(
                    "E: {pkg_name}.{script_kind} ({}) was killed by SIGKILL{oom_hint}",
                    script_path.display()
                );
            } else {
                eprintln!(
                    "W: {pkg_name}.{script_kind} ({}) exited with {s}",
                    script_path.display()
                );
            }
            false
        }
        Err(err) => {
            eprintln!(
                "W: could not run {pkg_name}.{script_kind} ({}): {err}",
                script_path.display()
            );
            false
        }
    }
}

fn read_cgroup_oom_kills() -> Option<u64> {
    let text = fs::read_to_string("/sys/fs/cgroup/memory.events").ok()?;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("oom_kill") {
            return parts.next()?.parse::<u64>().ok();
        }
    }
    None
}

/// Pure-Rust fallback for `update-ca-certificates`:
/// 1. If `<root>/etc/ca-certificates.conf` is missing or empty, populate it with relative paths
///    from `<root>/usr/share/ca-certificates` so future `update-ca-certificates` runs succeed.
/// 2. If `<root>/etc/ssl/certs/ca-certificates.crt` is missing or empty, concatenate all `.crt`
///    PEM files under `<root>/usr/share/ca-certificates` and `<root>/usr/local/share/ca-certificates`
///    so TLS tools (`curl`, `git`, `go`, etc.) work even without `findutils` or `debconf`.
pub(crate) fn ensure_ca_certificates_bundle(root: &Path) -> io::Result<usize> {
    let share_dir = root.join("usr/share/ca-certificates");
    let local_dir = root.join("usr/local/share/ca-certificates");

    let mut share_certs = Vec::new();
    collect_crt_files(&share_dir, &mut share_certs);
    share_certs.sort();

    // Populate /etc/ca-certificates.conf if missing/empty so `update-ca-certificates` works too.
    let conf_path = root.join("etc/ca-certificates.conf");
    let conf_missing_or_empty = fs::metadata(&conf_path).map(|m| m.len() == 0).unwrap_or(true);
    if conf_missing_or_empty && !share_certs.is_empty() {
        if let Some(parent) = conf_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut conf = String::from("# Automatically generated by RustBox\n");
        for cert in &share_certs {
            if let Ok(rel) = cert.strip_prefix(&share_dir) {
                conf.push_str(&rel.to_string_lossy());
                conf.push('\n');
            }
        }
        fs::write(&conf_path, conf)?;
    }

    let bundle_path = root.join("etc/ssl/certs/ca-certificates.crt");
    if let Ok(meta) = fs::metadata(&bundle_path)
        && meta.len() > 0
    {
        return Ok(0);
    }

    let mut cert_files = share_certs;
    collect_crt_files(&local_dir, &mut cert_files);
    cert_files.sort();
    if cert_files.is_empty() {
        return Ok(0);
    }

    if let Some(parent) = bundle_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = bundle_path.with_extension("crt.tmp");
    {
        let mut out = io::BufWriter::new(File::create(&tmp_path)?);
        for cert in &cert_files {
            if let Ok(bytes) = fs::read(cert)
                && !bytes.is_empty()
            {
                out.write_all(&bytes)?;
                if !bytes.ends_with(b"\n") {
                    out.write_all(b"\n")?;
                }
            }
        }
        out.flush()?;
    }
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o644))?;
    fs::rename(&tmp_path, &bundle_path)?;
    println!(
        "Generated {} ({} CA certificates).",
        bundle_path.display(),
        cert_files.len()
    );
    Ok(cert_files.len())
}

fn collect_crt_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_crt_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("crt") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_ca_certificates_bundle_when_missing_or_empty() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-apt-ca-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mozilla = tmp.join("usr/share/ca-certificates/mozilla");
        fs::create_dir_all(&mozilla).unwrap();
        fs::write(
            mozilla.join("a.crt"),
            "-----BEGIN CERTIFICATE-----\nAAA\n-----END CERTIFICATE-----",
        )
        .unwrap();
        fs::write(
            mozilla.join("b.crt"),
            "-----BEGIN CERTIFICATE-----\nBBB\n-----END CERTIFICATE-----\n",
        )
        .unwrap();

        // Missing conf & bundle -> both generated from the two certs
        let count = ensure_ca_certificates_bundle(&tmp).unwrap();
        assert_eq!(count, 2);
        let conf = fs::read_to_string(tmp.join("etc/ca-certificates.conf")).unwrap();
        assert!(conf.contains("mozilla/a.crt\n"));
        assert!(conf.contains("mozilla/b.crt\n"));
        let bundle = fs::read_to_string(tmp.join("etc/ssl/certs/ca-certificates.crt")).unwrap();
        assert!(bundle.contains("AAA\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nBBB"));

        // Non-empty bundle -> left untouched (returns 0)
        assert_eq!(ensure_ca_certificates_bundle(&tmp).unwrap(), 0);

        let _ = fs::remove_dir_all(&tmp);
    }
}
