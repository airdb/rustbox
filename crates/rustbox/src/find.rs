//! Pure-Rust `find` and `xargs` applets (zero external crate dependencies).

use std::ffi::OsString;
use std::fs::{self, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

// ============================================================================
// find
// ============================================================================

#[derive(Debug, Clone)]
enum SizeCmp {
    Exact(u64),
    Greater(u64),
    Less(u64),
}

#[derive(Debug, Clone)]
enum PermMode {
    Exact(u32),
    All(u32),
    Any(u32),
}

#[derive(Debug, Clone)]
enum Expr {
    True,
    False,
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Name { pattern: String, case_insensitive: bool },
    Path { pattern: String, case_insensitive: bool },
    Type(Vec<char>),
    Empty,
    Size { cmp: SizeCmp, unit_bytes: u64 },
    Perm(PermMode),
    Print { nul: bool },
    Delete,
    Exec { cmd: Vec<String>, batch: bool },
}

struct FindOpts {
    roots: Vec<PathBuf>,
    follow_symlinks: bool,
    depth_first: bool,
    same_filesystem: bool,
    maxdepth: Option<usize>,
    mindepth: usize,
    expr: Expr,
    has_action: bool,
}

struct FindState {
    exit_code: i32,
    /// Deferred `-exec ... +` batches keyed by index of the Exec node in traversal.
    batches: Vec<(Vec<String>, Vec<PathBuf>)>,
}

pub fn find_main(args: Vec<OsString>) -> i32 {
    let str_args: Vec<String> = args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    if str_args.iter().any(|a| a == "--help") {
        println!(
            "Usage: find [-L] [PATH...] [EXPRESSION]\n\
             Search for files in a directory hierarchy.\n\
             \n\
             Tests: -name, -iname, -path, -ipath, -type f|d|l|c|b|p|s, -empty, -size, -perm\n\
             Options: -maxdepth N, -mindepth N, -L, -xdev\n\
             Operators: ( ), !, -not, -a, -and, -o, -or\n\
             Actions: -print, -print0, -delete, -exec CMD {{}} \\;, -exec CMD {{}} +"
        );
        return 0;
    }

    let opts = match parse_find_args(&str_args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("find: {e}");
            return 1;
        }
    };

    let mut state = FindState {
        exit_code: 0,
        batches: Vec::new(),
    };

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for root in &opts.roots {
        let mut ancestors = Vec::new();
        walk_find(root, 0, None, &mut ancestors, &opts, &mut state, &mut out);
    }

    // Flush any deferred `-exec ... +` batches.
    for (cmd_template, paths) in state.batches {
        if paths.is_empty() {
            continue;
        }
        if !run_exec_batch(&cmd_template, &paths) {
            state.exit_code = 1;
        }
    }

    let _ = out.flush();
    state.exit_code
}

fn parse_find_args(args: &[String]) -> Result<FindOpts, String> {
    let mut i = 0usize;
    let mut follow_symlinks = false;

    while i < args.len() {
        match args[i].as_str() {
            "-L" => {
                follow_symlinks = true;
                i += 1;
            }
            "-P" | "-H" => {
                follow_symlinks = false;
                i += 1;
            }
            _ => break,
        }
    }

    let mut roots = Vec::new();
    while i < args.len() {
        let a = args[i].as_str();
        if a.starts_with('-') || a == "!" || a == "(" || a == ")" {
            break;
        }
        roots.push(PathBuf::from(a));
        i += 1;
    }
    if roots.is_empty() {
        roots.push(PathBuf::from("."));
    }

    let mut maxdepth = None;
    let mut mindepth = 0usize;
    let mut depth_first = false;
    let mut same_filesystem = false;
    let mut has_action = false;

    let mut parser = ExprParser {
        tokens: &args[i..],
        pos: 0,
        maxdepth: &mut maxdepth,
        mindepth: &mut mindepth,
        depth_first: &mut depth_first,
        same_filesystem: &mut same_filesystem,
        has_action: &mut has_action,
    };

    let expr = if parser.tokens.is_empty() {
        Expr::True
    } else {
        let e = parser.parse_or()?;
        if parser.pos < parser.tokens.len() {
            return Err(format!("unexpected token '{}'", parser.tokens[parser.pos]));
        }
        e
    };

    Ok(FindOpts {
        roots,
        follow_symlinks,
        depth_first,
        same_filesystem,
        maxdepth,
        mindepth,
        expr,
        has_action,
    })
}

struct ExprParser<'a> {
    tokens: &'a [String],
    pos: usize,
    maxdepth: &'a mut Option<usize>,
    mindepth: &'a mut usize,
    depth_first: &'a mut bool,
    same_filesystem: &'a mut bool,
    has_action: &'a mut bool,
}

impl<'a> ExprParser<'a> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.pos).map(String::as_str)
    }

    fn next(&mut self) -> Option<&'a str> {
        let tok = self.tokens.get(self.pos).map(String::as_str);
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some("-o" | "-or")) {
            self.next();
            let right = self.parse_and()?;
            left = Expr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_not()?;
        while let Some(tok) = self.peek() {
            if matches!(tok, "-o" | "-or" | ")") {
                break;
            }
            if matches!(tok, "-a" | "-and") {
                self.next();
            }
            let right = self.parse_not()?;
            left = Expr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some("!" | "-not")) {
            self.next();
            let inner = self.parse_not()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = self.next().ok_or("expected expression")?;
        match tok {
            "(" => {
                let e = self.parse_or()?;
                if self.next() != Some(")") {
                    return Err("missing closing ')'".to_string());
                }
                Ok(e)
            }
            "-true" => Ok(Expr::True),
            "-xdev" | "-mount" => {
                *self.same_filesystem = true;
                Ok(Expr::True)
            }
            "-depth" => {
                *self.depth_first = true;
                Ok(Expr::True)
            }
            "-false" => Ok(Expr::False),
            "-maxdepth" => {
                let v = self.next().ok_or("missing argument to '-maxdepth'")?;
                let n = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid -maxdepth '{v}'"))?;
                *self.maxdepth = Some(n);
                Ok(Expr::True)
            }
            "-mindepth" => {
                let v = self.next().ok_or("missing argument to '-mindepth'")?;
                let n = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid -mindepth '{v}'"))?;
                *self.mindepth = n;
                Ok(Expr::True)
            }
            "-name" => {
                let pat = self.next().ok_or("missing argument to '-name'")?;
                Ok(Expr::Name {
                    pattern: pat.to_string(),
                    case_insensitive: false,
                })
            }
            "-iname" => {
                let pat = self.next().ok_or("missing argument to '-iname'")?;
                Ok(Expr::Name {
                    pattern: pat.to_string(),
                    case_insensitive: true,
                })
            }
            "-path" | "-wholename" => {
                let pat = self.next().ok_or("missing argument to '-path'")?;
                Ok(Expr::Path {
                    pattern: pat.to_string(),
                    case_insensitive: false,
                })
            }
            "-ipath" | "-iwholename" => {
                let pat = self.next().ok_or("missing argument to '-ipath'")?;
                Ok(Expr::Path {
                    pattern: pat.to_string(),
                    case_insensitive: true,
                })
            }
            "-type" => {
                let val = self.next().ok_or("missing argument to '-type'")?;
                let mut types = Vec::new();
                for part in val.split(',') {
                    let mut chars = part.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) if "fdlcbps".contains(c) => types.push(c),
                        _ => return Err(format!("unknown -type argument '{val}'")),
                    }
                }
                Ok(Expr::Type(types))
            }
            "-empty" => Ok(Expr::Empty),
            "-size" => {
                let val = self.next().ok_or("missing argument to '-size'")?;
                let (cmp, unit_bytes) = parse_size_spec(val)?;
                Ok(Expr::Size { cmp, unit_bytes })
            }
            "-perm" => {
                let val = self.next().ok_or("missing argument to '-perm'")?;
                Ok(Expr::Perm(parse_perm_spec(val)?))
            }
            "-print" => {
                *self.has_action = true;
                Ok(Expr::Print { nul: false })
            }
            "-print0" => {
                *self.has_action = true;
                Ok(Expr::Print { nul: true })
            }
            "-delete" => {
                // POSIX/GNU `find`: `-delete` implies `-depth` (post-order) so non-empty
                // directory trees are removed bottom-up.
                *self.depth_first = true;
                *self.has_action = true;
                Ok(Expr::Delete)
            }
            "-exec" => {
                *self.has_action = true;
                let mut cmd = Vec::new();
                let mut batch = false;
                let mut closed = false;
                while let Some(arg) = self.next() {
                    if arg == ";" {
                        closed = true;
                        break;
                    }
                    if arg == "+" && cmd.last().is_some_and(|s| s == "{}") {
                        batch = true;
                        closed = true;
                        break;
                    }
                    cmd.push(arg.to_string());
                }
                if !closed || cmd.is_empty() {
                    return Err("missing terminator ';' or '+' for '-exec'".to_string());
                }
                Ok(Expr::Exec { cmd, batch })
            }
            other => Err(format!("unknown predicate '{other}'")),
        }
    }
}

fn parse_size_spec(spec: &str) -> Result<(SizeCmp, u64), String> {
    let (prefix, rest) = if let Some(r) = spec.strip_prefix('+') {
        ('+', r)
    } else if let Some(r) = spec.strip_prefix('-') {
        ('-', r)
    } else {
        ('=', spec)
    };
    let (num_str, unit_bytes) = match rest.chars().last() {
        Some('c') => (&rest[..rest.len() - 1], 1u64),
        Some('b') => (&rest[..rest.len() - 1], 512u64),
        Some('w') => (&rest[..rest.len() - 1], 2u64),
        Some('k') => (&rest[..rest.len() - 1], 1024u64),
        Some('M') => (&rest[..rest.len() - 1], 1024 * 1024u64),
        Some('G') => (&rest[..rest.len() - 1], 1024 * 1024 * 1024u64),
        _ => (rest, 512u64),
    };
    let n = num_str
        .parse::<u64>()
        .map_err(|_| format!("invalid -size value '{spec}'"))?;
    let cmp = match prefix {
        '+' => SizeCmp::Greater(n),
        '-' => SizeCmp::Less(n),
        _ => SizeCmp::Exact(n),
    };
    Ok((cmp, unit_bytes))
}

fn parse_perm_spec(spec: &str) -> Result<PermMode, String> {
    if let Some(rest) = spec.strip_prefix('-') {
        let m = u32::from_str_radix(rest, 8).map_err(|_| format!("invalid -perm '{spec}'"))?;
        Ok(PermMode::All(m))
    } else if let Some(rest) = spec.strip_prefix('/') {
        let m = u32::from_str_radix(rest, 8).map_err(|_| format!("invalid -perm '{spec}'"))?;
        Ok(PermMode::Any(m))
    } else {
        let m = u32::from_str_radix(spec, 8).map_err(|_| format!("invalid -perm '{spec}'"))?;
        Ok(PermMode::Exact(m))
    }
}

fn walk_find<W: Write>(
    path: &Path,
    depth: usize,
    root_dev: Option<u64>,
    ancestors: &mut Vec<(u64, u64)>,
    opts: &FindOpts,
    state: &mut FindState,
    out: &mut W,
) {
    let meta = if opts.follow_symlinks {
        fs::metadata(path).or_else(|_| fs::symlink_metadata(path))
    } else {
        fs::symlink_metadata(path)
    };

    let meta = match meta {
        Ok(m) => m,
        Err(e) => {
            eprintln!("find: '{}': {e}", path.display());
            state.exit_code = 1;
            return;
        }
    };

    let cur_dev = meta.dev();
    let effective_root_dev = root_dev.unwrap_or(cur_dev);
    let crossed_fs = opts.same_filesystem && root_dev.is_some_and(|d| d != cur_dev);
    let is_dir = meta.file_type().is_dir();

    // Detect directory symlink loops (e.g. `find -L` hitting `link -> ..`) using `(dev, ino)`.
    let dir_id = (cur_dev, meta.ino());
    if is_dir && ancestors.contains(&dir_id) {
        eprintln!(
            "find: File system loop detected; '{}' is part of the same file system loop",
            path.display()
        );
        state.exit_code = 1;
        return;
    }

    let eval_current = |state: &mut FindState, out: &mut W| {
        if depth >= opts.mindepth {
            let matched = eval_expr(&opts.expr, path, &meta, state, out);
            if matched && !opts.has_action {
                let _ = writeln!(out, "{}", path.display());
            }
        }
    };

    if !opts.depth_first {
        eval_current(state, out);
    }

    if is_dir && !crossed_fs && opts.maxdepth.is_none_or(|max| depth < max) {
        ancestors.push(dir_id);
        match fs::read_dir(path) {
            Ok(rd) => {
                let mut children: Vec<PathBuf> =
                    rd.filter_map(|e| e.ok().map(|d| d.path())).collect();
                children.sort();
                for child in children {
                    walk_find(
                        &child,
                        depth + 1,
                        Some(effective_root_dev),
                        ancestors,
                        opts,
                        state,
                        out,
                    );
                }
            }
            Err(e) => {
                eprintln!("find: '{}': {e}", path.display());
                state.exit_code = 1;
            }
        }
        ancestors.pop();
    }

    if opts.depth_first {
        eval_current(state, out);
    }
}

fn eval_expr<W: Write>(
    expr: &Expr,
    path: &Path,
    meta: &Metadata,
    state: &mut FindState,
    out: &mut W,
) -> bool {
    match expr {
        Expr::True => true,
        Expr::False => false,
        Expr::Not(inner) => !eval_expr(inner, path, meta, state, out),
        Expr::And(a, b) => eval_expr(a, path, meta, state, out) && eval_expr(b, path, meta, state, out),
        Expr::Or(a, b) => eval_expr(a, path, meta, state, out) || eval_expr(b, path, meta, state, out),
        Expr::Name {
            pattern,
            case_insensitive,
        } => {
            let base = path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_else(|| path.to_string_lossy());
            glob_match(pattern, &base, *case_insensitive)
        }
        Expr::Path {
            pattern,
            case_insensitive,
        } => glob_match(pattern, &path.to_string_lossy(), *case_insensitive),
        Expr::Type(types) => {
            let ft = meta.file_type();
            let c = if ft.is_file() {
                'f'
            } else if ft.is_dir() {
                'd'
            } else if ft.is_symlink() {
                'l'
            } else if ft.is_char_device() {
                'c'
            } else if ft.is_block_device() {
                'b'
            } else if ft.is_fifo() {
                'p'
            } else if ft.is_socket() {
                's'
            } else {
                '?'
            };
            types.contains(&c)
        }
        Expr::Empty => {
            if meta.file_type().is_file() {
                meta.len() == 0
            } else if meta.file_type().is_dir() {
                fs::read_dir(path)
                    .map(|mut rd| rd.next().is_none())
                    .unwrap_or(false)
            } else {
                false
            }
        }
        Expr::Size { cmp, unit_bytes } => {
            let units = meta.size().div_ceil(*unit_bytes);
            match cmp {
                SizeCmp::Exact(n) => units == *n,
                SizeCmp::Greater(n) => units > *n,
                SizeCmp::Less(n) => units < *n,
            }
        }
        Expr::Perm(pm) => {
            let mode = meta.permissions().mode() & 0o7777;
            match pm {
                PermMode::Exact(m) => mode == *m,
                PermMode::All(m) => (mode & *m) == *m,
                PermMode::Any(m) => *m == 0 || (mode & *m) != 0,
            }
        }
        Expr::Print { nul } => {
            if *nul {
                let _ = write!(out, "{}\0", path.display());
            } else {
                let _ = writeln!(out, "{}", path.display());
            }
            true
        }
        Expr::Delete => {
            let res = if meta.file_type().is_dir() {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            };
            if let Err(e) = res {
                eprintln!("find: cannot delete '{}': {e}", path.display());
                state.exit_code = 1;
                false
            } else {
                true
            }
        }
        Expr::Exec { cmd, batch } => {
            if *batch {
                if let Some((_, list)) = state.batches.iter_mut().find(|(c, _)| c == cmd) {
                    list.push(path.to_path_buf());
                } else {
                    state.batches.push((cmd.clone(), vec![path.to_path_buf()]));
                }
                true
            } else {
                let _ = out.flush();
                let path_str = path.to_string_lossy();
                let expanded: Vec<String> = cmd
                    .iter()
                    .map(|arg| arg.replace("{}", &path_str))
                    .collect();
                run_exec_cmd(&expanded)
            }
        }
    }
}

fn run_exec_batch(cmd_template: &[String], paths: &[PathBuf]) -> bool {
    let mut expanded = Vec::new();
    for tok in cmd_template {
        if tok == "{}" {
            for p in paths {
                expanded.push(p.to_string_lossy().into_owned());
            }
        } else {
            expanded.push(tok.clone());
        }
    }
    run_exec_cmd(&expanded)
}

fn run_exec_cmd(argv: &[String]) -> bool {
    let Some((prog, rest)) = argv.split_first() else {
        return false;
    };
    match Command::new(prog).args(rest).status() {
        Ok(s) => s.success(),
        Err(e) => {
            eprintln!("find: '{prog}': {e}");
            false
        }
    }
}

/// Shell-style glob matching (`*`, `?`, `[abc]`, `[a-z]`, `[!abc]`).
pub(crate) fn glob_match(pattern: &str, text: &str, case_insensitive: bool) -> bool {
    let p: Vec<char> = if case_insensitive {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };
    let t: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    glob_match_slice(&p, &t)
}

fn glob_match_slice(p: &[char], t: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '\\' if pi + 1 < p.len() => {
                    if p[pi + 1] == t[ti] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_char_class(p, pi, t[ti])
                        && matched
                    {
                        pi = next_pi;
                        ti += 1;
                        continue;
                    }
                }
                c if c == t[ti] => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(p: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negate = matches!(p[i], '!' | '^');
    if negate {
        i += 1;
    }
    let mut matched = false;
    let first = i;
    while i < p.len() {
        if p[i] == ']' && i > first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if ch >= p[i] && ch <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == p[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

// ============================================================================
// xargs
// ============================================================================

pub fn xargs_main(args: Vec<OsString>) -> i32 {
    let str_args: Vec<String> = args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    let mut nul_delim = false;
    let mut delim: Option<char> = None;
    let mut max_args: Option<usize> = None;
    let mut replace_str: Option<String> = None;
    let mut no_run_if_empty = false;
    let mut trace = false;
    let mut cmd: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < str_args.len() {
        let a = &str_args[i];
        if !a.starts_with('-') || a == "-" {
            cmd.extend_from_slice(&str_args[i..]);
            break;
        }
        i += 1;
        match a.as_str() {
            "--" => {
                cmd.extend_from_slice(&str_args[i..]);
                break;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: xargs [-0rt] [-n MAX] [-d DELIM] [-I REPLACE] [COMMAND [INITIAL-ARGS]]\n\
                     Build and execute command lines from standard input."
                );
                return 0;
            }
            "-0" | "--null" => nul_delim = true,
            "-r" | "--no-run-if-empty" => no_run_if_empty = true,
            "-t" | "--verbose" => trace = true,
            "-n" | "--max-args" => {
                let Some(val) = str_args.get(i) else {
                    eprintln!("xargs: option '-n' requires an argument");
                    return 1;
                };
                i += 1;
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => max_args = Some(n),
                    _ => {
                        eprintln!("xargs: invalid -n value '{val}'");
                        return 1;
                    }
                }
            }
            "-L" | "--max-lines" => {
                let Some(val) = str_args.get(i) else {
                    eprintln!("xargs: option '-L' requires an argument");
                    return 1;
                };
                i += 1;
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => max_args = Some(n),
                    _ => {
                        eprintln!("xargs: invalid -L value '{val}'");
                        return 1;
                    }
                }
            }
            "-I" => {
                let Some(val) = str_args.get(i) else {
                    eprintln!("xargs: option '-I' requires an argument");
                    return 1;
                };
                i += 1;
                replace_str = Some(val.clone());
                delim = Some('\n');
            }
            "-d" | "--delimiter" => {
                let Some(val) = str_args.get(i) else {
                    eprintln!("xargs: option '-d' requires an argument");
                    return 1;
                };
                i += 1;
                delim = Some(parse_xargs_delim(val));
            }
            s if s.starts_with("-I") => {
                replace_str = Some(s[2..].to_string());
                delim = Some('\n');
            }
            s if s.starts_with("-n") => match s[2..].parse::<usize>() {
                Ok(n) if n > 0 => max_args = Some(n),
                _ => {
                    eprintln!("xargs: invalid -n value '{}'", &s[2..]);
                    return 1;
                }
            },
            s if s.starts_with("-d") => {
                delim = Some(parse_xargs_delim(&s[2..]));
            }
            s if s.starts_with("-P") => {
                // Accept -P N sequentially for script compatibility.
                if s.len() == 2 {
                    i += 1;
                }
            }
            other => {
                eprintln!("xargs: unrecognized option '{other}'");
                return 1;
            }
        }
    }

    if cmd.is_empty() {
        cmd.push("echo".to_string());
    }

    let mut input = String::new();
    if let Err(e) = io::stdin().read_to_string(&mut input) {
        eprintln!("xargs: failed to read stdin: {e}");
        return 1;
    }

    let items = if nul_delim {
        split_xargs_delim(&input, '\0')
    } else if let Some(d) = delim {
        split_xargs_delim(&input, d)
    } else {
        tokenize_xargs_whitespace(&input)
    };

    if items.is_empty() {
        if no_run_if_empty || replace_str.is_some() {
            return 0;
        }
        return run_xargs_invocation(&cmd, trace);
    }

    let mut exit_code = 0;

    if let Some(ref repl) = replace_str {
        for item in &items {
            if item.is_empty() {
                continue;
            }
            let argv: Vec<String> = cmd.iter().map(|t| t.replace(repl, item)).collect();
            let code = run_xargs_invocation(&argv, trace);
            if code != 0 {
                exit_code = code;
            }
        }
        return exit_code;
    }

    let chunk_size = max_args.unwrap_or(items.len().max(1));
    for chunk in items.chunks(chunk_size) {
        let mut argv = cmd.clone();
        argv.extend(chunk.iter().cloned());
        let code = run_xargs_invocation(&argv, trace);
        if code != 0 {
            exit_code = code;
        }
    }

    exit_code
}

fn parse_xargs_delim(s: &str) -> char {
    match s {
        "\\n" => '\n',
        "\\t" => '\t',
        "\\0" => '\0',
        "\\r" => '\r',
        _ => s.chars().next().unwrap_or('\n'),
    }
}

fn split_xargs_delim(input: &str, delim: char) -> Vec<String> {
    if input.is_empty() {
        return Vec::new();
    }
    let trimmed = input.strip_suffix(delim).unwrap_or(input);
    trimmed.split(delim).map(String::from).collect()
}

fn tokenize_xargs_whitespace(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                }
            }
            '\'' | '"' => {
                quote = Some(c);
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    items.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            other => {
                cur.push(other);
                in_token = true;
            }
        }
    }
    if in_token {
        items.push(cur);
    }
    items
}

fn run_xargs_invocation(argv: &[String], trace: bool) -> i32 {
    let Some((prog, rest)) = argv.split_first() else {
        return 0;
    };
    if trace {
        eprintln!("{}", argv.join(" "));
    }
    match Command::new(prog).args(rest).status() {
        Ok(status) => status.code().unwrap_or(123),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("xargs: {prog}: No such file or directory");
            127
        }
        Err(e) => {
            eprintln!("xargs: {prog}: {e}");
            126
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matcher_handles_wildcards_classes_and_case() {
        assert!(glob_match("*.crt", "ACCVRAIZ1.crt", false));
        assert!(!glob_match("*.crt", "ACCVRAIZ1.CRT", false));
        assert!(glob_match("*.crt", "ACCVRAIZ1.CRT", true));
        assert!(glob_match("foo?.txt", "foo1.txt", false));
        assert!(glob_match("[a-c]*.rs", "build.rs", false));
        assert!(!glob_match("[!a-c]*.rs", "build.rs", false));
    }

    #[test]
    fn find_filters_by_name_type_and_maxdepth() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-find-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("a/b")).unwrap();
        fs::write(tmp.join("root.txt"), "hi").unwrap();
        fs::write(tmp.join("a/one.crt"), "cert").unwrap();
        fs::write(tmp.join("a/b/deep.crt"), "deep").unwrap();

        let opts = parse_find_args(&[
            tmp.to_string_lossy().into_owned(),
            "-maxdepth".to_string(),
            "2".to_string(),
            "-type".to_string(),
            "f".to_string(),
            "-name".to_string(),
            "*.crt".to_string(),
        ])
        .unwrap();

        let mut state = FindState {
            exit_code: 0,
            batches: Vec::new(),
        };
        let mut buf = Vec::new();
        let mut ancestors = Vec::new();
        walk_find(
            &opts.roots[0],
            0,
            None,
            &mut ancestors,
            &opts,
            &mut state,
            &mut buf,
        );
        assert_eq!(state.exit_code, 0);
        let output = String::from_utf8(buf).unwrap();
        assert!(output.contains("one.crt"));
        assert!(!output.contains("deep.crt"));
        assert!(!output.contains("root.txt"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn find_handles_symlink_loops_depth_order_xdev_and_delete_tree() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-find-adv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(tmp.join("sub/nested")).unwrap();
        fs::write(tmp.join("sub/nested/leaf.txt"), "leaf").unwrap();
        std::os::unix::fs::symlink("..", tmp.join("sub/loop")).unwrap();

        // 1. `-L` must detect the symlink loop instead of recursing forever.
        let loop_opts = parse_find_args(&[
            "-L".to_string(),
            tmp.to_string_lossy().into_owned(),
            "-xdev".to_string(),
        ])
        .unwrap();
        assert!(loop_opts.follow_symlinks);
        assert!(loop_opts.same_filesystem);
        let mut state = FindState {
            exit_code: 0,
            batches: Vec::new(),
        };
        let mut buf = Vec::new();
        let mut ancestors = Vec::new();
        walk_find(
            &loop_opts.roots[0],
            0,
            None,
            &mut ancestors,
            &loop_opts,
            &mut state,
            &mut buf,
        );
        assert_eq!(state.exit_code, 1, "expected loop detection to set exit_code=1");
        let loop_out = String::from_utf8(buf).unwrap();
        assert!(loop_out.contains("leaf.txt"));

        // 2. `-depth` prints children before parent directories.
        let depth_opts = parse_find_args(&[
            tmp.join("sub").to_string_lossy().into_owned(),
            "-depth".to_string(),
        ])
        .unwrap();
        assert!(depth_opts.depth_first);
        let mut depth_state = FindState {
            exit_code: 0,
            batches: Vec::new(),
        };
        let mut depth_buf = Vec::new();
        let mut depth_anc = Vec::new();
        walk_find(
            &depth_opts.roots[0],
            0,
            None,
            &mut depth_anc,
            &depth_opts,
            &mut depth_state,
            &mut depth_buf,
        );
        assert_eq!(depth_state.exit_code, 0);
        let depth_lines: Vec<String> = String::from_utf8(depth_buf)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let leaf_pos = depth_lines.iter().position(|l| l.ends_with("leaf.txt")).unwrap();
        let nested_pos = depth_lines.iter().position(|l| l.ends_with("nested")).unwrap();
        assert!(leaf_pos < nested_pos, "expected post-order with -depth: {depth_lines:?}");

        // 3. `-delete` implies `-depth` and cleanly removes a non-empty directory tree.
        let del_opts = parse_find_args(&[
            tmp.to_string_lossy().into_owned(),
            "-delete".to_string(),
        ])
        .unwrap();
        assert!(del_opts.depth_first);
        let mut del_state = FindState {
            exit_code: 0,
            batches: Vec::new(),
        };
        let mut del_buf = Vec::new();
        let mut del_anc = Vec::new();
        walk_find(
            &del_opts.roots[0],
            0,
            None,
            &mut del_anc,
            &del_opts,
            &mut del_state,
            &mut del_buf,
        );
        assert_eq!(del_state.exit_code, 0);
        assert!(!tmp.exists(), "expected find -delete to remove entire directory tree");
    }

    #[test]
    fn xargs_tokenizer_handles_quotes_and_delims() {
        assert_eq!(
            tokenize_xargs_whitespace("alpha 'two words' \"three\\4\" beta\n"),
            vec!["alpha", "two words", "three\\4", "beta"]
        );
        assert_eq!(split_xargs_delim("a\0b\0c\0", '\0'), vec!["a", "b", "c"]);
    }
}
