//! APT `Contents-<arch>` sync, `.binindex` sidecar generation, and binary/file package lookup.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;

use crate::config::AptConfig;
use crate::db::DpkgDb;
use crate::deb822::strip_pgp_clearsign;
use crate::sources::{load_sources, sanitize_contents_name};

use super::download::{
    TempFileGuard, by_hash_rel_path, decompress_file_to_writer, format_size,
    http_download_to_file_with_retry, http_get_bytes, is_local_fs_error, parse_release_info,
};

/// A single package/file match returned by `apt search --bin` or `apt search --file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentMatch {
    pub package: String,
    pub path: String,
    pub exact: bool,
}

/// Returns `true` if at least one cached `Contents-*` file exists in `/var/lib/apt/lists/`.
pub fn has_cached_contents(config: &AptConfig) -> bool {
    let Ok(rd) = fs::read_dir(config.lists_dir()) else {
        return false;
    };
    rd.flatten().any(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.contains("_Contents-") && !n.ends_with(".part"))
    })
}

/// Instant zero-network lookup table for common Linux / DevOps CLI commands -> Debian package.
pub fn lookup_well_known_command(bin_name: &str) -> Option<&'static str> {
    match bin_name {
        // Networking & DNS
        "ifconfig" | "netstat" | "arp" | "route" | "mii-tool" => Some("net-tools"),
        "ip" | "ss" | "tc" | "bridge" => Some("iproute2"),
        "dig" | "nslookup" | "host" => Some("dnsutils"),
        "ping" | "ping6" => Some("iputils-ping"),
        "nc" | "netcat" => Some("netcat-openbsd"),
        "curl" => Some("curl"),
        "wget" => Some("wget"),
        "traceroute" | "traceroute6" => Some("traceroute"),
        "mtr" => Some("mtr-tiny"),
        "tcpdump" => Some("tcpdump"),
        "nmap" => Some("nmap"),
        "socat" => Some("socat"),
        "whois" => Some("whois"),
        "ssh" | "scp" | "sftp" | "ssh-keygen" | "ssh-copy-id" => Some("openssh-client"),
        "sshd" => Some("openssh-server"),
        "rsync" => Some("rsync"),
        "iptables" | "ip6tables" => Some("iptables"),
        "ab" | "htpasswd" => Some("apache2-utils"),

        // Editors, pagers, and terminal tools
        "vim" | "vi" | "vimdiff" => Some("vim"),
        "nano" => Some("nano"),
        "less" => Some("less"),
        "tmux" => Some("tmux"),
        "screen" => Some("screen"),
        "htop" => Some("htop"),
        "top" | "pgrep" | "pkill" | "watch" | "sysctl" | "vmstat" => Some("procps"),
        "tree" => Some("tree"),
        "jq" => Some("jq"),
        "fzf" => Some("fzf"),
        "rg" => Some("ripgrep"),
        "batcat" => Some("bat"),
        "fdfind" => Some("fd-find"),
        "ag" => Some("silversearcher-ag"),

        // System diagnostics & core utilities
        "lsof" => Some("lsof"),
        "strace" => Some("strace"),
        "file" => Some("file"),
        "awk" | "mawk" => Some("mawk"),
        "gawk" => Some("gawk"),
        "diff" | "cmp" | "sdiff" => Some("diffutils"),
        "patch" => Some("patch"),
        "bc" | "dc" => Some("bc"),
        "openssl" => Some("openssl"),
        "gpg" | "gpg2" => Some("gnupg"),
        "sudo" => Some("sudo"),
        "man" => Some("man-db"),
        "crontab" => Some("cron"),
        "lsblk" | "blkid" | "mount" | "umount" | "fdisk" | "dmesg" | "setpriv" | "nsenter"
        | "unshare" | "flock" | "lscpu" => Some("util-linux"),
        "lspci" => Some("pciutils"),
        "lsusb" => Some("usbutils"),
        "tput" | "reset" => Some("ncurses-bin"),

        // Compression & archives
        "zip" => Some("zip"),
        "unzip" => Some("unzip"),
        "xz" | "unxz" | "xzcat" => Some("xz-utils"),
        "zstd" | "unzstd" | "zstdcat" => Some("zstd"),
        "bzip2" | "bunzip2" | "bzcat" => Some("bzip2"),
        "7z" => Some("p7zip-full"),

        // Development, runtimes, databases & servers
        "git" => Some("git"),
        "make" => Some("make"),
        "gcc" | "cc" => Some("gcc"),
        "g++" => Some("g++"),
        "clang" => Some("clang"),
        "cmake" => Some("cmake"),
        "pkg-config" => Some("pkg-config"),
        "python3" | "python" => Some("python3"),
        "pip3" | "pip" => Some("python3-pip"),
        "node" | "nodejs" => Some("nodejs"),
        "npm" => Some("npm"),
        "ruby" => Some("ruby"),
        "perl" => Some("perl"),
        "sqlite3" => Some("sqlite3"),
        "psql" => Some("postgresql-client"),
        "mysql" => Some("default-mysql-client"),
        "redis-cli" => Some("redis-tools"),
        "nginx" => Some("nginx"),
        "haproxy" => Some("haproxy"),
        _ => None,
    }
}

/// Download and cache compressed `Contents-<arch>.gz` (and `Contents-all.gz`) indices
/// from configured `deb` sources into `/var/lib/apt/lists/`.
///
/// Builds a lightweight plain-text `.binindex` sidecar (~200 KB) alongside each compressed
/// index so binary lookups finish in milliseconds without re-decompressing 10–40 MB of gzip.
pub fn update_contents(config: &AptConfig) -> io::Result<usize> {
    update_contents_filtered(config, true)
}

/// Synchronize `Contents` indices; set `include_all = false` to skip the ~32 MB `Contents-all.gz`
/// when only architecture-specific binary indices are needed.
pub fn update_contents_filtered(config: &AptConfig, include_all: bool) -> io::Result<usize> {
    let sources = load_sources(config)?;
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no 'deb' repositories found in '{}' or '{}'",
                config.sources_list().display(),
                config.sources_list_dir().display()
            ),
        ));
    }

    fs::create_dir_all(config.lists_dir())?;
    let agent = config.http_agent();
    let mut fetched = 0usize;

    for source in &sources {
        if !source.matches_arch(&config.arch) || source.is_flat() {
            continue;
        }
        let dist_base = format!("{}/dists/{}", source.uri, source.suite);
        let release_text = match http_get_bytes(&agent, &format!("{dist_base}/InRelease")) {
            Ok(bytes) => strip_pgp_clearsign(&String::from_utf8_lossy(&bytes)),
            Err(_) => match http_get_bytes(&agent, &format!("{dist_base}/Release")) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => continue,
            },
        };
        let release_info = parse_release_info(&release_text);
        let release_hashes = &release_info.sha256;

        // Build candidate relative paths for component-level and suite-level Contents files.
        let mut candidate_groups: Vec<Vec<String>> = Vec::new();
        for comp in &source.components {
            candidate_groups.push(vec![
                format!("{comp}/Contents-{}.gz", config.arch),
                format!("{comp}/Contents-{}.xz", config.arch),
            ]);
            if include_all {
                candidate_groups.push(vec![
                    format!("{comp}/Contents-all.gz"),
                    format!("{comp}/Contents-all.xz"),
                ]);
            }
        }
        // Fallback for repositories that publish suite-level Contents-<arch>.gz.
        candidate_groups.push(vec![
            format!("Contents-{}.gz", config.arch),
            format!("Contents-{}.xz", config.arch),
        ]);

        for group in candidate_groups {
            let mut group_ok = false;
            for rel_path in group {
                if !release_hashes.is_empty() && !release_hashes.contains_key(&rel_path) {
                    continue;
                }
                let dst_name = sanitize_contents_name(&source.uri, &source.suite, &rel_path);
                let dst = config.lists_dir().join(dst_name);
                let tmp = dst.with_extension("part");
                let expected = release_hashes.get(&rel_path).map(String::as_str);

                let mut urls = Vec::with_capacity(2);
                if release_info.acquire_by_hash
                    && let Some(hash) = expected
                    && let Some(by_hash) = by_hash_rel_path(&rel_path, hash)
                {
                    urls.push(format!("{dist_base}/{by_hash}"));
                }
                urls.push(format!("{dist_base}/{rel_path}"));

                for url in &urls {
                    match http_download_to_file_with_retry(&agent, url, &tmp, expected, 3) {
                        Ok(nbytes) => {
                            println!("Get: {url} [{}]", format_size(nbytes));
                            fs::rename(&tmp, &dst)?;
                            let _ = build_bin_sidecar(&dst);
                            fetched += 1;
                            group_ok = true;
                            break;
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&tmp);
                            if is_local_fs_error(&e) {
                                return Err(io::Error::new(
                                    e.kind(),
                                    format!(
                                        "cannot write to '{}': {e}",
                                        config.lists_dir().display()
                                    ),
                                ));
                            }
                        }
                    }
                }
                if group_ok {
                    break;
                }
            }
        }
    }

    Ok(fetched)
}

fn bin_sidecar_path(contents_path: &Path) -> PathBuf {
    let mut name = contents_path.as_os_str().to_os_string();
    name.push(".binindex");
    PathBuf::from(name)
}

/// Extract only `bin/` / `sbin/` / `usr/bin/` / `usr/sbin/` lines into a tiny plain-text
/// `.binindex` sidecar (~200 KB) so binary lookups avoid re-decompressing 10–40 MB of gzip.
fn build_bin_sidecar(contents_path: &Path) -> io::Result<PathBuf> {
    let sidecar = bin_sidecar_path(contents_path);
    let tmp = sidecar.with_extension("binindex.part");
    let fname = contents_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    let write_res = (|| -> io::Result<()> {
        let mut writer = BufWriter::with_capacity(64 * 1024, File::create(&tmp)?);
        if fname.ends_with(".gz") {
            let reader =
                BufReader::with_capacity(64 * 1024, GzDecoder::new(File::open(contents_path)?));
            copy_bin_lines(reader, &mut writer)?;
        } else if fname.ends_with(".xz") {
            let tmp_plain = TempFileGuard::new(contents_path.with_extension("xz.scan.tmp"));
            {
                let mut plain_out =
                    BufWriter::with_capacity(64 * 1024, File::create(tmp_plain.path())?);
                decompress_file_to_writer(fname, contents_path, &mut plain_out)?;
                plain_out.flush()?;
            }
            let file = File::open(tmp_plain.path())?;
            copy_bin_lines(BufReader::with_capacity(64 * 1024, file), &mut writer)?;
        } else {
            let reader = BufReader::with_capacity(64 * 1024, File::open(contents_path)?);
            copy_bin_lines(reader, &mut writer)?;
        }
        writer.flush()
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &sidecar)?;
    Ok(sidecar)
}

fn copy_bin_lines<R: BufRead, W: Write>(mut reader: R, writer: &mut W) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if is_bin_prefix(trimmed) {
            writer.write_all(trimmed.as_bytes())?;
            writer.write_all(b"\n")?;
        }
    }
    Ok(())
}

/// Stream-search cached `Contents-*` indices (and locally installed dpkg `.list` files)
/// for packages providing a matching executable (`bin_only == true`) or file path (`bin_only == false`).
pub fn search_contents(
    config: &AptConfig,
    query: &str,
    bin_only: bool,
) -> io::Result<Vec<ContentMatch>> {
    let needle = query.trim().trim_start_matches('/');
    if needle.is_empty() {
        return Ok(Vec::new());
    }

    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut results: Vec<ContentMatch> = Vec::new();

    // 1. Search cached repository `Contents-*` files (streaming decompression).
    let lists_dir = config.lists_dir();
    if lists_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&lists_dir)?
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.contains("_Contents-") && !n.ends_with(".binindex") && !n.ends_with(".part")
                })
            })
            .collect();
        files.sort();

        for path in files {
            // Fast path for binary searches: use (or lazily build once) the tiny `.binindex` sidecar
            // (~200 KB plain text) instead of re-decompressing 10–40 MB of gzip on every lookup.
            if bin_only {
                let sidecar = bin_sidecar_path(&path);
                let sidecar_path = if sidecar.is_file() {
                    Some(sidecar)
                } else {
                    build_bin_sidecar(&path).ok()
                };
                if let Some(sc) = sidecar_path
                    && let Ok(f) = File::open(&sc)
                {
                    scan_contents_reader(
                        BufReader::with_capacity(64 * 1024, f),
                        needle,
                        true,
                        &mut seen,
                        &mut results,
                    )?;
                    continue;
                }
            }

            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.ends_with(".gz") {
                let file = File::open(&path)?;
                let reader = BufReader::new(GzDecoder::new(file));
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            } else if fname.ends_with(".xz") {
                let tmp_plain =
                    TempFileGuard::new(config.lists_dir().join(format!(".{fname}.scan.tmp")));
                {
                    let mut writer =
                        BufWriter::with_capacity(64 * 1024, File::create(tmp_plain.path())?);
                    decompress_file_to_writer(fname, &path, &mut writer)?;
                    writer.flush()?;
                }
                let f = File::open(tmp_plain.path())?;
                scan_contents_reader(
                    BufReader::with_capacity(64 * 1024, f),
                    needle,
                    bin_only,
                    &mut seen,
                    &mut results,
                )?;
            } else {
                let file = File::open(&path)?;
                let reader = BufReader::new(file);
                scan_contents_reader(reader, needle, bin_only, &mut seen, &mut results)?;
            }
        }
    }

    // 2. Also search locally installed packages (`/var/lib/dpkg/info/*.list`).
    if let Ok(db) = DpkgDb::load(config) {
        for inst in db.all() {
            if let Ok(files) = db.list_files(config, &inst.name) {
                for f in files {
                    let rel = f.trim_start_matches('/');
                    if let Some(exact) = match_content_path(rel, needle, bin_only) {
                        let abs = format!("/{rel}");
                        if seen.insert((inst.name.clone(), abs.clone())) {
                            results.push(ContentMatch {
                                package: inst.name.clone(),
                                path: abs,
                                exact,
                            });
                        }
                    }
                }
            }
        }
    }

    // Rank exact matches first, then sort by package name and path.
    results.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| a.package.cmp(&b.package))
            .then_with(|| a.path.cmp(&b.path))
    });

    Ok(results)
}

/// Find and rank packages providing executable `bin_name` (used by `apt command-not-found`).
///
/// Ranking prefers:
/// 1. Package name identical to `bin_name` (e.g. `vim`, `jq`, `curl`)
/// 2. Exact binary path match (e.g. `/usr/sbin/ifconfig` -> `net-tools`)
/// 3. Standard/non-GUI/non-debug packages over `-gtk*`/`-dbg`/`-dev`/`-tiny`/`-traditional` variants
pub fn resolve_binary_packages(config: &AptConfig, bin_name: &str) -> io::Result<Vec<ContentMatch>> {
    let mut matches = search_contents(config, bin_name, true)?;
    matches.sort_by(|a, b| {
        binary_match_rank(a, bin_name)
            .cmp(&binary_match_rank(b, bin_name))
            .then_with(|| a.package.len().cmp(&b.package.len()))
            .then_with(|| a.package.cmp(&b.package))
            .then_with(|| a.path.cmp(&b.path))
    });

    // Deduplicate by package name, keeping the highest-ranked path per package.
    let mut seen_pkgs = BTreeSet::new();
    matches.retain(|m| seen_pkgs.insert(m.package.clone()));
    Ok(matches)
}

fn binary_match_rank(m: &ContentMatch, bin_name: &str) -> (u8, u8) {
    let is_secondary_variant = m.package.ends_with("-dbg")
        || m.package.ends_with("-dev")
        || m.package.ends_with("-tiny")
        || m.package.ends_with("-nox")
        || m.package.ends_with("-athena")
        || m.package.ends_with("-traditional")
        || m.package.contains("-gtk");

    let primary = if m.package == bin_name {
        0
    } else if m.exact && !is_secondary_variant {
        1
    } else if m.exact {
        2
    } else if !is_secondary_variant {
        3
    } else {
        4
    };
    let secondary = u8::from(is_secondary_variant);
    (primary, secondary)
}

fn scan_contents_reader<R: BufRead>(
    mut reader: R,
    needle: &str,
    bin_only: bool,
    seen: &mut BTreeSet<(String, String)>,
    results: &mut Vec<ContentMatch>,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }

        // Fast pre-filter for `--bin`: skip 95%+ of non-executable lines with zero allocations.
        if bin_only && !is_bin_prefix(trimmed) {
            continue;
        }

        // Split from the right so paths stay intact and the package list is the final token.
        let Some((raw_path, pkg_col)) = rsplit_whitespace_once(trimmed) else {
            continue;
        };
        if raw_path == "FILE" && pkg_col == "LOCATION" {
            continue;
        }

        let rel_path = raw_path.trim_start_matches('/');
        let Some(exact) = match_content_path(rel_path, needle, bin_only) else {
            continue;
        };

        let abs_path = format!("/{rel_path}");
        for item in pkg_col.split(',') {
            let pkg = item.rsplit('/').next().unwrap_or(item).trim();
            if pkg.is_empty() {
                continue;
            }
            if seen.insert((pkg.to_string(), abs_path.clone())) {
                results.push(ContentMatch {
                    package: pkg.to_string(),
                    path: abs_path.clone(),
                    exact,
                });
            }
        }
    }
    Ok(())
}

fn is_bin_prefix(path: &str) -> bool {
    path.starts_with("bin/")
        || path.starts_with("sbin/")
        || path.starts_with("usr/bin/")
        || path.starts_with("usr/sbin/")
        || path.starts_with("usr/games/")
}

fn match_content_path(rel_path: &str, needle: &str, bin_only: bool) -> Option<bool> {
    if bin_only {
        if !is_bin_prefix(rel_path) {
            return None;
        }
        if needle.contains('/') {
            return if rel_path == needle || rel_path.ends_with(&format!("/{needle}")) {
                Some(true)
            } else if rel_path.contains(needle) {
                Some(false)
            } else {
                None
            };
        }
        let base = rel_path.rsplit('/').next()?;
        if base == needle {
            return Some(true);
        }
        // Match Debian alternative variants like `vim.basic`, `vim.tiny`, `nc.openbsd`, `python3.11`.
        if let Some(rest) = base.strip_prefix(needle)
            && rest.starts_with('.')
        {
            return Some(false);
        }
        None
    } else {
        let lower_path = rel_path.to_ascii_lowercase();
        let lower_needle = needle.to_ascii_lowercase();
        if lower_path == lower_needle || lower_path.ends_with(&format!("/{lower_needle}")) {
            Some(true)
        } else if lower_path.contains(&lower_needle) {
            Some(false)
        } else {
            None
        }
    }
}

fn rsplit_whitespace_once(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_end();
    let idx = trimmed.rfind(|c: char| c.is_ascii_whitespace())?;
    let left = trimmed[..idx].trim_end();
    let right = &trimmed[idx + 1..];
    if left.is_empty() || right.is_empty() {
        None
    } else {
        Some((left, right))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_command_lookup_and_bin_sidecar_work() {
        assert_eq!(lookup_well_known_command("ifconfig"), Some("net-tools"));
        assert_eq!(lookup_well_known_command("dig"), Some("dnsutils"));
        assert_eq!(lookup_well_known_command("ss"), Some("iproute2"));
        assert_eq!(lookup_well_known_command("definitely-a-typo"), None);

        let tmp = std::env::temp_dir().join(format!(
            "rustbox-apt-sidecar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let contents = tmp.join("deb.debian.org_debian_dists_bookworm_main_Contents-arm64");
        fs::write(
            &contents,
            "usr/share/doc/foo/README.md misc/foo\nusr/sbin/ifconfig net/net-tools\n",
        )
        .unwrap();

        let sidecar = build_bin_sidecar(&contents).unwrap();
        let text = fs::read_to_string(&sidecar).unwrap();
        assert!(text.contains("usr/sbin/ifconfig net/net-tools"));
        assert!(!text.contains("README.md"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
