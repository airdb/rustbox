//! BusyBox-compatible `/etc/inittab` parser and command line tokenizer.
//!
//! BusyBox `init` uses a simplified four-field format:
//! `<id>:<runlevels>:<action>:<process>`
//!
//! - `<id>`: Controlling TTY (empty = inherit console, relative = `/dev/<id>`, absolute = as-is).
//! - `<runlevels>`: Ignored by BusyBox (retained for SysV compatibility).
//! - `<action>`: One of `sysinit`, `wait`, `once`, `respawn`, `askfirst`, `shutdown`, `restart`, `ctrlaltdel`.
//! - `<process>`: Command to execute. A leading `-` invokes a login shell (`argv[0]` prefixed with `-`).

use std::fmt;
use std::fs;
use std::path::Path;

/// Standard BusyBox `/etc/inittab` path.
pub const DEFAULT_INITTAB_PATH: &str = "/etc/inittab";

/// All eight action types recognized by BusyBox `init/init.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Run first at boot; `init` waits for completion before running anything else.
    Sysinit,
    /// Run after `sysinit`; `init` waits for completion before continuing.
    Wait,
    /// Run after `wait` without waiting for completion.
    Once,
    /// Run continuously and restart whenever the process exits.
    Respawn,
    /// Like `respawn`, but prints a prompt and waits for Enter before starting.
    Askfirst,
    /// Run synchronously before halting, powering off, or rebooting.
    Shutdown,
    /// Executed on `SIGQUIT` to replace PID 1 (typically `/sbin/init`).
    Restart,
    /// Executed synchronously when PID 1 receives `SIGINT` (Ctrl+Alt+Del).
    CtrlAltDel,
}

impl Action {
    /// Parse an action keyword from `/etc/inittab`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "sysinit" => Some(Self::Sysinit),
            "wait" => Some(Self::Wait),
            "once" => Some(Self::Once),
            "respawn" => Some(Self::Respawn),
            "askfirst" => Some(Self::Askfirst),
            "shutdown" => Some(Self::Shutdown),
            "restart" => Some(Self::Restart),
            "ctrlaltdel" => Some(Self::CtrlAltDel),
            _ => None,
        }
    }

    /// Canonical BusyBox action name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sysinit => "sysinit",
            Self::Wait => "wait",
            Self::Once => "once",
            Self::Respawn => "respawn",
            Self::Askfirst => "askfirst",
            Self::Shutdown => "shutdown",
            Self::Restart => "restart",
            Self::CtrlAltDel => "ctrlaltdel",
        }
    }

    /// Returns `true` if this action is supervised in the main respawn loop.
    pub const fn is_supervised(self) -> bool {
        matches!(self, Self::Respawn | Self::Askfirst)
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single parsed entry from `/etc/inittab`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InittabEntry {
    /// Resolved controlling terminal device path (e.g. `Some("/dev/tty1")`), or `None` to inherit.
    pub terminal: Option<String>,
    /// Raw runlevels field (ignored by BusyBox, kept for diagnostics).
    pub runlevels: String,
    /// Lifecycle action type.
    pub action: Action,
    /// Raw command specification from the fourth field (may start with `-` for login shells).
    pub command: String,
}

impl InittabEntry {
    /// Convenience constructor for programmatic entries and default tables.
    pub fn new(terminal: Option<&str>, action: Action, command: &str) -> Self {
        Self {
            terminal: terminal.and_then(resolve_terminal),
            runlevels: String::new(),
            action,
            command: command.to_string(),
        }
    }
}

/// Result of parsing the `<process>` field into an executable invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    /// Executable path or name to pass to `execvp`.
    pub program: String,
    /// `argv[0]` value (prefixed with `-` for login shells).
    pub argv0: String,
    /// Arguments following `argv[0]`.
    pub args: Vec<String>,
    /// Whether this command was wrapped in `<shell> -c <cmd>` due to shell syntax.
    pub via_shell: bool,
    /// Whether a leading `-` login-shell prefix was present.
    pub is_login: bool,
}

/// Resolve the `<id>` field into an optional device path, matching BusyBox `init`.
pub fn resolve_terminal(id: &str) -> Option<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.starts_with('/') {
        Some(trimmed.to_string())
    } else {
        Some(format!("/dev/{trimmed}"))
    }
}

/// Parse `/etc/inittab` text into entries. Malformed lines emit warnings to stderr and are skipped.
pub fn parse_inittab(content: &str) -> Vec<InittabEntry> {
    let mut entries = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let mut parts = line.splitn(4, ':');
        let (Some(id), Some(runlevels), Some(action_str), Some(process)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            eprintln!("init: inittab line {line_no}: expected 4 colon-separated fields, skipping");
            continue;
        };

        let Some(action) = Action::parse(action_str) else {
            eprintln!(
                "init: inittab line {line_no}: unknown action '{}', skipping",
                action_str.trim()
            );
            continue;
        };

        let command = process.trim();
        if command.is_empty() {
            eprintln!("init: inittab line {line_no}: empty command, skipping");
            continue;
        }

        entries.push(InittabEntry {
            terminal: resolve_terminal(id),
            runlevels: runlevels.trim().to_string(),
            action,
            command: command.to_string(),
        });
    }

    entries
}

/// Built-in BusyBox default inittab used when `/etc/inittab` does not exist.
pub fn default_inittab() -> Vec<InittabEntry> {
    vec![
        InittabEntry::new(None, Action::CtrlAltDel, "/sbin/reboot"),
        InittabEntry::new(None, Action::Shutdown, "/sbin/swapoff -a"),
        InittabEntry::new(None, Action::Shutdown, "/bin/umount -a -r"),
        InittabEntry::new(None, Action::Restart, "/sbin/init"),
        InittabEntry::new(None, Action::Askfirst, "-/bin/sh"),
        InittabEntry::new(Some("tty2"), Action::Askfirst, "-/bin/sh"),
        InittabEntry::new(Some("tty3"), Action::Askfirst, "-/bin/sh"),
        InittabEntry::new(Some("tty4"), Action::Askfirst, "-/bin/sh"),
        InittabEntry::new(None, Action::Sysinit, "/etc/init.d/rcS"),
    ]
}

/// Load entries from `path`, falling back to [`default_inittab`] if the file does not exist.
/// Returns `(entries, loaded_from_file)`.
pub fn load_inittab(path: &Path) -> (Vec<InittabEntry>, bool) {
    match fs::read_to_string(path) {
        Ok(content) => (parse_inittab(&content), true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (default_inittab(), false),
        Err(err) => {
            eprintln!(
                "init: failed to read '{}': {err}; falling back to built-in defaults",
                path.display()
            );
            (default_inittab(), false)
        }
    }
}

/// Parse a `<process>` command string into a [`ParsedCommand`].
///
/// Matches BusyBox `init/init.c` (`parse_command`):
/// - A leading `-` marks a login shell and sets `argv[0]` to `-<basename>`.
/// - If the command contains shell metacharacters, it is executed through `<default_shell> -c <cmd>`.
/// - Otherwise it is split on ASCII whitespace for direct execution without spawning an intermediate shell.
pub fn parse_command(raw: &str, default_shell: &str) -> ParsedCommand {
    let trimmed = raw.trim();
    let (is_login, body) = match trimmed.strip_prefix('-') {
        Some(rest) if !rest.is_empty() => (true, rest.trim_start()),
        _ => (false, trimmed),
    };

    const SHELL_META: &[char] = &[
        '~', '`', '!', '$', '^', '&', '*', '(', ')', '=', '|', '\\', '{', '}', '[', ']', ';', '\'',
        '"', '<', '>', '?',
    ];

    let needs_shell = body.chars().any(|c| SHELL_META.contains(&c));

    if needs_shell {
        let shell_basename = Path::new(default_shell)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sh");
        let argv0 = if is_login {
            format!("-{shell_basename}")
        } else {
            default_shell.to_string()
        };
        return ParsedCommand {
            program: default_shell.to_string(),
            argv0,
            args: vec!["-c".to_string(), format!("exec {body}")],
            via_shell: true,
            is_login,
        };
    }

    let mut tokens = body.split_ascii_whitespace();
    let program = tokens.next().unwrap_or(default_shell).to_string();
    let args: Vec<String> = tokens.map(str::to_string).collect();

    let argv0 = if is_login {
        let base = Path::new(&program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&program);
        format!("-{base}")
    } else {
        program.clone()
    };

    ParsedCommand {
        program,
        argv0,
        args,
        via_shell: false,
        is_login,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_busybox_inittab() {
        let sample = r#"
            # Comment line
            ::sysinit:/etc/init.d/rcS
            tty1::respawn:/sbin/getty 38400 tty1
            /dev/ttyS0::askfirst:-/bin/sh
            ::wait:/bin/echo hello:world:extra
            ::once:/usr/bin/env
            ::ctrlaltdel:/sbin/reboot
            ::shutdown:/bin/umount -a -r
            ::restart:/sbin/init
        "#;

        let entries = parse_inittab(sample);
        assert_eq!(entries.len(), 8);

        assert_eq!(entries[0].terminal, None);
        assert_eq!(entries[0].action, Action::Sysinit);
        assert_eq!(entries[0].command, "/etc/init.d/rcS");

        assert_eq!(entries[1].terminal.as_deref(), Some("/dev/tty1"));
        assert_eq!(entries[1].action, Action::Respawn);

        assert_eq!(entries[2].terminal.as_deref(), Some("/dev/ttyS0"));
        assert_eq!(entries[2].action, Action::Askfirst);
        assert_eq!(entries[2].command, "-/bin/sh");

        // Colons inside command field are preserved.
        assert_eq!(entries[3].action, Action::Wait);
        assert_eq!(entries[3].command, "/bin/echo hello:world:extra");

        assert_eq!(entries[4].action, Action::Once);
        assert_eq!(entries[5].action, Action::CtrlAltDel);
        assert_eq!(entries[6].action, Action::Shutdown);
        assert_eq!(entries[7].action, Action::Restart);
    }

    #[test]
    fn skips_invalid_lines() {
        let sample = r#"
            badline
            ::nonexistent:/bin/true
            ::once:
            ::once:/bin/true
        "#;
        let entries = parse_inittab(sample);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "/bin/true");
    }

    #[test]
    fn parses_direct_login_and_shell_commands() {
        let direct = parse_command("/sbin/getty 38400 tty1", "/bin/sh");
        assert!(!direct.via_shell);
        assert!(!direct.is_login);
        assert_eq!(direct.program, "/sbin/getty");
        assert_eq!(direct.argv0, "/sbin/getty");
        assert_eq!(direct.args, vec!["38400", "tty1"]);

        let login = parse_command("-/bin/sh", "/bin/sh");
        assert!(!login.via_shell);
        assert!(login.is_login);
        assert_eq!(login.program, "/bin/sh");
        assert_eq!(login.argv0, "-sh");
        assert!(login.args.is_empty());

        let meta = parse_command("echo hi | cat", "/bin/sh");
        assert!(meta.via_shell);
        assert_eq!(meta.program, "/bin/sh");
        assert_eq!(meta.args, vec!["-c", "exec echo hi | cat"]);
    }

    #[test]
    fn default_inittab_contains_expected_phases() {
        let defaults = default_inittab();
        assert!(defaults.iter().any(|e| e.action == Action::Sysinit));
        assert!(defaults.iter().any(|e| e.action == Action::Askfirst));
        assert!(defaults.iter().any(|e| e.action == Action::CtrlAltDel));
        assert!(defaults.iter().any(|e| e.action == Action::Shutdown));
        assert!(defaults.iter().any(|e| e.action == Action::Restart));
    }

    #[test]
    fn fuzz_inittab_and_command_parsers_never_panic() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let alphabet = b"abcxyz0123456789:/-_ \t\r\n#'\"\\|&;<>()";
        for _ in 0..500 {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let len = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) as usize) % 200;
            let mut s = String::with_capacity(len);
            for _ in 0..len {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                let idx = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) as usize) % alphabet.len();
                s.push(alphabet[idx] as char);
            }
            for entry in parse_inittab(&s) {
                let _ = parse_command(&entry.command, "/bin/sh");
            }
            let _ = parse_command(&s, "/bin/sh");
        }
    }
}
