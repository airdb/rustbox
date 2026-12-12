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
    let terminal_cstr = match &entry.terminal {
        Some(tty) => Some(
            CString::new(tty.as_str())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid TTY path"))?,
        ),
        None => None,
    };

    // `askfirst` must NOT block inside `Command::pre_exec`, because Rust's
    // `Command::spawn` synchronously waits on an internal CLOEXEC error pipe
    // until `execve` runs — which would freeze PID 1 until Enter is pressed on
    // that TTY. Instead, fork directly so PID 1 returns to its event loop
    // immediately while the child waits for Enter and then calls `execvp`.
    if entry.action == Action::Askfirst {
        return spawn_askfirst(&parsed, terminal_cstr.as_ref());
    }

    let mut cmd = Command::new(&parsed.program);
    cmd.arg0(&parsed.argv0);
    cmd.args(&parsed.args);
    if parsed.argv0.starts_with('-') && Path::new("/root").is_dir() {
        cmd.current_dir("/root");
    }

    let create_session = entry.terminal.is_some() || entry.action.is_supervised();

    // SAFETY: `pre_exec` closure runs after fork and before exec; it uses only
    // async-signal-safe POSIX functions (`sigaction`, `sigprocmask`, `setsid`,
    // `open`, `dup2`, `close`, `ioctl`).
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

            Ok(())
        });
    }

    let child = cmd.spawn()?;
    let pid = child.id() as i32;
    // Intentionally drop `Child` without waiting: `init` reaps all children via `waitpid(-1, ...)`.
    Ok(Some(pid))
}

fn spawn_askfirst(
    parsed: &crate::inittab::ParsedCommand,
    terminal_cstr: Option<&CString>,
) -> io::Result<Option<i32>> {
    let program_cstr = CString::new(parsed.program.as_str())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "program contains NUL byte"))?;

    let mut argv_cstrs = Vec::with_capacity(1 + parsed.args.len());
    argv_cstrs.push(
        CString::new(parsed.argv0.as_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argv0 contains NUL byte"))?,
    );
    for arg in &parsed.args {
        argv_cstrs.push(
            CString::new(arg.as_str())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "arg contains NUL byte"))?,
        );
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_cstrs.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let chdir_root = parsed.argv0.starts_with('-') && Path::new("/root").is_dir();

    // SAFETY: `rustbox-init` is strictly single-threaded, and the child branch
    // performs zero heap allocations and only calls async-signal-safe POSIX functions.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid > 0 {
        return Ok(Some(pid));
    }

    // Child process
    unsafe {
        signals::reset_child_signals();
        let _ = libc::setsid();
        if chdir_root {
            let _ = libc::chdir(c"/root".as_ptr());
        }

        if let Some(tty_c) = terminal_cstr {
            let fd = libc::open(tty_c.as_ptr(), libc::O_RDWR);
            if fd < 0 {
                libc::_exit(1);
            }
            let _ = libc::dup2(fd, libc::STDIN_FILENO);
            let _ = libc::dup2(fd, libc::STDOUT_FILENO);
            let _ = libc::dup2(fd, libc::STDERR_FILENO);
            if fd > libc::STDERR_FILENO {
                libc::close(fd);
            }
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
            {
                let _ = libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0);
            }
        }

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

        libc::execvp(program_cstr.as_ptr(), argv_ptrs.as_ptr());
        libc::_exit(127);
    }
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
    if parsed.argv0.starts_with('-') && Path::new("/root").is_dir() {
        cmd.current_dir("/root");
    }
    cmd.exec()
}
