//! POSIX signal handling using an async-signal-safe self-pipe and atomic flags.
//!
//! BusyBox `init` signal convention:
//! - `SIGINT`  -> run `ctrlaltdel` actions
//! - `SIGUSR1` -> halt
//! - `SIGUSR2` -> poweroff
//! - `SIGTERM` -> reboot
//! - `SIGHUP`  -> reload `/etc/inittab`
//! - `SIGQUIT` -> exec `restart` action
//! - `SIGTSTP` -> pause respawning until `SIGCONT`
//! - `SIGCONT` -> resume respawning
//! - `SIGCHLD` -> reap exited/orphaned children

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

static PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

static FLAG_CTRLALTDEL: AtomicBool = AtomicBool::new(false);
static FLAG_HALT: AtomicBool = AtomicBool::new(false);
static FLAG_POWEROFF: AtomicBool = AtomicBool::new(false);
static FLAG_REBOOT: AtomicBool = AtomicBool::new(false);
static FLAG_RELOAD: AtomicBool = AtomicBool::new(false);
static FLAG_RESTART: AtomicBool = AtomicBool::new(false);
static FLAG_PAUSE: AtomicBool = AtomicBool::new(false);
static FLAG_RESUME: AtomicBool = AtomicBool::new(false);

const MANAGED_SIGNALS: &[libc::c_int] = &[
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGCONT,
    libc::SIGCHLD,
];

/// Snapshot of pending signals collected by the main event loop.
#[derive(Debug, Default, Clone, Copy)]
pub struct SignalEvents {
    pub ctrlaltdel: bool,
    pub halt: bool,
    pub poweroff: bool,
    pub reboot: bool,
    pub reload: bool,
    pub restart: bool,
    pub pause: bool,
    pub resume: bool,
}

extern "C" fn handle_signal(sig: libc::c_int) {
    match sig {
        libc::SIGINT => FLAG_CTRLALTDEL.store(true, Ordering::SeqCst),
        libc::SIGUSR1 => FLAG_HALT.store(true, Ordering::SeqCst),
        libc::SIGUSR2 => FLAG_POWEROFF.store(true, Ordering::SeqCst),
        libc::SIGTERM => FLAG_REBOOT.store(true, Ordering::SeqCst),
        libc::SIGHUP => FLAG_RELOAD.store(true, Ordering::SeqCst),
        libc::SIGQUIT => FLAG_RESTART.store(true, Ordering::SeqCst),
        libc::SIGTSTP => FLAG_PAUSE.store(true, Ordering::SeqCst),
        libc::SIGCONT => FLAG_RESUME.store(true, Ordering::SeqCst),
        // SIGCHLD only needs to wake poll() via the self-pipe below.
        _ => {}
    }

    let fd = PIPE_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = (sig & 0xff) as u8;
        // SAFETY: `write` is async-signal-safe; fd is non-blocking.
        unsafe {
            let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
        }
    }
}

/// Manages the signal self-pipe and installed POSIX handlers.
pub struct SignalMonitor {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

impl SignalMonitor {
    /// Create a non-blocking, close-on-exec self-pipe and register all `init` signal handlers.
    pub fn install() -> io::Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: standard POSIX pipe(2).
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }

        for &fd in &fds {
            if let Err(err) = set_nonblock_cloexec(fd) {
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
        }

        // Clear any stale flags from prior runs (e.g. in tests).
        clear_all_flags();
        PIPE_WRITE_FD.store(fds[1], Ordering::SeqCst);

        for &sig in MANAGED_SIGNALS {
            install_handler(sig, handle_signal as *const () as libc::sighandler_t)?;
        }
        unblock_managed_signals()?;

        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    /// Wait until a signal arrives or `timeout` elapses.
    pub fn wait_timeout(&self, timeout: Option<Duration>) {
        let timeout_ms: libc::c_int = match timeout {
            None => -1,
            Some(d) => d.as_millis().min(libc::c_int::MAX as u128) as libc::c_int,
        };

        let mut pfd = libc::pollfd {
            fd: self.read_fd,
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: valid pollfd pointer with nfds = 1.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            self.drain_pipe();
        }
    }

    /// Atomically consume all currently pending signal flags.
    pub fn take_events(&self) -> SignalEvents {
        self.drain_pipe();
        SignalEvents {
            ctrlaltdel: FLAG_CTRLALTDEL.swap(false, Ordering::SeqCst),
            halt: FLAG_HALT.swap(false, Ordering::SeqCst),
            poweroff: FLAG_POWEROFF.swap(false, Ordering::SeqCst),
            reboot: FLAG_REBOOT.swap(false, Ordering::SeqCst),
            reload: FLAG_RELOAD.swap(false, Ordering::SeqCst),
            restart: FLAG_RESTART.swap(false, Ordering::SeqCst),
            pause: FLAG_PAUSE.swap(false, Ordering::SeqCst),
            resume: FLAG_RESUME.swap(false, Ordering::SeqCst),
        }
    }

    fn drain_pipe(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: non-blocking read into valid stack buffer.
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for SignalMonitor {
    fn drop(&mut self) {
        PIPE_WRITE_FD.store(-1, Ordering::SeqCst);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// Async-signal-safe helper intended for child `pre_exec`: resets all managed
/// signal dispositions to `SIG_DFL` and unblocks all signals.
///
/// # Safety
/// Must only perform async-signal-safe POSIX calls (`sigaction`, `sigemptyset`, `sigprocmask`).
pub unsafe fn reset_child_signals() {
    for &sig in MANAGED_SIGNALS {
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = libc::SIG_DFL;
        sa.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&raw mut sa.sa_mask);
            libc::sigaction(sig, &raw const sa, std::ptr::null_mut());
        }
    }

    let mut empty: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&raw mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &raw const empty, std::ptr::null_mut());
    }
}

fn clear_all_flags() {
    FLAG_CTRLALTDEL.store(false, Ordering::SeqCst);
    FLAG_HALT.store(false, Ordering::SeqCst);
    FLAG_POWEROFF.store(false, Ordering::SeqCst);
    FLAG_REBOOT.store(false, Ordering::SeqCst);
    FLAG_RELOAD.store(false, Ordering::SeqCst);
    FLAG_RESTART.store(false, Ordering::SeqCst);
    FLAG_PAUSE.store(false, Ordering::SeqCst);
    FLAG_RESUME.store(false, Ordering::SeqCst);
}

fn unblock_managed_signals() -> io::Result<()> {
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        if libc::sigemptyset(&raw mut set) != 0 {
            return Err(io::Error::last_os_error());
        }
        for &sig in MANAGED_SIGNALS {
            if libc::sigaddset(&raw mut set, sig) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn install_handler(sig: libc::c_int, handler: libc::sighandler_t) -> io::Result<()> {
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handler;
    sa.sa_flags = libc::SA_RESTART;
    unsafe {
        libc::sigemptyset(&raw mut sa.sa_mask);
        if libc::sigaction(sig, &raw const sa, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn set_nonblock_cloexec(fd: libc::c_int) -> io::Result<()> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
