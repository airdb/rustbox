//! systemd `.service` unit file discovery, parsing, and `EnvironmentFile=` loading.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::SvcConfig;

pub(super) const UNIT_SEARCH_DIRS: &[&str] = &[
    "etc/systemd/system",
    "lib/systemd/system",
    "usr/lib/systemd/system",
];

/// Parsed subset of a systemd `[Unit]` + `[Service]` + `[Install]` file.
#[derive(Debug, Clone, Default)]
pub struct ServiceUnit {
    pub name: String,
    pub path: PathBuf,
    pub description: String,
    pub documentation: Vec<String>,
    pub service_type: String,
    pub exec_start_pre: Vec<String>,
    pub exec_start: Option<String>,
    pub exec_stop: Option<String>,
    pub exec_reload: Option<String>,
    pub pid_file: Option<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub environment: Vec<(String, String)>,
    pub environment_files: Vec<String>,
    pub wanted_by: Vec<String>,
}

/// Discover all `.service` units and `/etc/init.d/*` scripts under `cfg.root`.
pub(super) fn discover_units(cfg: &SvcConfig) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();

    for dir_rel in UNIT_SEARCH_DIRS {
        let dir = cfg.path(dir_rel);
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if let Some(stem) = s.strip_suffix(".service")
                && !stem.ends_with('@')
                && !map.contains_key(stem)
            {
                let desc = fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|t| parse_service_unit(stem, entry.path(), &t))
                    .map(|u| u.description)
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| stem.to_string());
                map.insert(stem.to_string(), desc);
            }
        }
    }

    let init_dir = cfg.path("etc/init.d");
    if let Ok(rd) = fs::read_dir(&init_dir) {
        for entry in rd.flatten() {
            if !entry.path().is_file() {
                continue;
            }
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if !s.starts_with('.') && s != "README" && s != "rcS" && !map.contains_key(s.as_ref()) {
                map.insert(s.to_string(), format!("SysV init script ({s})"));
            }
        }
    }

    map
}

pub(super) fn load_service_unit(cfg: &SvcConfig, name: &str) -> Option<ServiceUnit> {
    let file_name = format!("{name}.service");
    for dir_rel in UNIT_SEARCH_DIRS {
        let p = cfg.path(dir_rel).join(&file_name);
        if p.is_file()
            && let Ok(text) = fs::read_to_string(&p)
        {
            return parse_service_unit(name, p, &text);
        }
    }
    None
}

/// Compute the symlink target path inside the target rootfs (stripping any `--root` prefix).
pub(super) fn unit_symlink_target(cfg: &SvcConfig, unit_path: &Path) -> PathBuf {
    if cfg.root == Path::new("/") {
        return unit_path.to_path_buf();
    }
    match unit_path.strip_prefix(&cfg.root) {
        Ok(rel) => Path::new("/").join(rel),
        Err(_) => unit_path.to_path_buf(),
    }
}

/// Parse a systemd `.service` INI file into a [`ServiceUnit`].
pub fn parse_service_unit(name: &str, path: PathBuf, content: &str) -> Option<ServiceUnit> {
    let mut unit = ServiceUnit {
        name: name.to_string(),
        path,
        service_type: "simple".to_string(),
        ..Default::default()
    };

    let mut section = String::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].to_string();
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        match (section.as_str(), key) {
            ("Unit", "Description") => unit.description = val.to_string(),
            ("Unit", "Documentation") => {
                for doc in val.split_whitespace() {
                    if !doc.is_empty() {
                        unit.documentation.push(doc.to_string());
                    }
                }
            }
            ("Service", "Type") => unit.service_type = val.to_string(),
            ("Service", "ExecStartPre") => {
                if !val.is_empty() {
                    unit.exec_start_pre.push(val.to_string());
                }
            }
            ("Service", "ExecStart") => {
                if !val.is_empty() {
                    unit.exec_start = Some(val.to_string());
                }
            }
            ("Service", "ExecStop") => {
                if !val.is_empty() {
                    unit.exec_stop = Some(val.to_string());
                }
            }
            ("Service", "ExecReload") => {
                if !val.is_empty() {
                    unit.exec_reload = Some(val.to_string());
                }
            }
            ("Service", "PIDFile") => unit.pid_file = Some(val.to_string()),
            ("Service", "WorkingDirectory") => unit.working_dir = Some(val.to_string()),
            ("Service", "User") => {
                if !val.is_empty() {
                    unit.user = Some(val.to_string());
                }
            }
            ("Service", "Group") => {
                if !val.is_empty() {
                    unit.group = Some(val.to_string());
                }
            }
            ("Service", "Environment") => {
                for pair in parse_env_assignments(val) {
                    unit.environment.push(pair);
                }
            }
            ("Service", "EnvironmentFile") => {
                if !val.is_empty() {
                    unit.environment_files.push(val.to_string());
                }
            }
            ("Install", "WantedBy") => {
                for target in val.split_whitespace() {
                    if !target.is_empty() {
                        unit.wanted_by.push(target.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    Some(unit)
}

fn parse_env_assignments(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let trimmed = raw.trim().trim_matches('"');
    for token in trimmed.split_whitespace() {
        let clean = token.trim_matches('"');
        if let Some((k, v)) = clean.split_once('=') {
            out.push((k.to_string(), v.trim_matches('"').to_string()));
        }
    }
    out
}

/// Parse `KEY=VALUE` lines from a systemd `EnvironmentFile=`.
pub(super) fn parse_environment_file_content(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim).unwrap_or(line);
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let mut val = val.trim();
        if val.len() >= 2
            && ((val.starts_with('"') && val.ends_with('"'))
                || (val.starts_with('\'') && val.ends_with('\'')))
        {
            val = &val[1..val.len() - 1];
        }
        out.push((key.to_string(), val.to_string()));
    }
    out
}

/// Resolve all environment variables for `unit` (`EnvironmentFile=` first, then `Environment=`).
pub(super) fn load_unit_environment(
    cfg: &SvcConfig,
    unit: &ServiceUnit,
) -> io::Result<Vec<(String, String)>> {
    let mut vars = Vec::new();
    for spec in &unit.environment_files {
        let (ignore_missing, raw_path) = match spec.trim().strip_prefix('-') {
            Some(rest) => (true, rest.trim()),
            None => (false, spec.trim()),
        };
        if raw_path.is_empty() {
            continue;
        }
        let full_path = cfg.path(raw_path);
        match fs::read_to_string(&full_path) {
            Ok(content) => vars.extend(parse_environment_file_content(&content)),
            Err(err) if ignore_missing && err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("EnvironmentFile '{}': {err}", full_path.display()),
                ));
            }
        }
    }
    vars.extend(unit.environment.iter().cloned());
    Ok(vars)
}

/// Strip systemd `ExecStart=` prefix modifiers (`-`, `@`, `+`, `!`, `:`).
pub(super) fn strip_exec_prefix(raw: &str) -> (bool, &str) {
    let mut s = raw.trim();
    let mut ignore_err = false;
    loop {
        if let Some(rest) = s.strip_prefix('-') {
            ignore_err = true;
            s = rest;
        } else if let Some(rest) = s
            .strip_prefix('@')
            .or_else(|| s.strip_prefix('+'))
            .or_else(|| s.strip_prefix('!'))
            .or_else(|| s.strip_prefix(':'))
        {
            s = rest;
        } else {
            break;
        }
    }
    (ignore_err, s.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_systemd_service_unit() {
        let sample = r#"
[Unit]
Description=A high performance web server
Documentation=man:nginx(8) https://nginx.org/en/docs/

[Service]
Type=forking
User=www-data
Group=www-data
PIDFile=/run/nginx.pid
EnvironmentFile=-/etc/default/nginx
ExecStartPre=-/usr/sbin/nginx -t
ExecStart=/usr/sbin/nginx -g 'daemon on;'
ExecReload=/usr/sbin/nginx -s reload
ExecStop=/usr/sbin/nginx -s quit
Environment="FOO=bar"
"#;
        let unit =
            parse_service_unit("nginx", PathBuf::from("/lib/systemd/system/nginx.service"), sample)
                .unwrap();
        assert_eq!(unit.description, "A high performance web server");
        assert_eq!(
            unit.documentation,
            vec!["man:nginx(8)", "https://nginx.org/en/docs/"]
        );
        assert_eq!(unit.service_type, "forking");
        assert_eq!(unit.user.as_deref(), Some("www-data"));
        assert_eq!(unit.group.as_deref(), Some("www-data"));
        assert_eq!(unit.pid_file.as_deref(), Some("/run/nginx.pid"));
        assert_eq!(unit.environment_files, vec!["-/etc/default/nginx"]);
        assert_eq!(unit.exec_start_pre, vec!["-/usr/sbin/nginx -t"]);
        assert_eq!(
            unit.exec_start.as_deref(),
            Some("/usr/sbin/nginx -g 'daemon on;'")
        );
        assert_eq!(
            unit.environment,
            vec![("FOO".to_string(), "bar".to_string())]
        );

        let (ignore, cmd) = strip_exec_prefix("-/usr/sbin/nginx -t");
        assert!(ignore);
        assert_eq!(cmd, "/usr/sbin/nginx -t");
    }

    #[test]
    fn parses_environment_file_lines_and_strips_quotes() {
        let content = "\
# comment
; another comment
APP_MODE=production
APP_TITLE=\"Hello World\"
export SINGLE='value'
INVALID_LINE
";
        assert_eq!(
            parse_environment_file_content(content),
            vec![
                ("APP_MODE".to_string(), "production".to_string()),
                ("APP_TITLE".to_string(), "Hello World".to_string()),
                ("SINGLE".to_string(), "value".to_string()),
            ]
        );
    }

    #[test]
    fn unit_symlink_target_strips_custom_root_prefix() {
        let cfg = SvcConfig {
            root: PathBuf::from("/tmp/staging-rootfs"),
        };
        let target = unit_symlink_target(
            &cfg,
            Path::new("/tmp/staging-rootfs/lib/systemd/system/nginx.service"),
        );
        assert_eq!(target, PathBuf::from("/lib/systemd/system/nginx.service"));

        let live_cfg = SvcConfig {
            root: PathBuf::from("/"),
        };
        assert_eq!(
            unit_symlink_target(&live_cfg, Path::new("/etc/systemd/system/app.service")),
            PathBuf::from("/etc/systemd/system/app.service")
        );
    }
}
