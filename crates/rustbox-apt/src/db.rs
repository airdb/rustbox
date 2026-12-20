//! Local dpkg status database (`/var/lib/dpkg/status` and `/var/lib/dpkg/info/<pkg>.list`).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::AptConfig;
use crate::deb822::{Stanza, parse_stanzas};

/// Metadata for an installed Debian package tracked in `/var/lib/dpkg/status`.
#[derive(Debug, Clone)]
pub struct InstalledPackage {
    pub name: String,
    pub version: String,
    pub architecture: String,
    pub status: String,
    pub provides: Vec<String>,
    pub stanza: Stanza,
}

impl InstalledPackage {
    pub fn is_installed(&self) -> bool {
        self.status.contains("installed")
    }
}

/// In-memory view of `/var/lib/dpkg/status`.
#[derive(Debug, Default)]
pub struct DpkgDb {
    packages: BTreeMap<String, InstalledPackage>,
}

impl DpkgDb {
    /// Load `/var/lib/dpkg/status` (returns empty DB if the file does not exist yet).
    pub fn load(config: &AptConfig) -> io::Result<Self> {
        Self::load_from_path(&config.dpkg_status())
    }

    /// Load a dpkg `status` database from an explicit file path.
    pub fn load_from_path(status_path: &Path) -> io::Result<Self> {
        if !status_path.exists() {
            return Ok(Self::default());
        }

        let content = fs::read_to_string(status_path)?;
        let mut packages = BTreeMap::new();
        for stanza in parse_stanzas(&content) {
            let Some(name) = stanza.get("Package").map(str::to_string) else {
                continue;
            };
            let version = stanza.get("Version").unwrap_or("0").to_string();
            let architecture = stanza.get("Architecture").unwrap_or("all").to_string();
            let status = stanza
                .get("Status")
                .unwrap_or("install ok installed")
                .to_string();
            let provides = stanza
                .get("Provides")
                .map(parse_provides)
                .unwrap_or_default();

            packages.insert(
                name.clone(),
                InstalledPackage {
                    name,
                    version,
                    architecture,
                    status,
                    provides,
                    stanza,
                },
            );
        }

        Ok(Self { packages })
    }

    /// Persist `/var/lib/dpkg/status` atomically.
    pub fn save(&self, config: &AptConfig) -> io::Result<()> {
        fs::create_dir_all(config.dpkg_dir())?;
        fs::create_dir_all(config.dpkg_info_dir())?;

        let mut out = String::new();
        for pkg in self.packages.values() {
            out.push_str(&pkg.stanza.to_deb822());
            out.push('\n');
        }

        let status_path = config.dpkg_status();
        let tmp_path = status_path.with_extension("tmp");
        fs::write(&tmp_path, out)?;
        fs::rename(&tmp_path, &status_path)?;
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&InstalledPackage> {
        self.packages.get(name)
    }

    pub fn is_installed(&self, name: &str) -> bool {
        self.packages
            .get(name)
            .is_some_and(InstalledPackage::is_installed)
    }

    /// Find an installed package that directly matches `name` or provides it via `Provides:`.
    pub fn find_provider(&self, name: &str) -> Option<&InstalledPackage> {
        if let Some(pkg) = self.packages.get(name)
            && pkg.is_installed()
        {
            return Some(pkg);
        }
        self.packages
            .values()
            .find(|pkg| pkg.is_installed() && pkg.provides.iter().any(|p| p == name))
    }

    pub fn all(&self) -> impl Iterator<Item = &InstalledPackage> {
        self.packages.values()
    }

    /// Record a newly installed package and write its file list (`info/<pkg>.list`).
    pub fn record_install(
        &mut self,
        config: &AptConfig,
        mut control: Stanza,
        installed_files: &[String],
    ) -> io::Result<()> {
        let name = control
            .get("Package")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "control missing Package"))?
            .to_string();
        if !is_valid_package_name(&name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Debian package name '{name}'"),
            ));
        }
        let version = control.get("Version").unwrap_or("0").to_string();
        let architecture = control.get("Architecture").unwrap_or("all").to_string();
        let provides = control
            .get("Provides")
            .map(parse_provides)
            .unwrap_or_default();

        control.set("Status", "install ok installed");

        fs::create_dir_all(config.dpkg_info_dir())?;
        let list_path = config.dpkg_info_dir().join(format!("{name}.list"));
        let mut list_content = String::new();
        for f in installed_files {
            list_content.push('/');
            list_content.push_str(f.trim_start_matches('/'));
            list_content.push('\n');
        }
        fs::write(list_path, list_content)?;

        self.packages.insert(
            name.clone(),
            InstalledPackage {
                name,
                version,
                architecture,
                status: "install ok installed".to_string(),
                provides,
                stanza: control,
            },
        );
        self.save(config)
    }

    /// Read the tracked file list for `name` from `/var/lib/dpkg/info/<name>.list`.
    pub fn list_files(&self, config: &AptConfig, name: &str) -> io::Result<Vec<String>> {
        let list_path = config.dpkg_info_dir().join(format!("{name}.list"));
        if !list_path.exists() {
            return Ok(Vec::new());
        }
        let text = fs::read_to_string(list_path)?;
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Remove an installed package, deleting its tracked files in reverse depth order
    /// while never deleting `/bin/rustbox` or shared system directories.
    pub fn remove_package(&mut self, config: &AptConfig, name: &str) -> io::Result<usize> {
        if !self.is_installed(name) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("package '{name}' is not installed"),
            ));
        }

        let mut files = self.list_files(config, name)?;
        // Remove deepest paths first so empty directories can be cleaned up safely.
        files.sort_by_key(|p| std::cmp::Reverse(p.len()));

        let mut removed = 0usize;
        for rel in &files {
            let trimmed = rel.trim_start_matches('/');
            if trimmed.is_empty() || trimmed == "bin/rustbox" {
                continue;
            }
            let full = config.path(trimmed);
            if let Ok(meta) = fs::symlink_metadata(&full) {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    // Only remove empty non-essential directories.
                    if !is_protected_dir(trimmed) {
                        let _ = fs::remove_dir(&full);
                    }
                } else if fs::remove_file(&full).is_ok() {
                    removed += 1;
                }
            }
        }

        // Remove dpkg info metadata files for this package.
        let info_dir = config.dpkg_info_dir();
        if let Ok(rd) = fs::read_dir(&info_dir) {
            let prefix = format!("{name}.");
            for entry in rd.flatten() {
                let fname = entry.file_name();
                if fname.to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }

        self.packages.remove(name);
        self.save(config)?;
        Ok(removed)
    }
}

pub fn parse_provides(raw: &str) -> Vec<String> {
    raw.split(',')
        .filter_map(|item| {
            let name = item.split('(').next()?.trim();
            let name = name.split(':').next()?.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect()
}

fn is_protected_dir(rel: &str) -> bool {
    matches!(
        rel,
        "bin"
            | "sbin"
            | "lib"
            | "lib64"
            | "usr"
            | "usr/bin"
            | "usr/sbin"
            | "usr/lib"
            | "usr/lib64"
            | "usr/share"
            | "etc"
            | "var"
            | "var/lib"
            | "var/lib/dpkg"
            | "var/lib/apt"
            | "var/cache"
            | "tmp"
            | "dev"
            | "proc"
            | "sys"
            | "root"
    )
}

/// Validate a Debian package name per Debian Policy §5.6.1.
///
/// Package names must be at least 2 characters long, start with an ASCII lowercase
/// letter or digit, and contain only `[a-z0-9+.-]`. This also guarantees the name
/// is safe to join into `/var/lib/dpkg/info/<pkg>.*` without path traversal.
pub fn is_valid_package_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 2 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.'))
}

/// Helper to safely validate and normalize an archive path relative to `root_dir`.
pub fn sanitize_archive_path(raw: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut clean = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => return None,
            Component::Normal(part) => clean.push(part),
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}
