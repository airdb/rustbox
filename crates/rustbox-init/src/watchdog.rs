//! Hardware watchdog (`/dev/watchdog`) support for `rustbox-init`.
//!
//! Opens the Linux hardware watchdog device, optionally configures its timeout
//! via `WDIOC_SETTIMEOUT`, feeds ("pings") it periodically from the PID 1 event
//! loop, and performs a magic-close (`'V'`) disarm on graceful shutdown so
//! intentional `poweroff`/`halt` does not trigger a spurious hardware reset.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// Default Linux hardware watchdog device path.
pub const DEFAULT_WATCHDOG_PATH: &str = "/dev/watchdog";

/// Default hardware watchdog timeout in seconds.
pub const DEFAULT_WATCHDOG_TIMEOUT_SECS: u32 = 30;

/// Linux `_IOWR('W', 6, int)` = `WDIOC_SETTIMEOUT` (identical on x86_64, aarch64, riscv64).
#[cfg(target_os = "linux")]
const WDIOC_SETTIMEOUT: libc::c_ulong = 0xc004_5706;

/// Compute the keepalive ping interval for a given hardware timeout.
/// Always pings at roughly `timeout / 3`, clamped to `[1s, 10s]`.
pub fn compute_ping_interval(timeout_secs: u32) -> Duration {
    let secs = (timeout_secs / 3).clamp(1, 10);
    Duration::from_secs(u64::from(secs))
}

/// Active handle to a hardware watchdog device.
pub struct Watchdog {
    #[cfg(target_os = "linux")]
    fd: libc::c_int,
    timeout_secs: u32,
    ping_interval: Duration,
    last_ping: Instant,
}

impl Watchdog {
    /// Open and arm a hardware watchdog device (Linux only).
    #[cfg(target_os = "linux")]
    pub fn open(path: &Path, requested_timeout_secs: u32) -> io::Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "watchdog path contains NUL"))?;

        // SAFETY: valid C string path and POSIX open flags.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut actual_timeout = requested_timeout_secs.max(5) as libc::c_int;
        // Best-effort timeout configuration: some hardware watchdogs have fixed timeouts.
        // SAFETY: valid fd and mutable c_int pointer for WDIOC_SETTIMEOUT.
        #[allow(clippy::unnecessary_cast)]
        let rc = unsafe { libc::ioctl(fd, WDIOC_SETTIMEOUT as _, &raw mut actual_timeout) };
        let timeout_secs = if rc == 0 && actual_timeout > 0 {
            actual_timeout as u32
        } else {
            requested_timeout_secs.max(5)
        };

        let mut wdt = Self {
            fd,
            timeout_secs,
            ping_interval: compute_ping_interval(timeout_secs),
            last_ping: Instant::now(),
        };
        let _ = wdt.ping();
        Ok(wdt)
    }

    /// Stub on non-Linux hosts so `rustbox-init` builds cleanly cross-platform.
    #[cfg(not(target_os = "linux"))]
    pub fn open(_path: &Path, _requested_timeout_secs: u32) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "hardware watchdog is only supported on Linux",
        ))
    }

    /// Configured (or negotiated) hardware timeout in seconds.
    pub const fn timeout_secs(&self) -> u32 {
        self.timeout_secs
    }

    /// Recommended interval between keepalive pings.
    pub const fn ping_interval(&self) -> Duration {
        self.ping_interval
    }

    /// Remaining duration until the next ping is due.
    pub fn time_until_next_ping(&self) -> Duration {
        let elapsed = self.last_ping.elapsed();
        self.ping_interval.saturating_sub(elapsed)
    }

    /// Feed the watchdog if its ping interval has elapsed (or `force` is true).
    pub fn maybe_ping(&mut self, force: bool) -> io::Result<()> {
        if force || self.last_ping.elapsed() >= self.ping_interval {
            self.ping()?;
        }
        Ok(())
    }

    /// Immediately send a keepalive heartbeat to the hardware watchdog.
    #[cfg(target_os = "linux")]
    pub fn ping(&mut self) -> io::Result<()> {
        let byte: u8 = 0;
        // SAFETY: valid fd and 1-byte stack buffer.
        let n = unsafe { libc::write(self.fd, (&raw const byte).cast::<libc::c_void>(), 1) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        self.last_ping = Instant::now();
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn ping(&mut self) -> io::Result<()> {
        self.last_ping = Instant::now();
        Ok(())
    }

    /// Disarm via magic-close (`'V'`) and close the watchdog cleanly during graceful shutdown.
    #[cfg(target_os = "linux")]
    pub fn disarm_and_close(self) {
        let magic: u8 = b'V';
        // SAFETY: valid fd; writing 'V' requests magic-close disarm before closing.
        unsafe {
            let _ = libc::write(self.fd, (&raw const magic).cast::<libc::c_void>(), 1);
            libc::close(self.fd);
        }
        std::mem::forget(self);
    }

    #[cfg(not(target_os = "linux"))]
    pub fn disarm_and_close(self) {
        let _ = self;
    }
}

#[cfg(target_os = "linux")]
impl Drop for Watchdog {
    fn drop(&mut self) {
        // SAFETY: close fd without magic-close so an unexpected crash lets hardware reset occur.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_interval_clamps_reasonably() {
        assert_eq!(compute_ping_interval(0), Duration::from_secs(1));
        assert_eq!(compute_ping_interval(3), Duration::from_secs(1));
        assert_eq!(compute_ping_interval(15), Duration::from_secs(5));
        assert_eq!(compute_ping_interval(30), Duration::from_secs(10));
        assert_eq!(compute_ping_interval(120), Duration::from_secs(10));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_open_returns_unsupported() {
        let err = Watchdog::open(Path::new(DEFAULT_WATCHDOG_PATH), 30).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
