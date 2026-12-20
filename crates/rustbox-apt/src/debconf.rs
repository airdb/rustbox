//! Zero-Perl pure-Rust noninteractive `debconf` frontend for `rustbox-apt`.
//!
//! Debian maintainer scripts (`debconf.postinst`, `libc6.postinst`,
//! `iproute2.postinst`, `tzdata.postinst`, etc.) source
//! `/usr/share/debconf/confmodule`, which normally re-execs
//! `/usr/share/debconf/frontend` (`#!/usr/bin/perl -w`).
//!
//! On minimal RustBox systems without `perl-base`, `run_maint_script` detects
//! scripts that reference `debconf/confmodule` and runs them directly under
//! this in-process frontend with `DEBIAN_HAS_FRONTEND=1`. Because
//! `DEBIAN_HAS_FRONTEND` is already set, `confmodule` skips `exec .../frontend`
//! and speaks the standard line-oriented debconf protocol over fd 3 (stdout)
//! and fd 0 (stdin).

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use crate::deb822::{Stanza, parse_stanzas};

/// In-memory noninteractive debconf state for a single maintainer script run.
#[derive(Debug, Default)]
pub(crate) struct DebconfSession {
    /// Current question values (`question -> value`).
    values: HashMap<String, String>,
    /// Question flags (`(question, flag) -> value`).
    flags: HashMap<(String, String), String>,
    /// Template stanzas loaded from `<pkg>.templates` or `X_LOADTEMPLATEFILE`.
    templates: HashMap<String, Stanza>,
}

/// Result of handling a single line read from the maintainer script's stdout.
#[derive(Debug, PartialEq, Eq)]
enum LineAction {
    /// Send this debconf protocol response line to the child's stdin.
    Reply(String),
    /// `STOP` command: no reply, close protocol channel.
    Stop,
    /// Not a debconf command (e.g. normal stdout before `confmodule` or after `db_stop`).
    PassThrough,
}

impl DebconfSession {
    /// Load default values and metadata from a Debian `.templates` file (best-effort).
    pub(crate) fn load_templates_file(&mut self, path: &Path) {
        let Ok(content) = fs::read_to_string(path) else {
            return;
        };
        for stanza in parse_stanzas(&content) {
            let Some(name) = stanza.get("Template").map(str::trim) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            if let Some(default_val) = stanza.get("Default") {
                self.values
                    .entry(name.to_string())
                    .or_insert_with(|| default_val.to_string());
            }
            self.templates.insert(name.to_string(), stanza);
        }
    }

    /// Process one line from the script's protocol pipe.
    fn handle_line(&mut self, raw_line: &str) -> LineAction {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let mut parts = line.splitn(2, [' ', '\t']);
        let verb = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim_start_matches([' ', '\t']);

        match verb.to_ascii_uppercase().as_str() {
            "VERSION" => LineAction::Reply("0 2.0".to_string()),
            "CAPB" => LineAction::Reply("0".to_string()),
            "SETTITLE" | "TITLE" | "BEGINBLOCK" | "ENDBLOCK" | "CLEAR" | "PREVIOUS_MODULE"
            | "PROGRESS" | "INFO" | "DATA" | "SUBST" => LineAction::Reply("0".to_string()),
            "INPUT" => LineAction::Reply("30 question skipped".to_string()),
            "GO" => LineAction::Reply("0 ok".to_string()),
            "GET" => {
                let q = rest.split_whitespace().next().unwrap_or("");
                let val = self.values.get(q).cloned().unwrap_or_default();
                LineAction::Reply(format!("0 {val}"))
            }
            "SET" => {
                let mut sp = rest.splitn(2, [' ', '\t']);
                let q = sp.next().unwrap_or("");
                let val = sp.next().unwrap_or("").trim_start_matches([' ', '\t']);
                if !q.is_empty() {
                    self.values.insert(q.to_string(), val.to_string());
                }
                LineAction::Reply("0 value set".to_string())
            }
            "RESET" => {
                let q = rest.split_whitespace().next().unwrap_or("");
                if let Some(default_val) = self
                    .templates
                    .get(q)
                    .and_then(|s| s.get("Default"))
                    .map(str::to_string)
                {
                    self.values.insert(q.to_string(), default_val);
                } else {
                    self.values.remove(q);
                }
                LineAction::Reply("0".to_string())
            }
            "FGET" => {
                let mut sp = rest.split_whitespace();
                let q = sp.next().unwrap_or("");
                let flag = sp.next().unwrap_or("");
                let val = self
                    .flags
                    .get(&(q.to_string(), flag.to_string()))
                    .cloned()
                    .unwrap_or_else(|| "false".to_string());
                LineAction::Reply(format!("0 {val}"))
            }
            "FSET" => {
                let mut sp = rest.split_whitespace();
                let q = sp.next().unwrap_or("");
                let flag = sp.next().unwrap_or("");
                let val = sp.next().unwrap_or("false");
                if !q.is_empty() && !flag.is_empty() {
                    self.flags
                        .insert((q.to_string(), flag.to_string()), val.to_string());
                }
                LineAction::Reply(format!("0 {val}"))
            }
            "METAGET" => {
                let mut sp = rest.split_whitespace();
                let q = sp.next().unwrap_or("");
                let field = sp.next().unwrap_or("");
                let val = self
                    .templates
                    .get(q)
                    .and_then(|s| s.get(field))
                    .unwrap_or("");
                LineAction::Reply(format!("0 {val}"))
            }
            "REGISTER" => {
                let mut sp = rest.split_whitespace();
                let tmpl = sp.next().unwrap_or("");
                let q = sp.next().unwrap_or("");
                if !tmpl.is_empty()
                    && !q.is_empty()
                    && let Some(stanza) = self.templates.get(tmpl).cloned()
                {
                    if let Some(def) = stanza.get("Default") {
                        self.values
                            .entry(q.to_string())
                            .or_insert_with(|| def.to_string());
                    }
                    self.templates.insert(q.to_string(), stanza);
                }
                LineAction::Reply("0".to_string())
            }
            "UNREGISTER" => {
                let q = rest.split_whitespace().next().unwrap_or("");
                self.values.remove(q);
                self.templates.remove(q);
                LineAction::Reply("0".to_string())
            }
            "PURGE" => {
                self.values.clear();
                self.flags.clear();
                LineAction::Reply("0".to_string())
            }
            "EXIST" => {
                let q = rest.split_whitespace().next().unwrap_or("");
                let exists = self.values.contains_key(q) || self.templates.contains_key(q);
                LineAction::Reply(if exists {
                    "0 true".to_string()
                } else {
                    "0 false".to_string()
                })
            }
            "X_LOADTEMPLATEFILE" => {
                let file = rest.split_whitespace().next().unwrap_or("");
                if !file.is_empty() {
                    self.load_templates_file(Path::new(file));
                }
                LineAction::Reply("0".to_string())
            }
            "STOP" => LineAction::Stop,
            _ => LineAction::PassThrough,
        }
    }
}

/// Returns `true` if `script_path` references `debconf/confmodule` and the
/// system does not have `/usr/bin/perl` to run upstream Debian's Perl frontend.
pub(crate) fn should_use_builtin_frontend(script_path: &Path) -> bool {
    if Path::new("/usr/bin/perl").exists() {
        return false;
    }
    fs::read_to_string(script_path)
        .map(|body| body.contains("debconf/confmodule"))
        .unwrap_or(false)
}

/// Run a configured `/bin/sh` maintainer script command under the pure-Rust
/// noninteractive debconf frontend.
pub(crate) fn run_with_debconf_frontend(
    mut cmd: Command,
    templates_path: Option<&Path>,
) -> io::Result<ExitStatus> {
    let mut session = DebconfSession::default();
    if let Some(tpath) = templates_path {
        session.load_templates_file(tpath);
    }

    let mut child = cmd
        .env("DEBIAN_HAS_FRONTEND", "1")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;

    let mut child_stdin = child.stdin.take();
    let Some(child_stdout) = child.stdout.take() else {
        return child.wait();
    };

    let mut reader = BufReader::new(child_stdout);
    let mut line = String::new();
    let mut host_stdout = io::stdout();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        match session.handle_line(&line) {
            LineAction::Reply(resp) => {
                if let Some(ref mut stdin) = child_stdin
                    && (writeln!(stdin, "{resp}").is_err() || stdin.flush().is_err())
                {
                    break;
                }
            }
            LineAction::Stop => {
                // Close stdin so the child knows the protocol session ended.
                drop(child_stdin.take());
                // Forward any remaining post-db_stop stdout lines.
                line.clear();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let _ = host_stdout.write_all(line.as_bytes());
                    line.clear();
                }
                break;
            }
            LineAction::PassThrough => {
                let _ = host_stdout.write_all(line.as_bytes());
                let _ = host_stdout.flush();
            }
        }
    }

    drop(child_stdin);
    child.wait()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn debconf_session_handles_templates_get_set_fset_and_stop() {
        let dir = temp_dir("rustbox-debconf-unit");
        let tmpl = dir.join("iproute2.templates");
        fs::write(
            &tmpl,
            "Template: iproute2/setcaps\n\
             Type: boolean\n\
             Default: false\n\
             Description: Grant net_raw capability?\n\n",
        )
        .unwrap();

        let mut s = DebconfSession::default();
        s.load_templates_file(&tmpl);

        assert_eq!(s.handle_line("VERSION 2.0\n"), LineAction::Reply("0 2.0".into()));
        assert_eq!(
            s.handle_line("INPUT low iproute2/setcaps\n"),
            LineAction::Reply("30 question skipped".into())
        );
        assert_eq!(s.handle_line("GO\n"), LineAction::Reply("0 ok".into()));
        assert_eq!(
            s.handle_line("GET iproute2/setcaps\n"),
            LineAction::Reply("0 false".into())
        );
        assert_eq!(
            s.handle_line("SET iproute2/setcaps true\n"),
            LineAction::Reply("0 value set".into())
        );
        assert_eq!(
            s.handle_line("GET iproute2/setcaps\n"),
            LineAction::Reply("0 true".into())
        );
        assert_eq!(
            s.handle_line("FSET iproute2/setcaps seen true\n"),
            LineAction::Reply("0 true".into())
        );
        assert_eq!(
            s.handle_line("FGET iproute2/setcaps seen\n"),
            LineAction::Reply("0 true".into())
        );
        assert_eq!(s.handle_line("RESET iproute2/setcaps\n"), LineAction::Reply("0".into()));
        assert_eq!(
            s.handle_line("GET iproute2/setcaps\n"),
            LineAction::Reply("0 false".into())
        );
        assert_eq!(s.handle_line("STOP\n"), LineAction::Stop);
        assert_eq!(s.handle_line("plain output\n"), LineAction::PassThrough);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_with_debconf_frontend_executes_confmodule_script_without_perl() {
        let dir = temp_dir("rustbox-debconf-e2e");
        let tmpl = dir.join("iproute2.templates");
        fs::write(
            &tmpl,
            "Template: iproute2/setcaps\n\
             Type: boolean\n\
             Default: false\n",
        )
        .unwrap();

        // Minimal replica of Debian's /usr/share/debconf/confmodule protocol.
        let confmodule = dir.join("confmodule");
        fs::write(
            &confmodule,
            "if [ ! \"$DEBIAN_HAS_FRONTEND\" ]; then\n\
               exit 127\n\
             fi\n\
             exec 3>&1 1>&2\n\
             _db_cmd() {\n\
               printf '%s\\n' \"$*\" >&3\n\
               IFS='' read -r _line\n\
               RET=\"${_line#* }\"\n\
               return \"${_line%% *}\"\n\
             }\n\
             db_input() { _db_cmd INPUT \"$@\"; }\n\
             db_go() { _db_cmd GO \"$@\"; }\n\
             db_get() { _db_cmd GET \"$@\"; }\n\
             db_stop() { printf 'STOP\\n' >&3; }\n",
        )
        .unwrap();

        let marker = dir.join("result.txt");
        let script = dir.join("iproute2.postinst");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 set -e\n\
                 . \"{}\"\n\
                 db_input low iproute2/setcaps || true\n\
                 db_go\n\
                 db_get iproute2/setcaps\n\
                 printf '%s' \"$RET\" > \"{}\"\n\
                 db_stop\n",
                confmodule.display(),
                marker.display()
            ),
        )
        .unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&script).arg("configure");
        let status = run_with_debconf_frontend(cmd, Some(&tmpl)).expect("run frontend");
        assert!(status.success(), "script failed with {status}");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "false");

        let _ = fs::remove_dir_all(&dir);
    }
}
