//! Process spawning, controlling-TTY attachment, `askfirst` console activation,
//! and zombie reaping for `rustbox-init`.

use std::ffi::CString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::inittab::{Action, InittabEntry, parse_command};
use crate::signals;

const ASKFIRST_PROMPT: &[u8] = b"\nPlease press Enter to activate this console. ";

/// Spawn a single [`InittabEntry`] as a child process.
///
/// Returns:
/// - `Ok(Some(pid))` when the child was spawned.
/// - `Ok(None)` when the entry specifies a TTY device that does not exist (matching BusyBox).
pub fn spawn_entry(entry: &InittabEntry, default_shell: &str) -> io::Result<Option<i32>> {
    if let Some(ref tty) = entry.terminal
        && !Path::new(tty).exists()
    {
        return Ok(None);
    }

    let parsed = parse_command(&entry.command, default_shell);
    let mut cmd = Command::new(&parsed.program);
    cmd.arg0(&parsed.argv0);
    cmd.args(&parsed.args);

    let terminal_cstr = match &entry.terminal {
        Some(tty) => Some(
            CString::new(tty.as_str())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid TTY path"))?,
        ),
        None => None,
    };
    let askfirst = entry.action == Action::Askfirst;
    let create_session = entry.terminal.is_some() || entry.action.is_supervised();

    // SAFETY: `pre_exec` closure runs after fork and before exec; it uses only
    // async-signal-safe POSIX functions (`sigaction`, `sigprocmask`, `setsid`,
    // `open`, `dup2`, `close`, `ioctl`, `write`, `read`, `_exit`).
    unsafe {
        cmd.pre_exec(move || {
            signals::reset_child_signals();

            if create_session {
                let _ = libc::setsid();
            }

            if let Some(ref tty_c) = terminal_cstr {
                let fd = libc::open(tty_c.as_ptr(), libc::O_RDWR);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::dup2(fd, libc::STDIN_FILENO);
                let _ = libc::dup2(fd, libc::STDOUT_FILENO);
                let _ = libc::dup2(fd, libc::STDERR_FILENO);
                if fd > libc::STDERR_FILENO {
                    libc::close(fd);
                }
                // Best-effort controlling terminal assignment.
                #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
                {
                    let _ = libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0);
                }
            }

            if askfirst {
                let _ = libc::write(
                    libc::STDOUT_FILENO,
                    ASKFIRST_PROMPT.as_ptr().cast::<libc::c_void>(),
                    ASKFIRST_PROMPT.len(),
                );
                let mut ch: u8 = 0;
                loop {
                    let n = libc::read(
                        libc::STDIN_FILENO,
                        (&raw mut ch).cast::<libc::c_void>(),
                        1,
                    );
                    if n == 0 {
                        // EOF on stdin: exit cleanly rather than execing or looping.
                        libc::_exit(0);
                    }
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        libc::_exit(1);
                    }
                    if ch == b'\n' || ch == b'\r' {
                        break;
                    }
                }
            }

            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let pid = child.id() as i32;
    // Intentionally drop `Child` without waiting: `init` reaps all children via `waitpid(-1, ...)`.
    Ok(Some(pid))
}

/// Wait synchronously until `target_pid` exits while still reaping any other exited children.
pub fn wait_for_pid(target_pid: i32) -> Option<i32> {
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: valid waitpid(-1, &status, 0) call.
        let pid = unsafe { libc::waitpid(-1, &raw mut status, 0) };
        if pid == target_pid {
            return Some(status);
        }
        if pid < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // ECHILD: no remaining children.
            return None;
        }
    }
}

/// Non-blockingly reap all currently exited children (including adopted zombies).
pub fn reap_all_children() -> Vec<(i32, i32)> {
    let mut reaped = Vec::new();
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: valid non-blocking waitpid(-1, &status, WNOHANG).
        let pid = unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG) };
        if pid > 0 {
            reaped.push((pid, status));
        } else {
            break;
        }
    }
    reaped
}

/// Replace the current process with the configured `restart` entry (used on `SIGQUIT`).
pub fn exec_restart(entry: &InittabEntry, default_shell: &str) -> io::Error {
    let parsed = parse_command(&entry.command, default_shell);
    let mut cmd = Command::new(&parsed.program);
    cmd.arg0(&parsed.argv0);
    cmd.args(&parsed.args);
    cmd.exec()
}
