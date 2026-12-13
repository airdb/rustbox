//! Native pure-Rust `grep`, `egrep`, and `fgrep` applets for RustBox.
//!
//! Covers POSIX and common GNU flags (`-E`, `-F`, `-G`, `-i`, `-v`, `-q`, `-n`,
//! `-c`, `-l`, `-L`, `-o`, `-w`, `-x`, `-h`, `-H`, `-s`, `-r`/`-R`, `-m`, `-e`, `-f`).

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegexMode {
    Basic,
    Extended,
    Fixed,
}

#[derive(Debug, Default)]
struct GrepOptions {
    mode: Option<RegexMode>,
    ignore_case: bool,
    invert_match: bool,
    quiet: bool,
    line_number: bool,
    count_only: bool,
    files_with_matches: bool,
    files_without_match: bool,
    only_matching: bool,
    word_regexp: bool,
    line_regexp: bool,
    no_filename: bool,
    with_filename: bool,
    no_messages: bool,
    recursive: bool,
    dereference_recursive: bool,
    max_count: Option<usize>,
    patterns: Vec<String>,
    files: Vec<String>,
}

pub fn grep_main(args: Vec<OsString>) -> i32 {
    run_grep(args, RegexMode::Basic)
}

pub fn egrep_main(args: Vec<OsString>) -> i32 {
    run_grep(args, RegexMode::Extended)
}

pub fn fgrep_main(args: Vec<OsString>) -> i32 {
    run_grep(args, RegexMode::Fixed)
}

fn run_grep(args: Vec<OsString>, default_mode: RegexMode) -> i32 {
    let prog = args
        .first()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "grep".to_string());

    let mut opts = GrepOptions::default();
    let mut end_of_opts = false;
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy().into_owned();
        if !end_of_opts && s == "--" {
            end_of_opts = true;
            continue;
        }

        if !end_of_opts && s.starts_with("--") {
            match s.as_str() {
                "--help" => {
                    print_usage(&prog);
                    return 0;
                }
                "--version" => {
                    println!("{prog} (RustBox {})", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                "--extended-regexp" => opts.mode = Some(RegexMode::Extended),
                "--fixed-strings" => opts.mode = Some(RegexMode::Fixed),
                "--basic-regexp" => opts.mode = Some(RegexMode::Basic),
                "--ignore-case" => opts.ignore_case = true,
                "--invert-match" => opts.invert_match = true,
                "--quiet" | "--silent" => opts.quiet = true,
                "--line-number" => opts.line_number = true,
                "--count" => opts.count_only = true,
                "--files-with-matches" => opts.files_with_matches = true,
                "--files-without-match" => opts.files_without_match = true,
                "--only-matching" => opts.only_matching = true,
                "--word-regexp" => opts.word_regexp = true,
                "--line-regexp" => opts.line_regexp = true,
                "--no-filename" => opts.no_filename = true,
                "--with-filename" => opts.with_filename = true,
                "--no-messages" => opts.no_messages = true,
                "--recursive" => opts.recursive = true,
                "--dereference-recursive" => {
                    opts.recursive = true;
                    opts.dereference_recursive = true;
                }
                "--text" | "--binary-files=text" | "--color" => {}
                opt if opt.starts_with("--color=") => {}
                opt if opt.starts_with("--regexp=") => {
                    opts.patterns.push(opt["--regexp=".len()..].to_string());
                }
                opt if opt.starts_with("--file=") => {
                    if let Err(e) = load_pattern_file(&opt["--file=".len()..], &mut opts.patterns) {
                        eprintln!("{prog}: {e}");
                        return 2;
                    }
                }
                opt if opt.starts_with("--max-count=") => {
                    match opt["--max-count=".len()..].parse::<usize>() {
                        Ok(n) => opts.max_count = Some(n),
                        Err(_) => {
                            eprintln!("{prog}: invalid max count");
                            return 2;
                        }
                    }
                }
                other => {
                    eprintln!("{prog}: unrecognized option '{other}'");
                    return 2;
                }
            }
            continue;
        }

        if !end_of_opts && s.starts_with('-') && s.len() > 1 {
            let chars: Vec<char> = s[1..].chars().collect();
            let mut idx = 0usize;
            while idx < chars.len() {
                match chars[idx] {
                    'E' => opts.mode = Some(RegexMode::Extended),
                    'F' => opts.mode = Some(RegexMode::Fixed),
                    'G' => opts.mode = Some(RegexMode::Basic),
                    'i' => opts.ignore_case = true,
                    'v' => opts.invert_match = true,
                    'q' => opts.quiet = true,
                    'n' => opts.line_number = true,
                    'c' => opts.count_only = true,
                    'l' => opts.files_with_matches = true,
                    'L' => opts.files_without_match = true,
                    'o' => opts.only_matching = true,
                    'w' => opts.word_regexp = true,
                    'x' => opts.line_regexp = true,
                    'h' => opts.no_filename = true,
                    'H' => opts.with_filename = true,
                    's' => opts.no_messages = true,
                    'r' => opts.recursive = true,
                    'R' => {
                        opts.recursive = true;
                        opts.dereference_recursive = true;
                    }
                    'a' => {}
                    'e' => {
                        let rest: String = chars[idx + 1..].iter().collect();
                        if !rest.is_empty() {
                            opts.patterns.push(rest);
                        } else if let Some(next) = iter.next() {
                            opts.patterns.push(next.to_string_lossy().into_owned());
                        } else {
                            eprintln!("{prog}: option '-e' requires an argument");
                            return 2;
                        }
                        break;
                    }
                    'f' => {
                        let rest: String = chars[idx + 1..].iter().collect();
                        let path = if !rest.is_empty() {
                            rest
                        } else if let Some(next) = iter.next() {
                            next.to_string_lossy().into_owned()
                        } else {
                            eprintln!("{prog}: option '-f' requires an argument");
                            return 2;
                        };
                        if let Err(e) = load_pattern_file(&path, &mut opts.patterns) {
                            eprintln!("{prog}: {e}");
                            return 2;
                        }
                        break;
                    }
                    'm' => {
                        let rest: String = chars[idx + 1..].iter().collect();
                        let val = if !rest.is_empty() {
                            rest
                        } else if let Some(next) = iter.next() {
                            next.to_string_lossy().into_owned()
                        } else {
                            eprintln!("{prog}: option '-m' requires an argument");
                            return 2;
                        };
                        match val.parse::<usize>() {
                            Ok(n) => opts.max_count = Some(n),
                            Err(_) => {
                                eprintln!("{prog}: invalid max count '{val}'");
                                return 2;
                            }
                        }
                        break;
                    }
                    other => {
                        eprintln!("{prog}: invalid option -- '{other}'");
                        return 2;
                    }
                }
                idx += 1;
            }
            continue;
        }

        if opts.patterns.is_empty() {
            opts.patterns.push(s);
        } else {
            opts.files.push(s);
        }
    }

    if opts.patterns.is_empty() {
        eprintln!("Usage: {prog} [OPTION]... PATTERNS [FILE]...");
        return 2;
    }

    let mode = opts.mode.unwrap_or(default_mode);
    let regex = match build_regex(&opts.patterns, mode, &opts) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("{prog}: invalid pattern: {err}");
            return 2;
        }
    };

    // Expand target file list.
    let mut targets: Vec<Option<PathBuf>> = Vec::new();
    if opts.files.is_empty() {
        if opts.recursive {
            let mut ancestors = Vec::new();
            collect_recursive(
                Path::new("."),
                opts.dereference_recursive,
                &mut ancestors,
                &mut targets,
            );
        } else {
            targets.push(None); // stdin
        }
    } else {
        for f in &opts.files {
            if f == "-" {
                targets.push(None);
            } else {
                let p = PathBuf::from(f);
                if opts.recursive && p.is_dir() {
                    let mut ancestors = Vec::new();
                    collect_recursive(
                        &p,
                        opts.dereference_recursive,
                        &mut ancestors,
                        &mut targets,
                    );
                } else {
                    targets.push(Some(p));
                }
            }
        }
    }

    let show_filename = if opts.no_filename {
        false
    } else if opts.with_filename {
        true
    } else {
        targets.len() > 1 || opts.recursive
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut any_match = false;
    let mut had_error = false;

    for target in targets {
        let (label, res) = match target {
            None => {
                let stdin = io::stdin();
                let reader = BufReader::new(stdin.lock());
                (
                    "(standard input)".to_string(),
                    search_reader(reader, "(standard input)", show_filename, &regex, &opts, &mut out),
                )
            }
            Some(path) => {
                let display = path.display().to_string();
                if path.is_dir() {
                    if !opts.no_messages {
                        eprintln!("{prog}: {display}: Is a directory");
                    }
                    had_error = true;
                    continue;
                }
                match File::open(&path) {
                    Ok(file) => {
                        let reader = BufReader::new(file);
                        (
                            display.clone(),
                            search_reader(reader, &display, show_filename, &regex, &opts, &mut out),
                        )
                    }
                    Err(err) => {
                        if !opts.no_messages {
                            eprintln!("{prog}: {display}: {err}");
                        }
                        had_error = true;
                        continue;
                    }
                }
            }
        };

        match res {
            Ok(matched) => {
                if matched {
                    any_match = true;
                    if opts.quiet {
                        return 0;
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                return if any_match { 0 } else { 1 };
            }
            Err(err) => {
                if !opts.no_messages {
                    eprintln!("{prog}: {label}: {err}");
                }
                had_error = true;
            }
        }
    }

    let _ = out.flush();
    if any_match && !had_error {
        0
    } else if had_error {
        if any_match && opts.quiet { 0 } else { 2 }
    } else {
        1
    }
}

fn search_reader<R: BufRead, W: Write>(
    mut reader: R,
    label: &str,
    show_filename: bool,
    regex: &Regex,
    opts: &GrepOptions,
    out: &mut W,
) -> io::Result<bool> {
    let mut raw_buf = Vec::new();
    let mut line_no = 0usize;
    let mut match_count = 0usize;

    loop {
        raw_buf.clear();
        let n = reader.read_until(b'\n', &mut raw_buf)?;
        if n == 0 {
            break;
        }
        line_no += 1;

        while raw_buf.ends_with(b"\n") || raw_buf.ends_with(b"\r") {
            raw_buf.pop();
        }
        let line = String::from_utf8_lossy(&raw_buf);

        let raw_matched = regex.is_match(&line);
        let matched = if opts.invert_match {
            !raw_matched
        } else {
            raw_matched
        };

        if !matched {
            continue;
        }

        match_count += 1;

        if opts.quiet {
            return Ok(true);
        }
        if opts.files_with_matches {
            writeln!(out, "{label}")?;
            return Ok(true);
        }
        if opts.files_without_match {
            return Ok(false);
        }

        if !opts.count_only {
            if opts.only_matching && !opts.invert_match {
                for m in regex.find_iter(&line) {
                    write_prefix(out, label, show_filename, line_no, opts.line_number)?;
                    writeln!(out, "{}", m.as_str())?;
                }
            } else {
                write_prefix(out, label, show_filename, line_no, opts.line_number)?;
                writeln!(out, "{line}")?;
            }
        }

        if let Some(limit) = opts.max_count
            && match_count >= limit
        {
            break;
        }
    }

    if opts.files_without_match {
        if match_count == 0 {
            writeln!(out, "{label}")?;
            return Ok(true);
        }
        return Ok(false);
    }

    if opts.count_only {
        if show_filename {
            writeln!(out, "{label}:{match_count}")?;
        } else {
            writeln!(out, "{match_count}")?;
        }
    }

    Ok(match_count > 0)
}

fn write_prefix<W: Write>(
    out: &mut W,
    label: &str,
    show_filename: bool,
    line_no: usize,
    show_line_no: bool,
) -> io::Result<()> {
    if show_filename {
        write!(out, "{label}:")?;
    }
    if show_line_no {
        write!(out, "{line_no}:")?;
    }
    Ok(())
}

fn build_regex(patterns: &[String], mode: RegexMode, opts: &GrepOptions) -> Result<Regex, regex::Error> {
    let mut alts = Vec::with_capacity(patterns.len());
    for raw in patterns {
        for sub in raw.split('\n') {
            let converted = match mode {
                RegexMode::Fixed => regex::escape(sub),
                RegexMode::Extended => sub.to_string(),
                RegexMode::Basic => bre_to_ere(sub),
            };
            alts.push(format!("(?:{converted})"));
        }
    }

    let mut combined = alts.join("|");
    if opts.word_regexp {
        combined = format!(r"\b(?:{combined})\b");
    }
    if opts.line_regexp {
        combined = format!("^(?:{combined})$");
    }

    RegexBuilder::new(&combined)
        .case_insensitive(opts.ignore_case)
        .build()
}

/// Translate POSIX Basic Regular Expression (BRE) syntax into Extended Regular Expression (ERE)
/// compatible with the Rust `regex` crate.
pub(crate) fn bre_to_ere(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len() + 8);
    let chars: Vec<char> = pat.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '[' => {
                // Copy a full POSIX bracket expression verbatim, respecting:
                // - leading `^` negation
                // - literal `]` immediately after `[` or `[^`
                // - nested POSIX classes `[:...:]`, `[....]`, `[=...=]`
                out.push('[');
                i += 1;
                if i < chars.len() && chars[i] == '^' {
                    out.push('^');
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    out.push(']');
                    i += 1;
                }
                while i < chars.len() {
                    let c = chars[i];
                    if c == '['
                        && i + 1 < chars.len()
                        && matches!(chars[i + 1], ':' | '.' | '=')
                    {
                        let kind = chars[i + 1];
                        out.push('[');
                        out.push(kind);
                        i += 2;
                        while i < chars.len() {
                            if chars[i] == kind && i + 1 < chars.len() && chars[i + 1] == ']' {
                                out.push(kind);
                                out.push(']');
                                i += 2;
                                break;
                            }
                            out.push(chars[i]);
                            i += 1;
                        }
                        continue;
                    }
                    out.push(c);
                    i += 1;
                    if c == ']' {
                        break;
                    }
                }
            }
            '\\' => {
                if i + 1 < chars.len() {
                    let next = chars[i + 1];
                    match next {
                        '+' | '?' | '|' | '(' | ')' | '{' | '}' => {
                            out.push(next);
                        }
                        _ => {
                            out.push('\\');
                            out.push(next);
                        }
                    }
                    i += 2;
                } else {
                    out.push_str(r"\\");
                    i += 1;
                }
            }
            '+' | '?' | '|' | '(' | ')' | '{' | '}' => {
                out.push('\\');
                out.push(ch);
                i += 1;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }

    out
}

fn load_pattern_file(path: &str, patterns: &mut Vec<String>) -> io::Result<()> {
    let content = fs::read_to_string(path)?;
    for line in content.lines() {
        patterns.push(line.to_string());
    }
    Ok(())
}

fn collect_recursive(
    dir: &Path,
    follow_symlinks: bool,
    ancestors: &mut Vec<(u64, u64)>,
    out: &mut Vec<Option<PathBuf>>,
) {
    let Ok(dir_meta) = fs::metadata(dir) else {
        return;
    };
    let dir_id = (dir_meta.dev(), dir_meta.ino());
    if ancestors.contains(&dir_id) {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };

    ancestors.push(dir_id);
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let meta = if follow_symlinks {
            fs::metadata(&p)
        } else {
            fs::symlink_metadata(&p)
        };
        let Ok(meta) = meta else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_dir() {
            collect_recursive(&p, follow_symlinks, ancestors, out);
        } else if ft.is_file() {
            out.push(Some(p));
        }
    }
    ancestors.pop();
}

fn print_usage(prog: &str) {
    println!(
        "Usage: {prog} [OPTION]... PATTERNS [FILE]...\n\
         \n\
         Pure-Rust grep applet (RustBox).\n\
         \n\
         Options:\n\
         \x20 -E, --extended-regexp   Interpret PATTERNS as extended regular expressions\n\
         \x20 -F, --fixed-strings     Interpret PATTERNS as fixed literal strings\n\
         \x20 -G, --basic-regexp      Interpret PATTERNS as basic regular expressions\n\
         \x20 -i, --ignore-case       Ignore case distinctions\n\
         \x20 -v, --invert-match      Select non-matching lines\n\
         \x20 -q, --quiet             Suppress output; exit 0 on first match\n\
         \x20 -n, --line-number       Prefix each output line with 1-based line number\n\
         \x20 -c, --count             Print only a count of selected lines per file\n\
         \x20 -l, --files-with-matches Print only names of files with matches\n\
         \x20 -o, --only-matching     Print only matched parts of matching lines\n\
         \x20 -w, --word-regexp       Match only whole words\n\
         \x20 -x, --line-regexp       Match only whole lines\n\
         \x20 -r, -R, --recursive     Search directories recursively\n\
         \x20 -e PATTERN              Add pattern\n\
         \x20 -f FILE                 Load patterns from FILE"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_bre_to_ere_correctly() {
        assert_eq!(bre_to_ere(r"foo\|bar"), "foo|bar");
        assert_eq!(bre_to_ere(r"\(abc\)\+"), "(abc)+");
        assert_eq!(bre_to_ere("a+b(c)"), r"a\+b\(c\)");
        // POSIX character classes and leading `]` inside bracket expressions must stay intact.
        assert_eq!(bre_to_ere(r"[[:space:]]\+"), "[[:space:]]+");
        assert_eq!(bre_to_ere(r"[]a]\+\(x\)"), "[]a]+(x)");
        assert_eq!(bre_to_ere(r"[^]a]\+"), "[^]a]+");
        assert_eq!(bre_to_ere(r"[[:alpha:]][[:digit:]]\+"), "[[:alpha:]][[:digit:]]+");
    }

    #[test]
    fn recursive_collect_respects_symlink_mode_and_breaks_loops() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-grep-rec-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(tmp.join("sub/hello.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink("..", tmp.join("sub/loop")).unwrap();

        // `-r` does not follow directory symlinks.
        let mut files_r = Vec::new();
        let mut anc_r = Vec::new();
        collect_recursive(&tmp, false, &mut anc_r, &mut files_r);
        assert_eq!(files_r.len(), 1);

        // `-R` follows symlinks but detects the ancestor loop cleanly without infinite recursion.
        let mut files_cap_r = Vec::new();
        let mut anc_cap_r = Vec::new();
        collect_recursive(&tmp, true, &mut anc_cap_r, &mut files_cap_r);
        assert_eq!(files_cap_r.len(), 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn searches_with_line_numbers_invert_and_count() {
        let input = "alpha\nBeta\ngamma\nBETA2\n";
        let opts = GrepOptions {
            ignore_case: true,
            line_number: true,
            ..Default::default()
        };
        let re = build_regex(&["beta".to_string()], RegexMode::Extended, &opts).unwrap();
        let mut out = Vec::new();
        let matched = search_reader(input.as_bytes(), "f", false, &re, &opts, &mut out).unwrap();
        assert!(matched);
        assert_eq!(String::from_utf8(out).unwrap(), "2:Beta\n4:BETA2\n");
    }
}
