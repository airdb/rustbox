//! Pure-Rust `locale` applet (zero external dependencies).
//!
//! Implements POSIX / GNU-compatible `locale(1)` behavior:
//! - `locale` — display current locale environment variables (`LANG`, `LANGUAGE`, `LC_*`, `LC_ALL`)
//! - `locale -a` / `--all-locales` — list available locales (`C`, `C.utf8`, `POSIX`, plus `/usr/lib/locale`)
//! - `locale -m` / `--charmaps` — list available charmaps (`UTF-8`, `ANSI_X3.4-1968`, plus `/usr/share/i18n/charmaps`)
//! - `locale [-c] [-k] NAME...` — query locale keywords (e.g. `charmap`, `decimal_point`) or categories (e.g. `LC_NUMERIC`)

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

const CATEGORIES: &[&str] = &[
    "LC_CTYPE",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_COLLATE",
    "LC_MONETARY",
    "LC_MESSAGES",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
];

#[derive(Debug, Default)]
struct Options {
    all_locales: bool,
    charmaps: bool,
    category_name: bool,
    keyword_name: bool,
    verbose: bool,
    names: Vec<String>,
}

#[derive(Debug, Clone)]
struct LocaleEnv {
    vars: HashMap<String, String>,
}

impl LocaleEnv {
    fn from_env() -> Self {
        let mut vars = HashMap::new();
        for key in ["LANG", "LANGUAGE", "LC_ALL"]
            .iter()
            .chain(CATEGORIES.iter())
        {
            if let Ok(val) = std::env::var(key) {
                vars.insert((*key).to_string(), val);
            }
        }
        Self { vars }
    }

    #[cfg(test)]
    fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        let vars = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Self { vars }
    }

    fn get_non_empty(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    /// Resolve the effective value of a category and whether POSIX requires quoting it.
    ///
    /// Per POSIX `locale(1)`:
    /// - If `LC_ALL` is set and non-empty, all categories take `LC_ALL` and are quoted.
    /// - Else if the category's own variable is set and non-empty, it is printed unquoted.
    /// - Else if `LANG` is set and non-empty, the category inherits `LANG` and is quoted.
    /// - Else it defaults to `"POSIX"` and is quoted.
    fn resolve_category(&self, category: &str) -> (&str, bool) {
        if let Some(all) = self.get_non_empty("LC_ALL") {
            return (all, true);
        }
        if let Some(specific) = self.get_non_empty(category) {
            return (specific, false);
        }
        if let Some(lang) = self.get_non_empty("LANG") {
            return (lang, true);
        }
        ("POSIX", true)
    }

    fn charmap(&self) -> String {
        let (ctype, _) = self.resolve_category("LC_CTYPE");
        detect_charmap(ctype)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KeywordValue {
    Str(String),
    Int(i64),
}

struct KeywordEntry {
    category: &'static str,
    name: &'static str,
    value: KeywordValue,
}

pub fn locale_main(args: Vec<OsString>) -> i32 {
    let mut opts = Options::default();
    let mut stop_flags = false;

    for raw in args.iter().skip(1) {
        let arg = raw.to_string_lossy();
        if !stop_flags && arg.starts_with('-') && arg != "-" {
            match arg.as_ref() {
                "--" => {
                    stop_flags = true;
                    continue;
                }
                "-h" | "--help" => {
                    print_usage();
                    return 0;
                }
                "-V" | "--version" => {
                    println!("locale (RustBox) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                "--all-locales" => {
                    opts.all_locales = true;
                    continue;
                }
                "--charmaps" => {
                    opts.charmaps = true;
                    continue;
                }
                "--category-name" => {
                    opts.category_name = true;
                    continue;
                }
                "--keyword-name" => {
                    opts.keyword_name = true;
                    continue;
                }
                "--verbose" => {
                    opts.verbose = true;
                    continue;
                }
                s if s.starts_with("--") => {
                    eprintln!("locale: unrecognized option '{s}'");
                    return 2;
                }
                short => {
                    for ch in short[1..].chars() {
                        match ch {
                            'a' => opts.all_locales = true,
                            'm' => opts.charmaps = true,
                            'c' => opts.category_name = true,
                            'k' => opts.keyword_name = true,
                            'v' => opts.verbose = true,
                            'h' => {
                                print_usage();
                                return 0;
                            }
                            'V' => {
                                println!("locale (RustBox) {}", env!("CARGO_PKG_VERSION"));
                                return 0;
                            }
                            other => {
                                eprintln!("locale: invalid option -- '{other}'");
                                return 2;
                            }
                        }
                    }
                    continue;
                }
            }
        }
        opts.names.push(arg.into_owned());
    }

    let env = LocaleEnv::from_env();
    let mut stdout = io::stdout().lock();

    let code = if opts.all_locales {
        write_all_locales(&mut stdout, Path::new("/usr/lib/locale"))
    } else if opts.charmaps {
        write_all_charmaps(&mut stdout, Path::new("/usr/share/i18n/charmaps"))
    } else if !opts.names.is_empty() {
        write_queries(&mut stdout, &env, &opts)
    } else {
        write_current_locale(&mut stdout, &env)
    };

    let _ = stdout.flush();
    code
}

fn print_usage() {
    println!(
        "Usage: locale [OPTION]... [NAME]...\n\
         Get locale-specific information.\n\
         \n\
         Options:\n\
         \x20 -a, --all-locales    Write names of available locales\n\
         \x20 -m, --charmaps       Write names of available charmaps\n\
         \x20 -c, --category-name  Write names of selected categories\n\
         \x20 -k, --keyword-name   Write names and values of selected keywords\n\
         \x20 -v, --verbose        Print more information\n\
         \x20 -h, --help           Display this help and exit\n\
         \x20 -V, --version        Output version information and exit"
    );
}

fn write_current_locale<W: Write>(out: &mut W, env: &LocaleEnv) -> i32 {
    let lang = env.vars.get("LANG").map(String::as_str).unwrap_or("");
    let language = env.vars.get("LANGUAGE").map(String::as_str).unwrap_or("");
    let lc_all = env.vars.get("LC_ALL").map(String::as_str).unwrap_or("");

    if writeln!(out, "LANG={lang}").is_err() || writeln!(out, "LANGUAGE={language}").is_err() {
        return 1;
    }

    for &cat in CATEGORIES {
        let (val, quoted) = env.resolve_category(cat);
        let res = if quoted {
            writeln!(out, "{cat}=\"{}\"", escape_double_quoted(val))
        } else {
            writeln!(out, "{cat}={val}")
        };
        if res.is_err() {
            return 1;
        }
    }

    if writeln!(out, "LC_ALL={lc_all}").is_err() {
        return 1;
    }
    0
}

fn collect_all_locales(locale_dir: &Path) -> Vec<String> {
    let mut locales = BTreeSet::new();
    locales.insert("C".to_string());
    locales.insert("C.utf8".to_string());
    locales.insert("POSIX".to_string());

    if let Ok(entries) = fs::read_dir(locale_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == "locale-archive" || name_str.starts_with('.') {
                continue;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                locales.insert(name_str.into_owned());
            }
        }
    }

    locales.into_iter().collect()
}

fn write_all_locales<W: Write>(out: &mut W, locale_dir: &Path) -> i32 {
    for loc in collect_all_locales(locale_dir) {
        if writeln!(out, "{loc}").is_err() {
            return 1;
        }
    }
    0
}

fn collect_all_charmaps(charmaps_dir: &Path) -> Vec<String> {
    let mut maps = BTreeSet::new();
    maps.insert("ANSI_X3.4-1968".to_string());
    maps.insert("UTF-8".to_string());

    if let Ok(entries) = fs::read_dir(charmaps_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let stripped = name_str.strip_suffix(".gz").unwrap_or(&name_str);
            if !stripped.is_empty() {
                maps.insert(stripped.to_string());
            }
        }
    }

    maps.into_iter().collect()
}

fn write_all_charmaps<W: Write>(out: &mut W, charmaps_dir: &Path) -> i32 {
    for map in collect_all_charmaps(charmaps_dir) {
        if writeln!(out, "{map}").is_err() {
            return 1;
        }
    }
    0
}

/// Infer the active character encoding from the effective `LC_CTYPE` locale string.
fn detect_charmap(lc_ctype: &str) -> String {
    let without_modifier = lc_ctype.split('@').next().unwrap_or(lc_ctype);
    if let Some((_, codeset)) = without_modifier.split_once('.')
        && !codeset.is_empty()
    {
        let lower = codeset.to_ascii_lowercase();
        return match lower.as_str() {
            "utf-8" | "utf8" => "UTF-8".to_string(),
            "ascii" | "us-ascii" | "ansi_x3.4-1968" => "ANSI_X3.4-1968".to_string(),
            _ => codeset.to_ascii_uppercase(),
        };
    }
    "ANSI_X3.4-1968".to_string()
}

fn build_keywords(env: &LocaleEnv) -> Vec<KeywordEntry> {
    let charmap = env.charmap();
    let mb_cur_max = if charmap == "UTF-8" { 4 } else { 1 };

    let s = |cat: &'static str, name: &'static str, val: &str| KeywordEntry {
        category: cat,
        name,
        value: KeywordValue::Str(val.to_string()),
    };
    let n = |cat: &'static str, name: &'static str, val: i64| KeywordEntry {
        category: cat,
        name,
        value: KeywordValue::Int(val),
    };

    vec![
        // LC_CTYPE
        s("LC_CTYPE", "charmap", &charmap),
        n("LC_CTYPE", "mb_cur_max", mb_cur_max),
        // LC_NUMERIC
        s("LC_NUMERIC", "decimal_point", "."),
        s("LC_NUMERIC", "thousands_sep", ""),
        n("LC_NUMERIC", "grouping", -1),
        // LC_TIME
        s("LC_TIME", "abday", "Sun;Mon;Tue;Wed;Thu;Fri;Sat"),
        s(
            "LC_TIME",
            "day",
            "Sunday;Monday;Tuesday;Wednesday;Thursday;Friday;Saturday",
        ),
        s(
            "LC_TIME",
            "abmon",
            "Jan;Feb;Mar;Apr;May;Jun;Jul;Aug;Sep;Oct;Nov;Dec",
        ),
        s(
            "LC_TIME",
            "mon",
            "January;February;March;April;May;June;July;August;September;October;November;December",
        ),
        s("LC_TIME", "am_pm", "AM;PM"),
        s("LC_TIME", "d_t_fmt", "%a %b %e %H:%M:%S %Y"),
        s("LC_TIME", "d_fmt", "%m/%d/%y"),
        s("LC_TIME", "t_fmt", "%H:%M:%S"),
        s("LC_TIME", "t_fmt_ampm", "%I:%M:%S %p"),
        s("LC_TIME", "era", ""),
        s("LC_TIME", "era_d_fmt", ""),
        s("LC_TIME", "era_t_fmt", ""),
        s("LC_TIME", "era_d_t_fmt", ""),
        s("LC_TIME", "alt_digits", ""),
        // LC_COLLATE
        n("LC_COLLATE", "collate-nrules", 0),
        // LC_MONETARY
        s("LC_MONETARY", "int_curr_symbol", ""),
        s("LC_MONETARY", "currency_symbol", ""),
        s("LC_MONETARY", "mon_decimal_point", ""),
        s("LC_MONETARY", "mon_thousands_sep", ""),
        n("LC_MONETARY", "mon_grouping", -1),
        s("LC_MONETARY", "positive_sign", ""),
        s("LC_MONETARY", "negative_sign", ""),
        n("LC_MONETARY", "int_frac_digits", 127),
        n("LC_MONETARY", "frac_digits", 127),
        n("LC_MONETARY", "p_cs_precedes", 127),
        n("LC_MONETARY", "p_sep_by_space", 127),
        n("LC_MONETARY", "n_cs_precedes", 127),
        n("LC_MONETARY", "n_sep_by_space", 127),
        n("LC_MONETARY", "p_sign_posn", 127),
        n("LC_MONETARY", "n_sign_posn", 127),
        // LC_MESSAGES
        s("LC_MESSAGES", "yesexpr", "^[yY]"),
        s("LC_MESSAGES", "noexpr", "^[nN]"),
        s("LC_MESSAGES", "yesstr", ""),
        s("LC_MESSAGES", "nostr", ""),
        // LC_PAPER
        n("LC_PAPER", "height", 279),
        n("LC_PAPER", "width", 216),
        // LC_NAME
        s("LC_NAME", "name_fmt", "%p%t%g%t%m%t%f"),
        // LC_ADDRESS
        s(
            "LC_ADDRESS",
            "postal_fmt",
            "%a%N%f%N%d%N%b%N%s %h %e %r%N%C-%z %T%N%c%N",
        ),
        // LC_TELEPHONE
        s("LC_TELEPHONE", "tel_int_fmt", "+%c %a %l"),
        // LC_MEASUREMENT
        n("LC_MEASUREMENT", "measurement", 1),
        // LC_IDENTIFICATION
        s("LC_IDENTIFICATION", "title", ""),
        s("LC_IDENTIFICATION", "source", ""),
        s("LC_IDENTIFICATION", "address", ""),
        s("LC_IDENTIFICATION", "contact", ""),
        s("LC_IDENTIFICATION", "email", ""),
        s("LC_IDENTIFICATION", "tel", ""),
        s("LC_IDENTIFICATION", "fax", ""),
        s("LC_IDENTIFICATION", "language", ""),
        s("LC_IDENTIFICATION", "territory", ""),
        s("LC_IDENTIFICATION", "audience", ""),
        s("LC_IDENTIFICATION", "application", ""),
        s("LC_IDENTIFICATION", "abbreviation", ""),
        s("LC_IDENTIFICATION", "revision", ""),
        s("LC_IDENTIFICATION", "date", ""),
    ]
}

fn write_queries<W: Write>(out: &mut W, env: &LocaleEnv, opts: &Options) -> i32 {
    let keywords = build_keywords(env);
    let mut exit_code = 0;
    let mut last_category: Option<&str> = None;

    for name in &opts.names {
        if CATEGORIES.contains(&name.as_str()) {
            if opts.category_name && writeln!(out, "{name}").is_err() {
                return 1;
            }
            last_category = Some(name.as_str());
            for entry in keywords.iter().filter(|e| e.category == name) {
                if write_keyword_entry(out, entry, opts.keyword_name).is_err() {
                    return 1;
                }
            }
        } else if let Some(entry) = keywords.iter().find(|e| e.name == name) {
            if opts.category_name && last_category != Some(entry.category) {
                if writeln!(out, "{}", entry.category).is_err() {
                    return 1;
                }
                last_category = Some(entry.category);
            }
            if write_keyword_entry(out, entry, opts.keyword_name).is_err() {
                return 1;
            }
        } else {
            eprintln!("locale: unknown name \"{name}\"");
            exit_code = 1;
        }
    }

    exit_code
}

fn write_keyword_entry<W: Write>(
    out: &mut W,
    entry: &KeywordEntry,
    show_keyword: bool,
) -> io::Result<()> {
    match &entry.value {
        KeywordValue::Str(val) => {
            if show_keyword {
                writeln!(out, "{}=\"{}\"", entry.name, escape_double_quoted(val))
            } else {
                writeln!(out, "{val}")
            }
        }
        KeywordValue::Int(val) => {
            if show_keyword {
                writeln!(out, "{}={val}", entry.name)
            } else {
                writeln!(out, "{val}")
            }
        }
    }
}

fn escape_double_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_locale_precedence_and_quoting() {
        // Default: all unset -> POSIX quoted
        let env = LocaleEnv::from_pairs(&[]);
        let mut buf = Vec::new();
        assert_eq!(write_current_locale(&mut buf, &env), 0);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.starts_with("LANG=\nLANGUAGE=\nLC_CTYPE=\"POSIX\"\n"));
        assert!(out.ends_with("LC_ALL=\n"));

        // LANG set, LC_NUMERIC explicitly overridden
        let env = LocaleEnv::from_pairs(&[("LANG", "C.UTF-8"), ("LC_NUMERIC", "POSIX")]);
        let mut buf = Vec::new();
        assert_eq!(write_current_locale(&mut buf, &env), 0);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("LANG=C.UTF-8\n"));
        assert!(out.contains("LC_CTYPE=\"C.UTF-8\"\n"));
        assert!(out.contains("LC_NUMERIC=POSIX\n"));
        assert!(out.contains("LC_ALL=\n"));

        // LC_ALL overrides everything and quotes all categories
        let env = LocaleEnv::from_pairs(&[
            ("LANG", "en_US.UTF-8"),
            ("LC_NUMERIC", "de_DE.UTF-8"),
            ("LC_ALL", "C"),
        ]);
        let mut buf = Vec::new();
        assert_eq!(write_current_locale(&mut buf, &env), 0);
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("LANG=en_US.UTF-8\n"));
        assert!(out.contains("LC_CTYPE=\"C\"\n"));
        assert!(out.contains("LC_NUMERIC=\"C\"\n"));
        assert!(out.contains("LC_ALL=C\n"));
    }

    #[test]
    fn charmap_detection_handles_common_locales() {
        assert_eq!(detect_charmap("C.UTF-8"), "UTF-8");
        assert_eq!(detect_charmap("en_US.utf8"), "UTF-8");
        assert_eq!(detect_charmap("zh_CN.UTF-8@euro"), "UTF-8");
        assert_eq!(detect_charmap("C"), "ANSI_X3.4-1968");
        assert_eq!(detect_charmap("POSIX"), "ANSI_X3.4-1968");
        assert_eq!(detect_charmap("en_US.ISO-8859-1"), "ISO-8859-1");
        assert_eq!(detect_charmap("en_US.us-ascii"), "ANSI_X3.4-1968");
    }

    #[test]
    fn query_keywords_and_categories() {
        let env = LocaleEnv::from_pairs(&[("LANG", "C.UTF-8")]);
        let opts = Options {
            category_name: true,
            keyword_name: true,
            names: vec!["charmap".to_string(), "decimal_point".to_string()],
            ..Default::default()
        };
        let mut buf = Vec::new();
        assert_eq!(write_queries(&mut buf, &env, &opts), 0);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "LC_CTYPE\ncharmap=\"UTF-8\"\nLC_NUMERIC\ndecimal_point=\".\"\n"
        );
    }

    #[test]
    fn collect_locales_and_charmaps_from_custom_dirs() {
        let tmp = std::env::temp_dir().join(format!(
            "rustbox-locale-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let loc_dir = tmp.join("locale");
        let cm_dir = tmp.join("charmaps");
        fs::create_dir_all(loc_dir.join("en_US.utf8")).unwrap();
        fs::write(loc_dir.join("locale-archive"), b"").unwrap();
        fs::create_dir_all(&cm_dir).unwrap();
        fs::write(cm_dir.join("ISO-8859-1.gz"), b"").unwrap();

        let locales = collect_all_locales(&loc_dir);
        assert!(locales.contains(&"C".to_string()));
        assert!(locales.contains(&"C.utf8".to_string()));
        assert!(locales.contains(&"POSIX".to_string()));
        assert!(locales.contains(&"en_US.utf8".to_string()));
        assert!(!locales.contains(&"locale-archive".to_string()));

        let charmaps = collect_all_charmaps(&cm_dir);
        assert!(charmaps.contains(&"UTF-8".to_string()));
        assert!(charmaps.contains(&"ANSI_X3.4-1968".to_string()));
        assert!(charmaps.contains(&"ISO-8859-1".to_string()));

        let _ = fs::remove_dir_all(&tmp);
    }
}
