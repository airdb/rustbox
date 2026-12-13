//! Pure-Rust `tar`, `gzip`, `gunzip`, and `zcat` applets reusing RustBox's
//! existing `tar`, `flate2`, `lzma-rs`, and `ruzstd` dependencies.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{self as unix_fs, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

// ============================================================================
// tar
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TarMode {
    Create,
    Extract,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TarCompression {
    Auto,
    None,
    Gzip,
    Xz,
    Zstd,
}

struct TarOpts {
    mode: Option<TarMode>,
    file: Option<String>,
    chdir: Option<PathBuf>,
    compression: TarCompression,
    verbose: bool,
    to_stdout: bool,
    keep_old: bool,
    strip_components: usize,
    paths: Vec<String>,
}

pub fn tar_main(args: Vec<OsString>) -> i32 {
    let str_args: Vec<String> = args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    if str_args.is_empty() || str_args.iter().any(|a| a == "--help") {
        print_tar_help();
        return if str_args.is_empty() { 2 } else { 0 };
    }

    let opts = match parse_tar_args(&str_args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("tar: {e}");
            return 2;
        }
    };

    let Some(mode) = opts.mode else {
        eprintln!("tar: must specify one of -c, -x, or -t");
        return 2;
    };

    let res = match mode {
        TarMode::Create => run_tar_create(&opts),
        TarMode::Extract => run_tar_extract(&opts),
        TarMode::List => run_tar_list(&opts),
    };

    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tar: {e}");
            1
        }
    }
}

fn print_tar_help() {
    println!(
        "Usage: tar [OPTION...] [FILE]...\n\
         Create, list, or extract tar archives (gzip, xz, zstd supported).\n\
         \n\
         Modes:\n\
         \x20 -c, --create             Create a new archive\n\
         \x20 -x, --extract            Extract files from an archive\n\
         \x20 -t, --list               List contents of an archive\n\
         \n\
         Options:\n\
         \x20 -f, --file=ARCHIVE       Use archive file (or '-' for stdin/stdout)\n\
         \x20 -C, --directory=DIR      Change to directory DIR\n\
         \x20 -z, --gzip               Filter through gzip\n\
         \x20 -J, --xz                 Filter through xz (extract/list)\n\
         \x20     --zstd               Filter through zstd (extract/list)\n\
         \x20 -a, --auto-compress      Use archive suffix to determine compression\n\
         \x20 -v, --verbose            Verbosely list files processed\n\
         \x20 -O, --to-stdout          Extract files to standard output\n\
         \x20 -k, --keep-old-files     Do not overwrite existing files\n\
         \x20 -p, --preserve-permissions  Preserve permissions (default)\n\
         \x20     --strip-components=N Strip N leading path components on extract"
    );
}

fn parse_tar_args(args: &[String]) -> Result<TarOpts, String> {
    let mut opts = TarOpts {
        mode: None,
        file: None,
        chdir: None,
        compression: TarCompression::Auto,
        verbose: false,
        to_stdout: false,
        keep_old: false,
        strip_components: 0,
        paths: Vec::new(),
    };

    let mut i = 0usize;
    let mut stop_flags = false;

    // Support traditional tar syntax without leading `-`, e.g. `tar xzf archive.tar.gz`.
    if let Some(first) = args.first()
        && !first.starts_with('-')
        && first.chars().all(|c| "cxtfvzJaOkphm".contains(c))
        && first.chars().any(|c| "cxt".contains(c))
    {
        i = 1;
        let mut chars = first.chars().peekable();
        while let Some(c) = chars.next() {
            apply_tar_short_flag(c, &mut chars, args, &mut i, &mut opts)?;
        }
    }

    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if stop_flags || arg == "-" || !arg.starts_with('-') {
            opts.paths.push(arg.clone());
            continue;
        }
        if arg == "--" {
            stop_flags = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            match long {
                "create" => opts.mode = Some(TarMode::Create),
                "extract" | "get" => opts.mode = Some(TarMode::Extract),
                "list" => opts.mode = Some(TarMode::List),
                "gzip" | "gunzip" | "ungzip" => opts.compression = TarCompression::Gzip,
                "xz" => opts.compression = TarCompression::Xz,
                "zstd" => opts.compression = TarCompression::Zstd,
                "auto-compress" => opts.compression = TarCompression::Auto,
                "verbose" => opts.verbose = true,
                "to-stdout" => opts.to_stdout = true,
                "keep-old-files" => opts.keep_old = true,
                "preserve-permissions" | "same-permissions" | "no-same-owner" | "no-same-permissions" => {}
                "file" => {
                    let val = args.get(i).ok_or("option '--file' requires an argument")?;
                    i += 1;
                    opts.file = Some(val.clone());
                }
                "directory" => {
                    let val = args.get(i).ok_or("option '--directory' requires an argument")?;
                    i += 1;
                    opts.chdir = Some(PathBuf::from(val));
                }
                "strip-components" => {
                    let val = args
                        .get(i)
                        .ok_or("option '--strip-components' requires an argument")?;
                    i += 1;
                    opts.strip_components = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --strip-components value '{val}'"))?;
                }
                _ if long.starts_with("file=") => {
                    opts.file = Some(long["file=".len()..].to_string());
                }
                _ if long.starts_with("directory=") => {
                    opts.chdir = Some(PathBuf::from(&long["directory=".len()..]));
                }
                _ if long.starts_with("strip-components=") => {
                    let val = &long["strip-components=".len()..];
                    opts.strip_components = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --strip-components value '{val}'"))?;
                }
                _ => return Err(format!("unrecognized option '--{long}'")),
            }
            continue;
        }

        let short = &arg[1..];
        let mut chars = short.chars().peekable();
        while let Some(c) = chars.next() {
            apply_tar_short_flag(c, &mut chars, args, &mut i, &mut opts)?;
        }
    }

    Ok(opts)
}

fn apply_tar_short_flag(
    c: char,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    args: &[String],
    i: &mut usize,
    opts: &mut TarOpts,
) -> Result<(), String> {
    match c {
        'c' => opts.mode = Some(TarMode::Create),
        'x' => opts.mode = Some(TarMode::Extract),
        't' => opts.mode = Some(TarMode::List),
        'z' => opts.compression = TarCompression::Gzip,
        'J' => opts.compression = TarCompression::Xz,
        'a' => opts.compression = TarCompression::Auto,
        'v' => opts.verbose = true,
        'O' => opts.to_stdout = true,
        'k' => opts.keep_old = true,
        'p' | 'm' | 'o' | 'h' => {}
        'f' => {
            let rest: String = chars.collect();
            if !rest.is_empty() {
                opts.file = Some(rest);
            } else {
                let val = args.get(*i).ok_or("option '-f' requires an argument")?;
                *i += 1;
                opts.file = Some(val.clone());
            }
        }
        'C' => {
            let rest: String = chars.collect();
            if !rest.is_empty() {
                opts.chdir = Some(PathBuf::from(rest));
            } else {
                let val = args.get(*i).ok_or("option '-C' requires an argument")?;
                *i += 1;
                opts.chdir = Some(PathBuf::from(val));
            }
        }
        other => return Err(format!("invalid option '-{other}'")),
    }
    Ok(())
}

fn infer_create_compression(opts: &TarOpts) -> TarCompression {
    match opts.compression {
        TarCompression::Auto => match opts.file.as_deref() {
            Some(f) if f.ends_with(".gz") || f.ends_with(".tgz") => TarCompression::Gzip,
            _ => TarCompression::None,
        },
        explicit => explicit,
    }
}

fn run_tar_create(opts: &TarOpts) -> io::Result<()> {
    if opts.paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cowardly refusing to create an empty archive",
        ));
    }

    let comp = infer_create_compression(opts);
    if matches!(comp, TarCompression::Xz | TarCompression::Zstd) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "creating .xz/.zst archives is not supported; use -z (.tar.gz) or uncompressed .tar",
        ));
    }

    let out: Box<dyn Write> = match opts.file.as_deref() {
        None | Some("-") => Box::new(BufWriter::with_capacity(64 * 1024, io::stdout())),
        Some(path) => Box::new(BufWriter::with_capacity(64 * 1024, File::create(path)?)),
    };

    match comp {
        TarCompression::Gzip => {
            let enc = GzEncoder::new(out, Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder.follow_symlinks(false);
            append_tar_inputs(&mut builder, opts)?;
            let enc = builder.into_inner()?;
            let mut inner = enc.finish()?;
            inner.flush()?;
        }
        _ => {
            let mut builder = tar::Builder::new(out);
            builder.follow_symlinks(false);
            append_tar_inputs(&mut builder, opts)?;
            let mut inner = builder.into_inner()?;
            inner.flush()?;
        }
    }
    Ok(())
}

fn append_tar_inputs<W: Write>(builder: &mut tar::Builder<W>, opts: &TarOpts) -> io::Result<()> {
    let base_dir = opts.chdir.as_deref();
    for raw in &opts.paths {
        let fs_path = match base_dir {
            Some(dir) if !Path::new(raw).is_absolute() => dir.join(raw),
            _ => PathBuf::from(raw),
        };
        let archive_name = sanitize_archive_member_name(raw);
        append_path_recursive(builder, &fs_path, &archive_name, opts.verbose)?;
    }
    Ok(())
}

fn sanitize_archive_member_name(raw: &str) -> PathBuf {
    let trimmed = raw.trim_start_matches('/').trim_start_matches("./");
    if trimmed.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(trimmed)
    }
}

fn append_path_recursive<W: Write>(
    builder: &mut tar::Builder<W>,
    fs_path: &Path,
    archive_path: &Path,
    verbose: bool,
) -> io::Result<()> {
    let meta = fs::symlink_metadata(fs_path)?;
    if meta.file_type().is_dir() {
        if archive_path != Path::new(".") {
            if verbose {
                eprintln!("{}/", archive_path.display());
            }
            builder.append_dir(archive_path, fs_path)?;
        }
        let mut entries: Vec<_> = fs::read_dir(fs_path)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child_fs = entry.path();
            let child_arch = if archive_path == Path::new(".") {
                PathBuf::from(entry.file_name())
            } else {
                archive_path.join(entry.file_name())
            };
            append_path_recursive(builder, &child_fs, &child_arch, verbose)?;
        }
    } else {
        if verbose {
            eprintln!("{}", archive_path.display());
        }
        builder.append_path_with_name(fs_path, archive_path)?;
    }
    Ok(())
}

fn open_tar_input(opts: &TarOpts) -> io::Result<(BufReader<Box<dyn Read>>, TarCompression)> {
    let raw: Box<dyn Read> = match opts.file.as_deref() {
        None | Some("-") => Box::new(io::stdin()),
        Some(path) => Box::new(File::open(path)?),
    };
    let mut reader = BufReader::with_capacity(64 * 1024, raw);
    let comp = match opts.compression {
        TarCompression::Auto => detect_compression_magic(reader.fill_buf()?),
        explicit => explicit,
    };
    Ok((reader, comp))
}

fn detect_compression_magic(buf: &[u8]) -> TarCompression {
    if buf.len() >= 2 && buf[0] == 0x1f && buf[1] == 0x8b {
        TarCompression::Gzip
    } else if buf.len() >= 6 && buf[..6] == [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00] {
        TarCompression::Xz
    } else if buf.len() >= 4 && buf[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        TarCompression::Zstd
    } else {
        TarCompression::None
    }
}

fn with_decompressed_tar<F>(opts: &TarOpts, mut func: F) -> io::Result<()>
where
    F: FnMut(&mut tar::Archive<&mut dyn Read>) -> io::Result<()>,
{
    let (mut reader, comp) = open_tar_input(opts)?;
    match comp {
        TarCompression::Gzip => {
            let mut dec = GzDecoder::new(reader);
            let dyn_r: &mut dyn Read = &mut dec;
            let mut ar = tar::Archive::new(dyn_r);
            func(&mut ar)
        }
        TarCompression::Zstd => {
            let mut dec = ruzstd::decoding::StreamingDecoder::new(reader).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("zstd decode error: {e}"))
            })?;
            let dyn_r: &mut dyn Read = &mut dec;
            let mut ar = tar::Archive::new(dyn_r);
            func(&mut ar)
        }
        TarCompression::Xz => {
            struct TempFileGuard(PathBuf);
            impl Drop for TempFileGuard {
                fn drop(&mut self) {
                    let _ = fs::remove_file(&self.0);
                }
            }

            // Stream-decompress xz to a temp file on disk to keep peak RAM tiny.
            let tmp_guard = TempFileGuard(std::env::temp_dir().join(format!(
                "rustbox-tar-xz-{}-{}.tar",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            )));
            {
                let mut tmp_out =
                    BufWriter::with_capacity(64 * 1024, File::create(&tmp_guard.0)?);
                lzma_rs::xz_decompress(&mut reader, &mut tmp_out).map_err(|e| {
                    io::Error::new(io::ErrorKind::InvalidData, format!("xz decode error: {e}"))
                })?;
                tmp_out.flush()?;
            }
            let mut f = BufReader::with_capacity(64 * 1024, File::open(&tmp_guard.0)?);
            let dyn_r: &mut dyn Read = &mut f;
            let mut ar = tar::Archive::new(dyn_r);
            func(&mut ar)
        }
        TarCompression::None | TarCompression::Auto => {
            let dyn_r: &mut dyn Read = &mut reader;
            let mut ar = tar::Archive::new(dyn_r);
            func(&mut ar)
        }
    }
}

fn entry_matches_filters(rel: &Path, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let rel_str = rel.to_string_lossy();
    filters.iter().any(|f| {
        let f_clean = f.trim_start_matches("./").trim_end_matches('/');
        rel_str == f_clean || rel_str.starts_with(&format!("{f_clean}/"))
    })
}

fn run_tar_list(opts: &TarOpts) -> io::Result<()> {
    with_decompressed_tar(opts, |archive| {
        let stdout = io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        for entry_res in archive.entries()? {
            let entry = entry_res?;
            let path = entry.path()?.into_owned();
            if !entry_matches_filters(&path, &opts.paths) {
                continue;
            }
            if opts.verbose {
                let mode = entry.header().mode().unwrap_or(0);
                let size = entry.header().size().unwrap_or(0);
                let kind = match entry.header().entry_type() {
                    tar::EntryType::Directory => 'd',
                    tar::EntryType::Symlink => 'l',
                    tar::EntryType::Link => 'h',
                    _ => '-',
                };
                writeln!(out, "{kind}{mode:04o} {size:>10} {}", path.display())?;
            } else {
                writeln!(out, "{}", path.display())?;
            }
        }
        out.flush()
    })
}

fn normalize_extract_path(raw: &Path, strip: usize) -> Option<PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in raw.components() {
        match comp {
            Component::Normal(p) => parts.push(p),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                // Reject path traversal escaping the target directory.
                parts.pop()?;
            }
        }
    }
    if parts.len() <= strip {
        return None;
    }
    let mut out = PathBuf::new();
    for p in &parts[strip..] {
        out.push(p);
    }
    Some(out)
}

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

fn path_stays_within_root(canon_root: &Path, path: &Path) -> bool {
    if !parent_stays_within_root(canon_root, path) {
        return false;
    }
    match fs::canonicalize(path) {
        Ok(canon_path) => canon_path.starts_with(canon_root),
        Err(_) => true,
    }
}

fn run_tar_extract(opts: &TarOpts) -> io::Result<()> {
    let target_root = opts
        .chdir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    if !opts.to_stdout {
        fs::create_dir_all(&target_root)?;
    }
    let canon_root = fs::canonicalize(&target_root).unwrap_or_else(|_| target_root.clone());

    with_decompressed_tar(opts, |archive| {
        for entry_res in archive.entries()? {
            let mut entry = entry_res?;
            let raw_path = entry.path()?.into_owned();
            if !entry_matches_filters(&raw_path, &opts.paths) {
                continue;
            }
            let Some(rel_path) = normalize_extract_path(&raw_path, opts.strip_components) else {
                continue;
            };

            if opts.verbose {
                println!("{}", rel_path.display());
            }

            if opts.to_stdout {
                if entry.header().entry_type().is_file() {
                    let mut stdout = io::stdout().lock();
                    io::copy(&mut entry, &mut stdout)?;
                }
                continue;
            }

            let dest = target_root.join(&rel_path);
            if !parent_stays_within_root(&canon_root, &dest) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to extract '{}' outside target directory via symlink",
                        rel_path.display()
                    ),
                ));
            }
            let entry_type = entry.header().entry_type();
            let mode = entry.header().mode().ok();

            if entry_type.is_dir() {
                fs::create_dir_all(&dest)?;
                if let Some(m) = mode {
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(m & 0o7777));
                }
                continue;
            }

            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }

            if opts.keep_old && fs::symlink_metadata(&dest).is_ok() {
                continue;
            }

            if entry_type.is_symlink() {
                if let Some(link_target) = entry.link_name()? {
                    let _ = fs::remove_file(&dest);
                    unix_fs::symlink(link_target.as_ref(), &dest)?;
                }
            } else if entry_type.is_hard_link() {
                if let Some(link_target) = entry.link_name()?
                    && let Some(link_rel) = normalize_extract_path(&link_target, opts.strip_components)
                {
                    let src = target_root.join(&link_rel);
                    if !path_stays_within_root(&canon_root, &src) {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "refusing to hardlink '{}' from outside target directory via symlink",
                                link_rel.display()
                            ),
                        ));
                    }
                    let _ = fs::remove_file(&dest);
                    fs::hard_link(&src, &dest)?;
                }
            } else if entry_type.is_file() {
                if fs::symlink_metadata(&dest).is_ok() {
                    let _ = fs::remove_file(&dest);
                }
                let mut out = BufWriter::with_capacity(64 * 1024, File::create(&dest)?);
                io::copy(&mut entry, &mut out)?;
                out.flush()?;
                if let Some(m) = mode {
                    let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(m & 0o7777));
                }
            }
        }
        Ok(())
    })
}

// ============================================================================
// gzip / gunzip / zcat
// ============================================================================

pub fn gzip_main(args: Vec<OsString>) -> i32 {
    run_gzip_like(&args, false, false)
}

pub fn gunzip_main(args: Vec<OsString>) -> i32 {
    run_gzip_like(&args, true, false)
}

pub fn zcat_main(args: Vec<OsString>) -> i32 {
    run_gzip_like(&args, true, true)
}

fn run_gzip_like(args: &[OsString], default_decompress: bool, default_stdout: bool) -> i32 {
    let prog = args
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "gzip".to_string());
    let mut decompress = default_decompress;
    let mut to_stdout = default_stdout;
    let mut keep = default_stdout;
    let mut force = false;
    let mut test_only = false;
    let mut level = Compression::default();
    let mut files: Vec<String> = Vec::new();
    let mut stop_flags = false;

    for raw in args.iter().skip(1) {
        let arg = raw.to_string_lossy();
        if stop_flags || arg == "-" || !arg.starts_with('-') {
            files.push(arg.into_owned());
            continue;
        }
        if arg == "--" {
            stop_flags = true;
            continue;
        }
        match arg.as_ref() {
            "-h" | "--help" => {
                println!(
                    "Usage: {prog} [-dcfkt1-9] [FILE...]\n\
                     Compress or decompress gzip files/streams."
                );
                return 0;
            }
            "--decompress" | "--uncompress" => decompress = true,
            "--stdout" | "--to-stdout" => {
                to_stdout = true;
                keep = true;
            }
            "--keep" => keep = true,
            "--force" => force = true,
            "--test" => {
                decompress = true;
                test_only = true;
            }
            "--fast" => level = Compression::fast(),
            "--best" => level = Compression::best(),
            "--quiet" | "--verbose" | "--no-name" | "--name" => {}
            short if !short.starts_with("--") => {
                for c in short[1..].chars() {
                    match c {
                        'd' => decompress = true,
                        'c' => {
                            to_stdout = true;
                            keep = true;
                        }
                        'k' => keep = true,
                        'f' => force = true,
                        't' => {
                            decompress = true;
                            test_only = true;
                        }
                        '1'..='9' => level = Compression::new(c as u32 - '0' as u32),
                        'q' | 'v' | 'n' | 'N' => {}
                        other => {
                            eprintln!("{prog}: invalid option '-{other}'");
                            return 1;
                        }
                    }
                }
            }
            other => {
                eprintln!("{prog}: unrecognized option '{other}'");
                return 1;
            }
        }
    }

    if files.is_empty() {
        files.push("-".to_string());
    }

    let mut exit_code = 0;
    for path in &files {
        let res = if path == "-" {
            gzip_stream_stdio(decompress, test_only, level)
        } else if decompress {
            gzip_decompress_file(Path::new(path), to_stdout, keep, force, test_only)
        } else {
            gzip_compress_file(Path::new(path), to_stdout, keep, force, level)
        };
        if let Err(e) = res {
            eprintln!("{prog}: {path}: {e}");
            exit_code = 1;
        }
    }
    exit_code
}

fn gzip_stream_stdio(decompress: bool, test_only: bool, level: Compression) -> io::Result<()> {
    let stdin = io::stdin();
    let mut reader = BufReader::with_capacity(64 * 1024, stdin.lock());
    if decompress {
        let mut dec = GzDecoder::new(reader);
        if test_only {
            io::copy(&mut dec, &mut io::sink())?;
        } else {
            let stdout = io::stdout();
            let mut out = BufWriter::with_capacity(64 * 1024, stdout.lock());
            io::copy(&mut dec, &mut out)?;
            out.flush()?;
        }
    } else {
        let stdout = io::stdout();
        let mut enc = GzEncoder::new(BufWriter::with_capacity(64 * 1024, stdout.lock()), level);
        io::copy(&mut reader, &mut enc)?;
        let mut inner = enc.finish()?;
        inner.flush()?;
    }
    Ok(())
}

fn gzip_compress_file(
    src: &Path,
    to_stdout: bool,
    keep: bool,
    force: bool,
    level: Compression,
) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(src)?);
    if to_stdout {
        let stdout = io::stdout();
        let mut enc = GzEncoder::new(BufWriter::with_capacity(64 * 1024, stdout.lock()), level);
        io::copy(&mut reader, &mut enc)?;
        let mut inner = enc.finish()?;
        inner.flush()?;
        return Ok(());
    }

    let dst = PathBuf::from(format!("{}.gz", src.display()));
    if dst.exists() && !force {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("'{}' already exists (use -f to overwrite)", dst.display()),
        ));
    }
    let out_file = File::create(&dst)?;
    let mut enc = GzEncoder::new(BufWriter::with_capacity(64 * 1024, out_file), level);
    io::copy(&mut reader, &mut enc)?;
    let mut inner = enc.finish()?;
    inner.flush()?;
    drop(inner);
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(&dst, meta.permissions());
    }
    if !keep {
        fs::remove_file(src)?;
    }
    Ok(())
}

fn gzip_decompress_file(
    src: &Path,
    to_stdout: bool,
    keep: bool,
    force: bool,
    test_only: bool,
) -> io::Result<()> {
    let reader = BufReader::with_capacity(64 * 1024, File::open(src)?);
    let mut dec = GzDecoder::new(reader);

    if test_only {
        io::copy(&mut dec, &mut io::sink())?;
        return Ok(());
    }
    if to_stdout {
        let stdout = io::stdout();
        let mut out = BufWriter::with_capacity(64 * 1024, stdout.lock());
        io::copy(&mut dec, &mut out)?;
        out.flush()?;
        return Ok(());
    }

    let src_str = src.to_string_lossy();
    let dst = if let Some(base) = src_str.strip_suffix(".gz") {
        PathBuf::from(base)
    } else if let Some(base) = src_str.strip_suffix(".tgz") {
        PathBuf::from(format!("{base}.tar"))
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unknown suffix -- ignored (expected .gz or .tgz)",
        ));
    };

    if dst.exists() && !force {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("'{}' already exists (use -f to overwrite)", dst.display()),
        ));
    }

    let mut out = BufWriter::with_capacity(64 * 1024, File::create(&dst)?);
    io::copy(&mut dec, &mut out)?;
    out.flush()?;
    drop(out);
    if !keep {
        fs::remove_file(src)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustbox-archive-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn tar_create_list_extract_roundtrip_with_gzip_and_strip() {
        let tmp = temp_dir("tar");
        let src = tmp.join("src/pkg");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("hello.txt"), "hello tar\n").unwrap();
        let archive = tmp.join("out.tar.gz");

        assert_eq!(
            tar_main(os(&[
                "tar",
                "-czf",
                archive.to_str().unwrap(),
                "-C",
                tmp.join("src").to_str().unwrap(),
                "pkg"
            ])),
            0
        );
        assert!(archive.is_file());
        assert_eq!(tar_main(os(&["tar", "-tf", archive.to_str().unwrap()])), 0);

        let dst = tmp.join("dst");
        assert_eq!(
            tar_main(os(&[
                "tar",
                "-xf",
                archive.to_str().unwrap(),
                "-C",
                dst.to_str().unwrap(),
                "--strip-components=1"
            ])),
            0
        );
        assert_eq!(
            fs::read_to_string(dst.join("hello.txt")).unwrap(),
            "hello tar\n"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn gzip_and_gunzip_roundtrip() {
        let tmp = temp_dir("gzip");
        let f = tmp.join("sample.txt");
        fs::write(&f, "rustbox gzip roundtrip!\n").unwrap();

        assert_eq!(gzip_main(os(&["gzip", "-k", f.to_str().unwrap()])), 0);
        let gz = tmp.join("sample.txt.gz");
        assert!(gz.is_file());
        fs::remove_file(&f).unwrap();

        assert_eq!(gunzip_main(os(&["gunzip", gz.to_str().unwrap()])), 0);
        assert_eq!(fs::read_to_string(&f).unwrap(), "rustbox gzip roundtrip!\n");
        assert!(!gz.exists());

        let _ = fs::remove_dir_all(&tmp);
    }
}
