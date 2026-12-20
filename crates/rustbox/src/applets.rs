//! Unified applet registry combining `uutils/coreutils`, `reubeno/brush`, and `rustbox-init`.

#[cfg(feature = "shell")]
use std::collections::HashMap;
use std::ffi::OsString;

/// Subsystem providing an applet.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppletCategory {
    Coreutils,
    Shell,
    Init,
    Apt,
    Text,
    Archive,
    Utils,
}

/// Standard BusyBox / FHS installation directory for `--list-full` and `--install`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallDir {
    Root,
    Bin,
    Sbin,
    UsrBin,
    UsrSbin,
}

impl InstallDir {
    pub const fn rel_dir(self) -> &'static str {
        match self {
            Self::Root => "",
            Self::Bin => "bin",
            Self::Sbin => "sbin",
            Self::UsrBin => "usr/bin",
            Self::UsrSbin => "usr/sbin",
        }
    }

    pub fn full_rel_path(self, name: &str) -> String {
        let dir = self.rel_dir();
        if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    }

    /// Portable relative symlink target pointing to `/bin/rustbox` from this FHS directory.
    pub const fn relative_rustbox_target(self) -> &'static str {
        match self {
            Self::Root => "bin/rustbox",
            Self::Bin => "rustbox",
            Self::Sbin => "../bin/rustbox",
            Self::UsrBin | Self::UsrSbin => "../../bin/rustbox",
        }
    }
}

/// Entry-point dispatch style.
#[derive(Clone, Copy)]
pub enum AppletKind {
    /// Standard `fn(Vec<OsString>) -> i32` entry point (uutils coreutils and rustbox-init).
    Direct(fn(Vec<OsString>) -> i32),
    /// Interactive / scriptable shell powered by `brush-shell`.
    #[cfg(feature = "shell")]
    Shell { sh_mode: bool },
}

/// Metadata and dispatch hook for a single RustBox applet.
#[derive(Clone, Copy)]
pub struct Applet {
    pub name: &'static str,
    pub install_dir: InstallDir,
    #[allow(dead_code)]
    pub category: AppletCategory,
    pub kind: AppletKind,
}

/// Build the sorted list of all compiled-in applets.
pub fn all_applets() -> Vec<Applet> {
    let mut applets = Vec::with_capacity(144);

    #[cfg(feature = "shell")]
    {
        applets.push(Applet {
            name: "ash",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Shell,
            kind: AppletKind::Shell { sh_mode: true },
        });
        applets.push(Applet {
            name: "bash",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Shell,
            kind: AppletKind::Shell { sh_mode: false },
        });
        applets.push(Applet {
            name: "brush",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Shell,
            kind: AppletKind::Shell { sh_mode: false },
        });
        applets.push(Applet {
            name: "sh",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Shell,
            kind: AppletKind::Shell { sh_mode: true },
        });
    }

    #[cfg(feature = "init")]
    {
        applets.push(Applet {
            name: "halt",
            install_dir: InstallDir::Sbin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::halt_main),
        });
        applets.push(Applet {
            name: "init",
            install_dir: InstallDir::Sbin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::init_main),
        });
        applets.push(Applet {
            name: "linuxrc",
            install_dir: InstallDir::Root,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::linuxrc_main),
        });
        applets.push(Applet {
            name: "mount",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::mount_main),
        });
        applets.push(Applet {
            name: "poweroff",
            install_dir: InstallDir::Sbin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::poweroff_main),
        });
        applets.push(Applet {
            name: "reboot",
            install_dir: InstallDir::Sbin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::reboot_main),
        });
        applets.push(Applet {
            name: "systemctl",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::systemctl_main),
        });
        applets.push(Applet {
            name: "umount",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Init,
            kind: AppletKind::Direct(rustbox_init::umount_main),
        });
    }

    #[cfg(feature = "apt")]
    {
        applets.push(Applet {
            name: "apt",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::apt_main),
        });
        applets.push(Applet {
            name: "apt-get",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::apt_get_main),
        });
        applets.push(Applet {
            name: "deb-systemd-helper",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::deb_systemd_helper_main),
        });
        applets.push(Applet {
            name: "deb-systemd-invoke",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::deb_systemd_invoke_main),
        });
        applets.push(Applet {
            name: "dpkg",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_main),
        });
        applets.push(Applet {
            name: "dpkg-divert",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_divert_main),
        });
        applets.push(Applet {
            name: "dpkg-maintscript-helper",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_maintscript_helper_main),
        });
        applets.push(Applet {
            name: "dpkg-query",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_query_main),
        });
        applets.push(Applet {
            name: "dpkg-realpath",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_realpath_main),
        });
        applets.push(Applet {
            name: "dpkg-statoverride",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_statoverride_main),
        });
        applets.push(Applet {
            name: "dpkg-trigger",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::dpkg_trigger_main),
        });
        applets.push(Applet {
            name: "invoke-rc.d",
            install_dir: InstallDir::UsrSbin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::invoke_rc_d_main),
        });
        applets.push(Applet {
            name: "update-alternatives",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::update_alternatives_main),
        });
        applets.push(Applet {
            name: "update-rc.d",
            install_dir: InstallDir::UsrSbin,
            category: AppletCategory::Apt,
            kind: AppletKind::Direct(rustbox_apt::update_rc_d_main),
        });
    }

    #[cfg(feature = "text")]
    {
        applets.push(Applet {
            name: "egrep",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Text,
            kind: AppletKind::Direct(crate::grep::egrep_main),
        });
        applets.push(Applet {
            name: "fgrep",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Text,
            kind: AppletKind::Direct(crate::grep::fgrep_main),
        });
        applets.push(Applet {
            name: "grep",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Text,
            kind: AppletKind::Direct(crate::grep::grep_main),
        });
        applets.push(Applet {
            name: "sed",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Text,
            kind: AppletKind::Direct(crate::sed::sed_main),
        });
    }

    #[cfg(feature = "archive")]
    {
        applets.push(Applet {
            name: "gunzip",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Archive,
            kind: AppletKind::Direct(crate::archive::gunzip_main),
        });
        applets.push(Applet {
            name: "gzip",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Archive,
            kind: AppletKind::Direct(crate::archive::gzip_main),
        });
        applets.push(Applet {
            name: "tar",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Archive,
            kind: AppletKind::Direct(crate::archive::tar_main),
        });
        applets.push(Applet {
            name: "zcat",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Archive,
            kind: AppletKind::Direct(crate::archive::zcat_main),
        });
    }

    #[cfg(feature = "utils")]
    {
        applets.push(Applet {
            name: "clear",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::clear_main),
        });
        applets.push(Applet {
            name: "find",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::find::find_main),
        });
        applets.push(Applet {
            name: "free",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::free_main),
        });
        applets.push(Applet {
            name: "locale",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::locale_main),
        });
        applets.push(Applet {
            name: "ps",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::ps_main),
        });
        applets.push(Applet {
            name: "su",
            install_dir: InstallDir::Bin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::su_main),
        });
        applets.push(Applet {
            name: "which",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::sysutils::which_main),
        });
        applets.push(Applet {
            name: "xargs",
            install_dir: InstallDir::UsrBin,
            category: AppletCategory::Utils,
            kind: AppletKind::Direct(crate::find::xargs_main),
        });
    }

    #[cfg(any(
        feature = "coreutils-common",
        feature = "coreutils-tier1",
        feature = "coreutils-unix"
    ))]
    crate::coreutils::register_coreutils(&mut applets);

    applets.sort_by_key(|a| a.name);
    applets
}

/// Look up an applet by exact name.
pub fn find_applet<'a>(applets: &'a [Applet], name: &str) -> Option<&'a Applet> {
    applets
        .binary_search_by_key(&name, |a| a.name)
        .ok()
        .map(|idx| &applets[idx])
}

/// Build the `name -> fn(Vec<OsString>) -> i32` map for `brush_shell::bundled`.
#[cfg(feature = "shell")]
pub fn bundled_command_map(applets: &[Applet]) -> HashMap<String, fn(Vec<OsString>) -> i32> {
    let mut map = HashMap::with_capacity(applets.len());
    for applet in applets {
        if let AppletKind::Direct(func) = applet.kind {
            map.insert(applet.name.to_string(), func);
        }
    }
    map
}
