//! Runtime configuration and FHS path helpers for `rustbox-apt`.

use std::path::PathBuf;
use std::time::Duration;

use ureq::Agent;

/// Runtime configuration shared across `apt`, `apt-get`, and `dpkg`.
#[derive(Debug, Clone)]
pub struct AptConfig {
    /// Target filesystem root (default: `/`, overridable via `--root` or `RUSTBOX_APT_ROOT`).
    pub root_dir: PathBuf,
    /// Debian architecture name (e.g. `amd64`, `arm64`, `armhf`, `riscv64`).
    pub arch: String,
    /// Automatically answer yes to confirmation prompts (`-y` / `--yes`).
    pub assume_yes: bool,
    /// Download `.deb` packages without unpacking/installing (`-d` / `--download-only`).
    pub download_only: bool,
    /// Skip running maintainer scripts (`postinst`/`prerm`) and `ldconfig`.
    pub no_scripts: bool,
    /// Force re-downloading and reinstalling packages that are already installed.
    pub reinstall: bool,
    /// Automatically include minimal Debian Essential runtime tools during `apt install`.
    pub with_essential: bool,
    /// Bypass OpenPGP `InRelease`/`Release.gpg` signature verification (`--allow-unauthenticated`).
    pub allow_unauthenticated: bool,
    /// Verbose progress logging.
    pub verbose: bool,
}

impl Default for AptConfig {
    fn default() -> Self {
        let root_dir = std::env::var_os("RUSTBOX_APT_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));

        let arch = std::env::var("RUSTBOX_APT_ARCH")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| detect_debian_arch().to_string());

        let allow_unauthenticated = std::env::var("RUSTBOX_APT_ALLOW_UNAUTHENTICATED")
            .ok()
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));

        Self {
            root_dir,
            arch,
            assume_yes: false,
            download_only: false,
            no_scripts: false,
            reinstall: false,
            with_essential: false,
            allow_unauthenticated,
            verbose: false,
        }
    }
}

impl AptConfig {
    /// Resolve a relative path (without leading `/`) under `root_dir`.
    pub fn path(&self, rel: &str) -> PathBuf {
        let trimmed = rel.trim_start_matches('/');
        self.root_dir.join(trimmed)
    }

    pub fn sources_list(&self) -> PathBuf {
        self.path("etc/apt/sources.list")
    }

    pub fn sources_list_dir(&self) -> PathBuf {
        self.path("etc/apt/sources.list.d")
    }

    pub fn lists_dir(&self) -> PathBuf {
        self.path("var/lib/apt/lists")
    }

    pub fn archives_dir(&self) -> PathBuf {
        self.path("var/cache/apt/archives")
    }

    pub fn dpkg_dir(&self) -> PathBuf {
        self.path("var/lib/dpkg")
    }

    pub fn dpkg_status(&self) -> PathBuf {
        self.path("var/lib/dpkg/status")
    }

    pub fn dpkg_info_dir(&self) -> PathBuf {
        self.path("var/lib/dpkg/info")
    }

    /// Build an HTTP/HTTPS client with embedded root certificates (`webpki-roots`)
    /// and automatic `HTTP_PROXY` / `HTTPS_PROXY` / `NO_PROXY` environment support.
    pub fn http_agent(&self) -> Agent {
        Agent::config_builder()
            .proxy(ureq::Proxy::try_from_env())
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(300)))
            .user_agent(concat!("RustBox-APT/", env!("CARGO_PKG_VERSION")))
            .build()
            .into()
    }
}

/// Map Rust's `std::env::consts::ARCH` to standard Debian architecture names.
pub fn detect_debian_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "armhf",
        "x86" => "i386",
        "riscv64" => "riscv64",
        "powerpc64" => "ppc64el",
        "s390x" => "s390x",
        "loongarch64" => "loong64",
        _ => "amd64",
    }
}

/// Default Debian 12 (bookworm) `sources.list` content.
pub const DEFAULT_DEBIAN_SOURCES_LIST: &str = "\
# RustBox default Debian 12 (bookworm) APT repositories
deb https://deb.debian.org/debian bookworm main contrib non-free-firmware
deb https://deb.debian.org/debian bookworm-updates main contrib non-free-firmware
deb https://security.debian.org/debian-security bookworm-security main contrib non-free-firmware
";
