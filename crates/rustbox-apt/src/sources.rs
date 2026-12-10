//! APT repository source configuration parser (`sources.list` & Deb822 `.sources`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::AptConfig;
use crate::deb822::parse_stanzas;

/// A single configured `deb` repository entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEntry {
    /// Base repository URL (without trailing slash), e.g. `https://deb.debian.org/debian`.
    pub uri: String,
    /// Distribution suite (e.g. `bookworm`, `noble`, or `./` for flat repos).
    pub suite: String,
    /// Components (e.g. `["main", "contrib"]`). Empty for flat repositories (`suite` ends with `/`).
    pub components: Vec<String>,
    /// Optional architecture restriction from `[arch=...]`.
    pub arches: Vec<String>,
    /// Optional explicit keyring file paths from `[signed-by=...]` / `Signed-By:`.
    pub signed_by: Vec<PathBuf>,
    /// Whether `[trusted=yes]` / `Trusted: yes` disables PGP verification for this repo.
    pub trusted: bool,
}

impl SourceEntry {
    /// Returns `true` if this entry applies to `arch`.
    pub fn matches_arch(&self, arch: &str) -> bool {
        self.arches.is_empty() || self.arches.iter().any(|a| a == arch)
    }

    /// Returns `true` if this is a flat APT repository (suite ends with `/`).
    pub fn is_flat(&self) -> bool {
        self.suite.ends_with('/')
    }
}

/// Load all configured `deb` sources from `/etc/apt/sources.list` and `/etc/apt/sources.list.d/`.
pub fn load_sources(config: &AptConfig) -> io::Result<Vec<SourceEntry>> {
    let mut entries = Vec::new();

    let main_list = config.sources_list();
    if main_list.exists() {
        let text = fs::read_to_string(&main_list)?;
        entries.extend(parse_one_line_sources(&text));
    }

    let list_dir = config.sources_list_dir();
    if list_dir.is_dir() {
        let mut paths: Vec<_> = fs::read_dir(&list_dir)?
            .filter_map(|e| e.ok().map(|d| d.path()))
            .collect();
        paths.sort();

        for path in paths {
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            match ext {
                "list" => {
                    if let Ok(text) = fs::read_to_string(&path) {
                        entries.extend(parse_one_line_sources(&text));
                    }
                }
                "sources" => {
                    if let Ok(text) = fs::read_to_string(&path) {
                        entries.extend(parse_deb822_sources(&text));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(entries)
}

/// Parse traditional one-line `sources.list` entries.
pub fn parse_one_line_sources(content: &str) -> Vec<SourceEntry> {
    let mut entries = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }

        // Only handle binary `deb` repositories (skip `deb-src`).
        let Some(rest) = line
            .strip_prefix("deb ")
            .or_else(|| line.strip_prefix("deb\t"))
        else {
            continue;
        };

        let rest = rest.trim_start();
        let (opts, after_opts) = if let Some(after_open) = rest.strip_prefix('[') {
            if let Some((opts_str, tail)) = after_open.split_once(']') {
                (parse_bracket_opts(opts_str), tail.trim_start())
            } else {
                continue;
            }
        } else {
            (BracketOpts::default(), rest)
        };

        let tokens: Vec<&str> = after_opts.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }

        let uri = tokens[0].trim_end_matches('/').to_string();
        let suite = tokens[1].to_string();
        let components: Vec<String> = tokens[2..].iter().map(|s| (*s).to_string()).collect();

        entries.push(SourceEntry {
            uri,
            suite,
            components,
            arches: opts.arches,
            signed_by: opts.signed_by,
            trusted: opts.trusted,
        });
    }

    entries
}

/// Parse modern Deb822 `.sources` files (used by Debian 12+ and Ubuntu 24.04+).
pub fn parse_deb822_sources(content: &str) -> Vec<SourceEntry> {
    let mut entries = Vec::new();

    for stanza in parse_stanzas(content) {
        if stanza
            .get("Enabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("no"))
        {
            continue;
        }
        let types = stanza.get("Types").unwrap_or("");
        if !types.split_whitespace().any(|t| t == "deb") {
            continue;
        }
        let uris: Vec<&str> = stanza
            .get("URIs")
            .map(|v| v.split_whitespace().collect())
            .unwrap_or_default();
        let suites: Vec<&str> = stanza
            .get("Suites")
            .map(|v| v.split_whitespace().collect())
            .unwrap_or_default();
        let components: Vec<String> = stanza
            .get("Components")
            .map(|v| v.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let arches: Vec<String> = stanza
            .get("Architectures")
            .map(|v| v.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        let signed_by: Vec<PathBuf> = stanza
            .get("Signed-By")
            .filter(|v| !v.contains("-----BEGIN PGP"))
            .map(|v| {
                v.split(|c: char| c.is_ascii_whitespace() || c == ',')
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let trusted = stanza
            .get("Trusted")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("yes"));

        for uri in &uris {
            for suite in &suites {
                entries.push(SourceEntry {
                    uri: uri.trim_end_matches('/').to_string(),
                    suite: (*suite).to_string(),
                    components: components.clone(),
                    arches: arches.clone(),
                    signed_by: signed_by.clone(),
                    trusted,
                });
            }
        }
    }

    entries
}

#[derive(Default)]
struct BracketOpts {
    arches: Vec<String>,
    signed_by: Vec<PathBuf>,
    trusted: bool,
}

fn parse_bracket_opts(opts: &str) -> BracketOpts {
    let mut parsed = BracketOpts::default();
    for tok in opts.split_whitespace() {
        if let Some(val) = tok.strip_prefix("arch=") {
            parsed
                .arches
                .extend(val.split(',').filter(|s| !s.is_empty()).map(str::to_string));
        } else if let Some(val) = tok.strip_prefix("signed-by=") {
            parsed
                .signed_by
                .extend(val.split(',').filter(|s| !s.is_empty()).map(PathBuf::from));
        } else if let Some(val) = tok.strip_prefix("trusted=") {
            parsed.trusted = val.eq_ignore_ascii_case("yes");
        }
    }
    parsed
}

/// Sanitize a URL/component string into a safe filename under `/var/lib/apt/lists/`.
pub fn sanitize_list_name(uri: &str, suite: &str, component: Option<&str>, arch: &str) -> String {
    let stripped = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("http://"))
        .unwrap_or(uri);
    let base = match component {
        Some(c) => format!("{stripped}_dists_{suite}_{c}_binary-{arch}_Packages"),
        None => format!("{stripped}_{suite}_Packages"),
    };
    sanitize_filename(&base)
}

/// Sanitize a Contents index filename under `/var/lib/apt/lists/` while preserving `.gz`/`.xz`.
pub fn sanitize_contents_name(uri: &str, suite: &str, rel_path: &str) -> String {
    let stripped = uri
        .strip_prefix("https://")
        .or_else(|| uri.strip_prefix("http://"))
        .unwrap_or(uri);
    let base = format!("{stripped}_dists_{suite}_{rel_path}");
    sanitize_filename(&base)
}

fn sanitize_filename(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Check if a path is an existing local `.deb` file argument.
pub fn is_local_deb_arg(arg: &str) -> bool {
    (arg.starts_with('/') || arg.starts_with("./") || arg.starts_with("../") || arg.ends_with(".deb"))
        && Path::new(arg).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_classic_and_deb822_sources() {
        let classic = "\
            # comment
            deb http://deb.debian.org/debian/ bookworm main contrib
            deb [arch=amd64,arm64 signed-by=/etc/apt/key.gpg] https://mirror.example/debian bookworm-updates main
            deb-src http://deb.debian.org/debian bookworm main
            deb http://localhost:8080/repo ./
        ";
        let list = parse_one_line_sources(classic);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].uri, "http://deb.debian.org/debian");
        assert_eq!(list[0].suite, "bookworm");
        assert_eq!(list[0].components, vec!["main", "contrib"]);
        assert_eq!(list[1].arches, vec!["amd64", "arm64"]);
        assert_eq!(list[1].signed_by, vec![PathBuf::from("/etc/apt/key.gpg")]);
        assert!(!list[1].trusted);
        assert!(list[2].is_flat());

        let deb822 = "\
Types: deb deb-src
URIs: https://deb.debian.org/debian
Suites: bookworm bookworm-updates
Components: main
";
        let modern = parse_deb822_sources(deb822);
        assert_eq!(modern.len(), 2);
        assert_eq!(modern[0].suite, "bookworm");
        assert_eq!(modern[1].suite, "bookworm-updates");
    }
}
