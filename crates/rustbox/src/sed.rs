//! Native pure-Rust `sed` stream editor applet for RustBox.
//!
//! Supports standard POSIX/GNU flags (`-n`, `-e`, `-f`, `-E`/`-r`, `-i[SUFFIX]`),
//! line/regex/range/negated addresses, and core commands (`s`, `d`, `p`, `q`, `=`,
//! `a`, `i`, `c`, `y`, `N`, `{ ... }`).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::{Regex, RegexBuilder};

use crate::grep::bre_to_ere;

#[derive(Debug, Clone)]
enum Address {
    Line(usize),
    LastLine,
    Regex(Regex),
}

#[derive(Debug, Clone)]
struct AddressRange {
    start: Address,
    end: Option<Address>,
    negated: bool,
}

#[derive(Debug, Clone)]
struct SubstCmd {
    regex: Regex,
    replacement: String,
    global: bool,
    print: bool,
    occurrence: usize, // 0 = all (when global) or 1st
}

#[derive(Debug, Clone)]
enum CommandKind {
    Subst(SubstCmd),
    Delete,
    Print,
    Quit,
    LineNumber,
    Append(String),
    Insert(String),
    Change(String),
    Transliterate(Vec<char>, Vec<char>),
    NextAppend,
    Block(Vec<SedRule>),
}

#[derive(Debug, Clone)]
struct SedRule {
    addr: Option<AddressRange>,
    kind: CommandKind,
}

/// Entry point for the `sed` applet.
pub fn sed_main(args: Vec<OsString>) -> i32 {
    let mut suppress_default = false;
    let mut extended = false;
    let mut in_place: Option<String> = None;
    let mut scripts: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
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
                    print_usage();
                    return 0;
                }
                "--version" => {
                    println!("sed (RustBox {})", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                "--quiet" | "--silent" => suppress_default = true,
                "--regexp-extended" => extended = true,
                "--in-place" => in_place = Some(String::new()),
                opt if opt.starts_with("--in-place=") => {
                    in_place = Some(opt["--in-place=".len()..].to_string());
                }
                opt if opt.starts_with("--expression=") => {
                    scripts.push(opt["--expression=".len()..].to_string());
                }
                opt if opt.starts_with("--file=") => {
                    match fs::read_to_string(&opt["--file=".len()..]) {
                        Ok(content) => scripts.push(content),
                        Err(e) => {
                            eprintln!("sed: couldn't open script file: {e}");
                            return 1;
                        }
                    }
                }
                other => {
                    eprintln!("sed: unrecognized option '{other}'");
                    return 1;
                }
            }
            continue;
        }

        if !end_of_opts && s.starts_with('-') && s.len() > 1 {
            let chars: Vec<char> = s[1..].chars().collect();
            let mut idx = 0usize;
            while idx < chars.len() {
                match chars[idx] {
                    'n' => suppress_default = true,
                    'E' | 'r' => extended = true,
                    'i' => {
                        let suffix: String = chars[idx + 1..].iter().collect();
                        in_place = Some(suffix);
                        break;
                    }
                    'e' => {
                        let rest: String = chars[idx + 1..].iter().collect();
                        if !rest.is_empty() {
                            scripts.push(rest);
                        } else if let Some(next) = iter.next() {
                            scripts.push(next.to_string_lossy().into_owned());
                        } else {
                            eprintln!("sed: option '-e' requires an argument");
                            return 1;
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
                            eprintln!("sed: option '-f' requires an argument");
                            return 1;
                        };
                        match fs::read_to_string(&path) {
                            Ok(content) => scripts.push(content),
                            Err(e) => {
                                eprintln!("sed: couldn't open '{path}': {e}");
                                return 1;
                            }
                        }
                        break;
                    }
                    other => {
                        eprintln!("sed: invalid option -- '{other}'");
                        return 1;
                    }
                }
                idx += 1;
            }
            continue;
        }

        if scripts.is_empty() {
            scripts.push(s);
        } else {
            files.push(s);
        }
    }

    if scripts.is_empty() {
        eprintln!("Usage: sed [OPTION]... SCRIPT [INPUT-FILE]...");
        return 1;
    }

    let full_script = scripts.join("\n");
    let rules = match parse_script(&full_script, extended) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("sed: {err}");
            return 1;
        }
    };

    if let Some(ref suffix) = in_place {
        if files.is_empty() {
            eprintln!("sed: -i requires at least one input file");
            return 1;
        }
        for file_path in &files {
            if let Err(err) = process_in_place(file_path, suffix, &rules, suppress_default) {
                eprintln!("sed: {file_path}: {err}");
                return 1;
            }
        }
        return 0;
    }

    let mut readers: VecDeque<Box<dyn BufRead>> = VecDeque::new();
    if files.is_empty() {
        readers.push_back(Box::new(BufReader::new(io::stdin())));
    } else {
        for f in &files {
            if f == "-" {
                readers.push_back(Box::new(BufReader::new(io::stdin())));
            } else {
                let file = match File::open(f) {
                    Ok(fh) => fh,
                    Err(err) => {
                        eprintln!("sed: can't read {f}: {err}");
                        return 2;
                    }
                };
                readers.push_back(Box::new(BufReader::with_capacity(64 * 1024, file)));
            }
        }
    }

    let mut stream = LineStream::new(readers);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if let Err(err) = run_rules_streaming(&mut stream, &rules, suppress_default, &mut out, true)
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("sed: write error: {err}");
        return 1;
    }
    let _ = out.flush();
    0
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("temp file guard holds path")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

fn unique_in_place_temp_path(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let fname = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sed".to_string());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!(".{fname}.sed.{}.{nanos}.tmp", std::process::id()))
}

fn process_in_place(
    path: &str,
    backup_suffix: &str,
    rules: &[SedRule],
    suppress_default: bool,
) -> io::Result<()> {
    let file = File::open(path)?;
    let orig_perms = file.metadata()?.permissions();

    if !backup_suffix.is_empty() {
        let backup = format!("{path}{backup_suffix}");
        fs::copy(path, backup)?;
    }

    let p = Path::new(path);
    let mut tmp_guard = TempFileGuard::new(unique_in_place_temp_path(p));
    {
        let mut readers: VecDeque<Box<dyn BufRead>> = VecDeque::new();
        readers.push_back(Box::new(BufReader::with_capacity(64 * 1024, file)));
        let mut stream = LineStream::new(readers);
        let mut writer = BufWriter::with_capacity(64 * 1024, File::create(tmp_guard.path())?);
        run_rules_streaming(&mut stream, rules, suppress_default, &mut writer, false)?;
        writer.flush()?;
    }
    let _ = fs::set_permissions(tmp_guard.path(), orig_perms);
    fs::rename(tmp_guard.path(), p)?;
    tmp_guard.disarm();
    Ok(())
}

/// Streaming O(1)-RAM line reader across one or more `BufRead` sources with lazy
/// 1-line lookahead (only triggered when a script actually uses `$` last-line addresses).
struct LineStream {
    readers: VecDeque<Box<dyn BufRead>>,
    peeked: Option<String>,
    buf: Vec<u8>,
}

impl LineStream {
    fn new(readers: VecDeque<Box<dyn BufRead>>) -> Self {
        Self {
            readers,
            peeked: None,
            buf: Vec::new(),
        }
    }

    fn read_raw_line(&mut self) -> io::Result<Option<String>> {
        loop {
            let Some(reader) = self.readers.front_mut() else {
                return Ok(None);
            };
            self.buf.clear();
            let n = reader.read_until(b'\n', &mut self.buf)?;
            if n == 0 {
                self.readers.pop_front();
                continue;
            }
            if self.buf.ends_with(b"\n") {
                self.buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(&self.buf).into_owned()));
        }
    }

    fn next_line(&mut self) -> io::Result<Option<String>> {
        if let Some(line) = self.peeked.take() {
            return Ok(Some(line));
        }
        self.read_raw_line()
    }

    fn is_at_eof(&mut self) -> io::Result<bool> {
        if self.peeked.is_some() {
            return Ok(false);
        }
        self.peeked = self.read_raw_line()?;
        Ok(self.peeked.is_none())
    }
}

fn rules_use_last_line(rules: &[SedRule]) -> bool {
    rules.iter().any(|r| {
        let addr_uses_last = r.addr.as_ref().is_some_and(|a| {
            matches!(a.start, Address::LastLine)
                || matches!(a.end, Some(Address::LastLine))
        });
        let kind_uses_last = match &r.kind {
            CommandKind::Block(sub) => rules_use_last_line(sub),
            _ => false,
        };
        addr_uses_last || kind_uses_last
    })
}

struct ExecState {
    range_active: Vec<bool>,
}

impl ExecState {
    fn new(rule_count: usize) -> Self {
        Self {
            range_active: vec![false; rule_count],
        }
    }
}

enum StepFlow {
    Continue,
    Delete,
    Quit,
}

fn run_rules_streaming<W: Write>(
    stream: &mut LineStream,
    rules: &[SedRule],
    suppress_default: bool,
    out: &mut W,
    flush_each_line: bool,
) -> io::Result<()> {
    let mut state = ExecState::new(rules.len());
    let needs_lookahead = rules_use_last_line(rules);
    let mut line_no = 0usize;

    while let Some(mut pattern_space) = stream.next_line()? {
        line_no += 1;
        let mut append_queue: Vec<String> = Vec::new();
        let mut deleted = false;
        let mut quit = false;

        let flow = execute_rule_list(
            rules,
            &mut state.range_active,
            stream,
            needs_lookahead,
            &mut line_no,
            &mut pattern_space,
            &mut append_queue,
            out,
        )?;

        match flow {
            StepFlow::Continue => {}
            StepFlow::Delete => deleted = true,
            StepFlow::Quit => quit = true,
        }

        if !deleted && !suppress_default {
            writeln!(out, "{pattern_space}")?;
        }
        for extra in append_queue {
            writeln!(out, "{extra}")?;
        }
        if flush_each_line {
            out.flush()?;
        }
        if quit {
            break;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_rule_list<W: Write>(
    rules: &[SedRule],
    range_active: &mut [bool],
    stream: &mut LineStream,
    needs_lookahead: bool,
    line_no: &mut usize,
    pattern_space: &mut String,
    append_queue: &mut Vec<String>,
    out: &mut W,
) -> io::Result<StepFlow> {
    for (r_idx, rule) in rules.iter().enumerate() {
        let is_last = if needs_lookahead {
            stream.is_at_eof()?
        } else {
            false
        };
        let active_slot = range_active.get_mut(r_idx);
        let matched = match &rule.addr {
            None => true,
            Some(range) => eval_range(range, active_slot, *line_no, is_last, pattern_space),
        };
        if !matched {
            continue;
        }

        match &rule.kind {
            CommandKind::Subst(sub) => {
                let (replaced, changed) = apply_subst(pattern_space, sub);
                if changed {
                    *pattern_space = replaced;
                    if sub.print {
                        writeln!(out, "{pattern_space}")?;
                    }
                }
            }
            CommandKind::Delete => return Ok(StepFlow::Delete),
            CommandKind::Print => {
                writeln!(out, "{pattern_space}")?;
            }
            CommandKind::Quit => return Ok(StepFlow::Quit),
            CommandKind::LineNumber => {
                writeln!(out, "{}", *line_no)?;
            }
            CommandKind::Append(text) => {
                append_queue.push(text.clone());
            }
            CommandKind::Insert(text) => {
                writeln!(out, "{text}")?;
            }
            CommandKind::Change(text) => {
                writeln!(out, "{text}")?;
                return Ok(StepFlow::Delete);
            }
            CommandKind::Transliterate(src, dst) => {
                let mapped: String = pattern_space
                    .chars()
                    .map(|c| {
                        src.iter()
                            .position(|&s| s == c)
                            .map_or(c, |pos| dst[pos])
                    })
                    .collect();
                *pattern_space = mapped;
            }
            CommandKind::NextAppend => {
                if let Some(next_line) = stream.next_line()? {
                    *line_no += 1;
                    pattern_space.push('\n');
                    pattern_space.push_str(&next_line);
                } else {
                    return Ok(StepFlow::Quit);
                }
            }
            CommandKind::Block(sub_rules) => {
                let mut sub_active = vec![false; sub_rules.len()];
                let flow = execute_rule_list(
                    sub_rules,
                    &mut sub_active,
                    stream,
                    needs_lookahead,
                    line_no,
                    pattern_space,
                    append_queue,
                    out,
                )?;
                if !matches!(flow, StepFlow::Continue) {
                    return Ok(flow);
                }
            }
        }
    }

    Ok(StepFlow::Continue)
}

fn eval_range(
    range: &AddressRange,
    active_slot: Option<&mut bool>,
    line_no: usize,
    is_last: bool,
    line: &str,
) -> bool {
    let raw = match (&range.end, active_slot) {
        (None, _) => eval_addr(&range.start, line_no, is_last, line),
        (Some(end_addr), Some(active)) => {
            if !*active {
                if eval_addr(&range.start, line_no, is_last, line) {
                    // If end is a numeric line <= current line, match only this single line.
                    let immediate_end = matches!(end_addr, Address::Line(n) if *n <= line_no);
                    if !immediate_end {
                        *active = true;
                    }
                    true
                } else {
                    false
                }
            } else {
                if eval_addr(end_addr, line_no, is_last, line) {
                    *active = false;
                }
                true
            }
        }
        (Some(_), None) => eval_addr(&range.start, line_no, is_last, line),
    };

    if range.negated { !raw } else { raw }
}

fn eval_addr(addr: &Address, line_no: usize, is_last: bool, line: &str) -> bool {
    match addr {
        Address::Line(n) => line_no == *n,
        Address::LastLine => is_last,
        Address::Regex(re) => re.is_match(line),
    }
}

fn apply_subst(input: &str, sub: &SubstCmd) -> (String, bool) {
    let mut out = String::with_capacity(input.len());
    let mut last_end = 0usize;
    let mut match_idx = 0usize;
    let mut changed = false;

    for caps in sub.regex.captures_iter(input) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        match_idx += 1;

        let should_replace = if sub.global {
            match_idx >= sub.occurrence.max(1)
        } else {
            match_idx == sub.occurrence.max(1)
        };

        if should_replace {
            out.push_str(&input[last_end..m.start()]);
            expand_replacement(&sub.replacement, &caps, &mut out);
            last_end = m.end();
            changed = true;
            if !sub.global {
                break;
            }
        }
    }

    if !changed {
        return (input.to_string(), false);
    }
    out.push_str(&input[last_end..]);
    (out, true)
}

fn expand_replacement(template: &str, caps: &regex::Captures<'_>, out: &mut String) {
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '&' => {
                if let Some(m) = caps.get(0) {
                    out.push_str(m.as_str());
                }
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                let next = chars[i + 1];
                match next {
                    '0'..='9' => {
                        let idx = (next as u8 - b'0') as usize;
                        if let Some(m) = caps.get(idx) {
                            out.push_str(m.as_str());
                        }
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '&' => out.push('&'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
                i += 2;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
}

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    extended: bool,
    _src: &'a str,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, extended: bool) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            extended,
            _src: src,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_ws_and_seps(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_ascii_whitespace() || c == ';' {
                self.pos += 1;
            } else if c == '#' {
                while let Some(cc) = self.next() {
                    if cc == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn skip_horiz_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_rules(&mut self, stop_at_brace: bool) -> Result<Vec<SedRule>, String> {
        let mut rules = Vec::new();
        loop {
            self.skip_ws_and_seps();
            let Some(c) = self.peek() else {
                break;
            };
            if stop_at_brace && c == '}' {
                self.pos += 1;
                break;
            }
            rules.push(self.parse_single_rule()?);
        }
        Ok(rules)
    }

    fn parse_single_rule(&mut self) -> Result<SedRule, String> {
        let addr = self.parse_address_range()?;
        self.skip_horiz_ws();

        let Some(cmd_ch) = self.next() else {
            return Err("unexpected end of script after address".to_string());
        };

        let kind = match cmd_ch {
            's' => CommandKind::Subst(self.parse_subst()?),
            'd' => CommandKind::Delete,
            'p' => CommandKind::Print,
            'q' => CommandKind::Quit,
            '=' => CommandKind::LineNumber,
            'N' => CommandKind::NextAppend,
            'a' => CommandKind::Append(self.parse_text_arg()),
            'i' => CommandKind::Insert(self.parse_text_arg()),
            'c' => CommandKind::Change(self.parse_text_arg()),
            'y' => self.parse_transliterate()?,
            '{' => CommandKind::Block(self.parse_rules(true)?),
            other => return Err(format!("unknown sed command '{other}'")),
        };

        Ok(SedRule { addr, kind })
    }

    fn parse_address_range(&mut self) -> Result<Option<AddressRange>, String> {
        let Some(start) = self.parse_single_addr()? else {
            return Ok(None);
        };
        self.skip_horiz_ws();
        let end = if self.peek() == Some(',') {
            self.pos += 1;
            self.skip_horiz_ws();
            Some(
                self.parse_single_addr()?
                    .ok_or_else(|| "expected second address after ','".to_string())?,
            )
        } else {
            None
        };
        self.skip_horiz_ws();
        let negated = if self.peek() == Some('!') {
            self.pos += 1;
            true
        } else {
            false
        };
        Ok(Some(AddressRange {
            start,
            end,
            negated,
        }))
    }

    fn parse_single_addr(&mut self) -> Result<Option<Address>, String> {
        let Some(c) = self.peek() else {
            return Ok(None);
        };
        if c == '$' {
            self.pos += 1;
            return Ok(Some(Address::LastLine));
        }
        if c.is_ascii_digit() {
            let mut num = String::new();
            while let Some(d) = self.peek() {
                if d.is_ascii_digit() {
                    num.push(d);
                    self.pos += 1;
                } else {
                    break;
                }
            }
            let n = num
                .parse::<usize>()
                .map_err(|_| format!("invalid line number '{num}'"))?;
            return Ok(Some(Address::Line(n)));
        }
        if c == '/' || c == '\\' {
            let delim = if c == '\\' {
                self.pos += 1;
                self.next()
                    .ok_or_else(|| "expected delimiter after '\\'".to_string())?
            } else {
                self.pos += 1;
                '/'
            };
            let pat = self.read_delimited(delim)?;
            let re_src = if self.extended { pat } else { bre_to_ere(&pat) };
            let re = Regex::new(&re_src).map_err(|e| format!("invalid address regex: {e}"))?;
            return Ok(Some(Address::Regex(re)));
        }
        Ok(None)
    }

    fn parse_subst(&mut self) -> Result<SubstCmd, String> {
        let delim = self
            .next()
            .ok_or_else(|| "unterminated 's' command".to_string())?;
        let raw_pat = self.read_delimited(delim)?;
        let raw_repl = self.read_delimited(delim)?;

        let mut global = false;
        let mut ignore_case = false;
        let mut print = false;
        let mut occurrence = 0usize;

        while let Some(c) = self.peek() {
            match c {
                'g' => {
                    global = true;
                    self.pos += 1;
                }
                'i' | 'I' => {
                    ignore_case = true;
                    self.pos += 1;
                }
                'p' => {
                    print = true;
                    self.pos += 1;
                }
                '0'..='9' => {
                    let mut digits = String::new();
                    while let Some(d) = self.peek() {
                        if d.is_ascii_digit() {
                            digits.push(d);
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    occurrence = digits.parse::<usize>().unwrap_or(1);
                }
                _ => break,
            }
        }

        let re_src = if self.extended {
            raw_pat
        } else {
            bre_to_ere(&raw_pat)
        };
        let regex = RegexBuilder::new(&re_src)
            .case_insensitive(ignore_case)
            .build()
            .map_err(|e| format!("invalid substitution regex: {e}"))?;

        Ok(SubstCmd {
            regex,
            replacement: raw_repl,
            global,
            print,
            occurrence,
        })
    }

    fn parse_transliterate(&mut self) -> Result<CommandKind, String> {
        let delim = self
            .next()
            .ok_or_else(|| "unterminated 'y' command".to_string())?;
        let src: Vec<char> = self.read_delimited(delim)?.chars().collect();
        let dst: Vec<char> = self.read_delimited(delim)?.chars().collect();
        if src.len() != dst.len() {
            return Err("sed: 'y' command strings must have the same length".to_string());
        }
        Ok(CommandKind::Transliterate(src, dst))
    }

    fn parse_text_arg(&mut self) -> String {
        if self.peek() == Some('\\') {
            self.pos += 1;
            if self.peek() == Some('\n') {
                self.pos += 1;
            }
        } else {
            self.skip_horiz_ws();
        }
        let mut text = String::new();
        while let Some(c) = self.next() {
            if c == '\n' {
                break;
            }
            text.push(c);
        }
        text
    }

    fn read_delimited(&mut self, delim: char) -> Result<String, String> {
        let mut out = String::new();
        let mut in_bracket = false;
        while let Some(c) = self.next() {
            if c == '\\' {
                if let Some(next) = self.next() {
                    if next == delim {
                        out.push(delim);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                    continue;
                }
                return Err("unterminated escape sequence".to_string());
            }
            if !in_bracket && c == delim {
                return Ok(out);
            }
            if c == '[' {
                in_bracket = true;
            } else if c == ']' && in_bracket {
                in_bracket = false;
            }
            out.push(c);
        }
        Err(format!("unterminated delimiter '{delim}'"))
    }
}

fn parse_script(script: &str, extended: bool) -> Result<Vec<SedRule>, String> {
    let mut parser = Parser::new(script, extended);
    parser.parse_rules(false)
}

fn print_usage() {
    println!(
        "Usage: sed [OPTION]... SCRIPT [INPUT-FILE]...\n\
         \n\
         Pure-Rust sed stream editor applet (RustBox).\n\
         \n\
         Options:\n\
         \x20 -n, --quiet, --silent  Suppress automatic printing of pattern space\n\
         \x20 -e SCRIPT              Add SCRIPT to the commands to be executed\n\
         \x20 -f SCRIPT-FILE         Load commands from SCRIPT-FILE\n\
         \x20 -E, -r                 Use extended regular expressions\n\
         \x20 -i[SUFFIX]             Edit files in place (optional backup SUFFIX)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_sed_str(script: &str, input: &str, suppress: bool, extended: bool) -> String {
        let rules = parse_script(script, extended).unwrap();
        let mut readers: VecDeque<Box<dyn BufRead>> = VecDeque::new();
        readers.push_back(Box::new(io::Cursor::new(input.as_bytes().to_vec())));
        let mut stream = LineStream::new(readers);
        let mut out = Vec::new();
        run_rules_streaming(&mut stream, &rules, suppress, &mut out, false).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn handles_substitutions_delimiters_and_capture_groups() {
        assert_eq!(
            run_sed_str("s/foo/bar/g", "foo baz foo\n", false, false),
            "bar baz bar\n"
        );
        assert_eq!(
            run_sed_str(r"s|\([a-z]\+\)=\([0-9]\+\)|\2:\1|", "port=8080\n", false, false),
            "8080:port\n"
        );
        assert_eq!(
            run_sed_str("s/([a-z]+)/[&]/g", "hi rust\n", false, true),
            "[hi] [rust]\n"
        );
    }

    #[test]
    fn handles_addresses_delete_and_quiet_print() {
        assert_eq!(
            run_sed_str("/^#/d; s/old/new/", "# comment\nold value\nkeep\n", false, false),
            "new value\nkeep\n"
        );
        assert_eq!(
            run_sed_str("2,3p", "a\nb\nc\nd\n", true, false),
            "b\nc\n"
        );
    }

    #[test]
    fn handles_streaming_last_line_next_append_and_in_place_temp_isolation() {
        assert_eq!(run_sed_str("$s/end/END/", "first\nend\n", false, false), "first\nEND\n");
        assert_eq!(run_sed_str("N; s/\\n/:/", "a\nb\nc\nd\n", false, false), "a:b\nc:d\n");
        assert_eq!(run_sed_str("2q", "one\ntwo\nthree\n", false, false), "one\ntwo\n");

        let tmp_a = unique_in_place_temp_path(Path::new("/tmp/foo.conf"));
        let tmp_b = unique_in_place_temp_path(Path::new("/tmp/foo.txt"));
        assert_ne!(tmp_a, tmp_b);
        assert!(tmp_a.file_name().unwrap().to_string_lossy().starts_with(".foo.conf.sed."));
        assert!(tmp_b.file_name().unwrap().to_string_lossy().starts_with(".foo.txt.sed."));

        let dir = std::env::temp_dir().join(format!(
            "rustbox-sed-inplace-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("app.conf");
        fs::write(&target, "mode=dev\n").unwrap();
        let rules = parse_script("s/dev/prod/", false).unwrap();
        process_in_place(target.to_str().unwrap(), "", &rules, false).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "mode=prod\n");
        // Verify no stray temp files remain in the directory.
        let remaining: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|d| d.file_name()))
            .collect();
        assert_eq!(remaining.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
