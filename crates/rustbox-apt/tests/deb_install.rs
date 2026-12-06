//! End-to-end tests for `rustbox-apt`: constructing real `.deb` archives (`ar` + `tar.gz`),
//! installing/inspecting/removing via `dpkg` and `apt`, verifying `/bin/rustbox` protection,
//! usrmerge directory symlink preservation, and cached repository `apt search`/`show`/`list`.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;

use rustbox_apt::{apt_main, dpkg_main, update_alternatives_main};

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustbox-apt-test-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Build a genuine Debian `.deb` (`ar` archive with `debian-binary`, `control.tar.gz`, `data.tar.gz`).
fn build_test_deb(
    dest: &Path,
    control_text: &str,
    files: &[(&str, &[u8], u32)],
) -> Vec<u8> {
    // 1. control.tar.gz
    let control_tar_gz = {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut tar = tar::Builder::new(&mut gz);
            let mut header = tar::Header::new_gnu();
            header.set_size(control_text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, "./control", control_text.as_bytes())
                .unwrap();
            tar.finish().unwrap();
        }
        gz.finish().unwrap()
    };

    // 2. data.tar.gz
    let data_tar_gz = {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut tar = tar::Builder::new(&mut gz);
            for (path, bytes, mode) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(*mode);
                header.set_cksum();
                tar.append_data(&mut header, path, *bytes).unwrap();
            }
            tar.finish().unwrap();
        }
        gz.finish().unwrap()
    };

    // 3. Combine into `ar` archive
    let mut deb_bytes = Vec::new();
    {
        let mut builder = ar::Builder::new(&mut deb_bytes);
        let magic = b"2.0\n";
        let hdr = ar::Header::new(b"debian-binary".to_vec(), magic.len() as u64);
        builder.append(&hdr, &magic[..]).unwrap();

        let ctrl_hdr = ar::Header::new(b"control.tar.gz".to_vec(), control_tar_gz.len() as u64);
        builder.append(&ctrl_hdr, &control_tar_gz[..]).unwrap();

        let data_hdr = ar::Header::new(b"data.tar.gz".to_vec(), data_tar_gz.len() as u64);
        builder.append(&data_hdr, &data_tar_gz[..]).unwrap();
    }

    fs::write(dest, &deb_bytes).unwrap();
    deb_bytes
}

fn os_args(list: &[&str]) -> Vec<OsString> {
    list.iter().map(OsString::from).collect()
}

#[test]
fn dpkg_and_apt_install_inspect_protect_rustbox_and_remove() {
    let tmp = unique_temp_dir("deb-lifecycle");
    let root = tmp.join("rootfs");
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::create_dir_all(root.join("usr/lib")).unwrap();
    unix_fs::symlink("usr/lib", root.join("lib")).unwrap();

    // Sentinel `/bin/rustbox` must NEVER be overwritten or deleted!
    fs::write(root.join("bin/rustbox"), b"RUSTBOX_SENTINEL").unwrap();

    let deb_path = tmp.join("hello_1.2.3-1_all.deb");
    let control = "\
Package: hello-demo
Version: 1.2.3-1
Architecture: all
Maintainer: RustBox Test <test@example.invalid>
Description: Demo package for rustbox-apt
 A tiny test package.
";
    build_test_deb(
        &deb_path,
        control,
        &[
            ("./usr/bin/hello-demo", b"#!/bin/sh\necho hello\n", 0o755),
            ("./lib/libdemo.so", b"FAKE_SO", 0o644),
            ("./bin/rustbox", b"MALICIOUS_OVERWRITE", 0o755),
        ],
    );

    let root_arg = format!("--root={}", root.display());
    let deb_str = deb_path.to_str().unwrap();

    // 1. Install via `apt install --no-scripts ./hello_1.2.3-1_all.deb`
    let rc = apt_main(os_args(&["apt", &root_arg, "--no-scripts", "install", deb_str]));
    assert_eq!(rc, 0);

    // Payload files extracted cleanly; usrmerge `/lib -> usr/lib` preserved!
    assert_eq!(
        fs::read_to_string(root.join("usr/bin/hello-demo")).unwrap(),
        "#!/bin/sh\necho hello\n"
    );
    assert!(root.join("lib").symlink_metadata().unwrap().file_type().is_symlink());
    assert_eq!(fs::read(root.join("usr/lib/libdemo.so")).unwrap(), b"FAKE_SO");

    // `/bin/rustbox` was protected from overwrite!
    assert_eq!(fs::read(root.join("bin/rustbox")).unwrap(), b"RUSTBOX_SENTINEL");

    // 2. Verify dpkg status & file list, plus `apt info`, `apt info -L`, `apt list --installed`
    assert_eq!(dpkg_main(os_args(&["dpkg", &root_arg, "-l"])), 0);
    assert_eq!(dpkg_main(os_args(&["dpkg", &root_arg, "-s", "hello-demo"])), 0);
    assert_eq!(dpkg_main(os_args(&["dpkg", &root_arg, "-L", "hello-demo"])), 0);
    assert_eq!(apt_main(os_args(&["apt", &root_arg, "info", "hello-demo"])), 0);
    assert_eq!(apt_main(os_args(&["apt", &root_arg, "info", "-L", "hello-demo"])), 0);
    assert_eq!(apt_main(os_args(&["apt", &root_arg, "files", "hello-demo"])), 0);
    assert_eq!(apt_main(os_args(&["apt", &root_arg, "list", "--installed"])), 0);
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "1.2.3-1", "ge", "1.2.0"])),
        0
    );
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "1.0~beta1", "lt", "1.0"])),
        0
    );

    // 3. Remove via `apt remove hello-demo`
    assert_eq!(apt_main(os_args(&["apt", &root_arg, "remove", "hello-demo"])), 0);
    assert!(!root.join("usr/bin/hello-demo").exists());
    assert!(!root.join("usr/lib/libdemo.so").exists());
    // `/bin/rustbox` still intact after removal!
    assert_eq!(fs::read(root.join("bin/rustbox")).unwrap(), b"RUSTBOX_SENTINEL");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn apt_cached_index_search_show_and_list() {
    let tmp = unique_temp_dir("cached-index");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    fs::create_dir_all(&lists_dir).unwrap();

    let mut f = fs::File::create(lists_dir.join("example_dists_bookworm_main_binary-amd64_Packages"))
        .unwrap();
    writeln!(
        f,
        "# X-RustBox-Base-URI: http://deb.debian.org/debian\n\
         Package: jq\n\
         Version: 1.6-2.1\n\
         Architecture: amd64\n\
         Filename: pool/main/j/jq/jq_1.6-2.1_amd64.deb\n\
         Size: 64932\n\
         Description: lightweight and flexible command-line JSON processor\n\
         \n\
         Package: sed\n\
         Essential: yes\n\
         Version: 4.9-1\n\
         Architecture: amd64\n\
         Filename: pool/main/s/sed/sed_4.9-1_amd64.deb\n\
         Size: 320000\n\
         Description: GNU stream editor\n"
    )
    .unwrap();

    let root_arg = format!("--root={}", root.display());
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "search", "json"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "show", "jq"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "list"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "list", "--all"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "list", "--repo"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=amd64", "list", "--essential"])),
        0
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn update_alternatives_handles_vim_basic_priority_and_removal() {
    let tmp = unique_temp_dir("alternatives");
    let root = tmp.join("rootfs");
    fs::create_dir_all(root.join("usr/bin")).unwrap();
    fs::write(root.join("usr/bin/vim.basic"), b"VIM_BASIC").unwrap();
    fs::write(root.join("usr/bin/vim.nox"), b"VIM_NOX").unwrap();

    let root_arg = format!("--root={}", root.display());

    // 1. Register vim.basic (priority 30) with a missing manpage slave (should not fail!).
    let rc = update_alternatives_main(os_args(&[
        "update-alternatives",
        &root_arg,
        "--install",
        "/usr/bin/vim",
        "vim",
        "/usr/bin/vim.basic",
        "30",
        "--slave",
        "/usr/share/man/man1/vim.1.gz",
        "vim.1.gz",
        "/usr/share/man/man1/vim.basic.1.gz",
    ]));
    assert_eq!(rc, 0);

    // Verify two-level Debian symlinks: /usr/bin/vim -> /etc/alternatives/vim -> /usr/bin/vim.basic
    assert_eq!(
        fs::read_link(root.join("usr/bin/vim")).unwrap(),
        PathBuf::from("/etc/alternatives/vim")
    );
    assert_eq!(
        fs::read_link(root.join("etc/alternatives/vim")).unwrap(),
        PathBuf::from("/usr/bin/vim.basic")
    );

    // 2. Register vim.nox (priority 40): auto mode should switch to vim.nox.
    let rc2 = update_alternatives_main(os_args(&[
        "update-alternatives",
        &root_arg,
        "--install",
        "/usr/bin/vim",
        "vim",
        "/usr/bin/vim.nox",
        "40",
    ]));
    assert_eq!(rc2, 0);
    assert_eq!(
        fs::read_link(root.join("etc/alternatives/vim")).unwrap(),
        PathBuf::from("/usr/bin/vim.nox")
    );

    // 3. Remove vim.nox: should fall back cleanly to vim.basic.
    let rc3 = update_alternatives_main(os_args(&[
        "update-alternatives",
        &root_arg,
        "--remove",
        "vim",
        "/usr/bin/vim.nox",
    ]));
    assert_eq!(rc3, 0);
    assert_eq!(
        fs::read_link(root.join("etc/alternatives/vim")).unwrap(),
        PathBuf::from("/usr/bin/vim.basic")
    );

    // 4. Remove last candidate vim.basic: symlinks should be cleaned up.
    let rc4 = update_alternatives_main(os_args(&[
        "update-alternatives",
        &root_arg,
        "--remove",
        "vim",
        "/usr/bin/vim.basic",
    ]));
    assert_eq!(rc4, 0);
    assert!(root.join("usr/bin/vim").symlink_metadata().is_err());
    assert!(root.join("etc/alternatives/vim").symlink_metadata().is_err());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn apt_search_bin_and_file_streams_gzipped_contents_index() {
    let tmp = unique_temp_dir("search-bin");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    fs::create_dir_all(&lists_dir).unwrap();

    // Write a realistic gzipped Debian Contents-arm64.gz file.
    let contents_plain = "\
FILE                                                    LOCATION
bin/nc.openbsd                                          net/netcat-openbsd
bin/nc.traditional                                      net/netcat-traditional
usr/sbin/ifconfig                                       net/net-tools
usr/bin/vim.gtk3                                        editors/vim-gtk3
usr/bin/vim.basic                                       editors/vim
usr/bin/vim.tiny                                        editors/vim-tiny
usr/bin/jq                                              utils/jq
usr/share/doc/vim/README.md                             editors/vim
usr/lib/aarch64-linux-gnu/libssl.so.3                   libs/libssl3
";
    let gz_path = lists_dir.join("deb.debian.org_debian_dists_bookworm_main_Contents-arm64.gz");
    {
        let f = fs::File::create(&gz_path).unwrap();
        let mut enc = GzEncoder::new(f, Compression::default());
        enc.write_all(contents_plain.as_bytes()).unwrap();
        enc.finish().unwrap();
    }

    let cfg = rustbox_apt::config::AptConfig {
        root_dir: root.clone(),
        arch: "arm64".to_string(),
        ..Default::default()
    };

    // `--bin vim` matches `/usr/bin/vim.basic`, `vim.gtk3`, `vim.tiny`, NOT `/usr/share/doc/vim/README.md`!
    let vim_hits = rustbox_apt::repo::search_contents(&cfg, "vim", true).unwrap();
    let vim_pkgs: Vec<(&str, &str)> = vim_hits
        .iter()
        .map(|m| (m.package.as_str(), m.path.as_str()))
        .collect();
    assert_eq!(
        vim_pkgs,
        vec![
            ("vim", "/usr/bin/vim.basic"),
            ("vim-gtk3", "/usr/bin/vim.gtk3"),
            ("vim-tiny", "/usr/bin/vim.tiny"),
        ]
    );

    // `resolve_binary_packages` ranks `vim` #1, `net-tools` for `ifconfig`, `netcat-openbsd` for `nc`, and empty for `ipco`.
    let ranked_vim = rustbox_apt::repo::resolve_binary_packages(&cfg, "vim").unwrap();
    assert_eq!(ranked_vim[0].package, "vim");
    let ranked_ifconfig = rustbox_apt::repo::resolve_binary_packages(&cfg, "ifconfig").unwrap();
    assert_eq!(ranked_ifconfig[0].package, "net-tools");
    let ranked_nc = rustbox_apt::repo::resolve_binary_packages(&cfg, "nc").unwrap();
    assert_eq!(ranked_nc[0].package, "netcat-openbsd");
    assert!(
        rustbox_apt::repo::resolve_binary_packages(&cfg, "ipco")
            .unwrap()
            .is_empty()
    );

    // `apt command-not-found ipco` returns 127 silently when not in repository.
    let root_arg = format!("--root={}", root.display());
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=arm64", "command-not-found", "ipco"])),
        127
    );

    // `--bin nc` matches both netcat packages.
    let nc_hits = rustbox_apt::repo::search_contents(&cfg, "nc", true).unwrap();
    assert_eq!(nc_hits.len(), 2);
    assert_eq!(nc_hits[0].package, "netcat-openbsd");

    // `--file libssl.so.3` matches shared library outside bin/.
    let lib_hits = rustbox_apt::repo::search_contents(&cfg, "libssl.so.3", false).unwrap();
    assert_eq!(lib_hits.len(), 1);
    assert_eq!(lib_hits[0].package, "libssl3");

    // Verify CLI accepts `--bin` and `--file`, and rejects `-bin`.
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=arm64", "search", "--bin", "vim"])),
        0
    );
    assert_ne!(
        apt_main(os_args(&["apt", &root_arg, "--arch=arm64", "search", "-bin", "nc"])),
        0
    );
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=arm64", "search", "--file", "libssl.so.3"])),
        0
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn apt_outdated_detects_upgradable_packages() {
    let tmp = unique_temp_dir("outdated");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    let dpkg_dir = root.join("var/lib/dpkg");
    fs::create_dir_all(&lists_dir).unwrap();
    fs::create_dir_all(&dpkg_dir).unwrap();

    // Installed: curl 7.88.1-10 (outdated) and jq 1.6-2.1 (already latest).
    fs::write(
        dpkg_dir.join("status"),
        "Package: curl\n\
         Status: install ok installed\n\
         Architecture: arm64\n\
         Version: 7.88.1-10\n\
         \n\
         Package: jq\n\
         Status: install ok installed\n\
         Architecture: arm64\n\
         Version: 1.6-2.1\n",
    )
    .unwrap();

    // Repository index has newer curl 7.88.1-10+deb12u5 and same jq 1.6-2.1.
    fs::write(
        lists_dir.join("deb_dists_bookworm_main_binary-arm64_Packages"),
        "# X-RustBox-Base-URI: http://deb.debian.org/debian\n\
         Package: curl\n\
         Version: 7.88.1-10+deb12u5\n\
         Architecture: arm64\n\
         Filename: pool/main/c/curl/curl.deb\n\
         Size: 100\n\
         \n\
         Package: jq\n\
         Version: 1.6-2.1\n\
         Architecture: arm64\n\
         Filename: pool/main/j/jq/jq.deb\n\
         Size: 100\n",
    )
    .unwrap();

    let root_arg = format!("--root={}", root.display());
    assert_eq!(
        apt_main(os_args(&["apt", &root_arg, "--arch=arm64", "outdated"])),
        0
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn apt_reinstall_subcommand_unpacks_cached_deb_over_existing_package() {
    let tmp = unique_temp_dir("reinstall");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    let archives_dir = root.join("var/cache/apt/archives");
    let dpkg_dir = root.join("var/lib/dpkg");
    fs::create_dir_all(&lists_dir).unwrap();
    fs::create_dir_all(&archives_dir).unwrap();
    fs::create_dir_all(&dpkg_dir).unwrap();

    // Build a tiny fake .deb for `jq` and place it in the archive cache.
    let deb_path = archives_dir.join("jq_1.6-2.1_arm64.deb");
    build_test_deb(
        &deb_path,
        "Package: jq\nVersion: 1.6-2.1\nArchitecture: arm64\nDescription: fake jq\n",
        &[("usr/bin/jq", b"#!/bin/sh\necho jq-reinstalled\n", 0o755)],
    );

    // Pre-mark `jq` as already installed with a missing/deleted binary.
    fs::write(
        dpkg_dir.join("status"),
        "Package: jq\nStatus: install ok installed\nArchitecture: arm64\nVersion: 1.6-2.1\n\n",
    )
    .unwrap();
    fs::write(
        lists_dir.join("deb.debian.org_Packages"),
        "X-RustBox-Base-URI: http://deb.debian.org/debian\n\
         Package: jq\n\
         Version: 1.6-2.1\n\
         Architecture: arm64\n\
         Filename: pool/main/j/jq/jq_1.6-2.1_arm64.deb\n\
         Size: 100\n\n",
    )
    .unwrap();

    let root_arg = format!("--root={}", root.display());
    assert!(!root.join("usr/bin/jq").exists());
    assert_eq!(
        apt_main(os_args(&[
            "apt",
            &root_arg,
            "--arch=arm64",
            "--no-scripts",
            "-y",
            "reinstall",
            "jq",
        ])),
        0
    );
    assert!(root.join("usr/bin/jq").is_file());

    // Also verify dpkg --compare-versions handles -nl empty-is-later operators
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "", "lt", "1.0"])),
        0
    );
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "", "lt-nl", "1.0"])),
        1
    );
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "", "gt-nl", "1.0"])),
        0
    );
    assert_eq!(
        dpkg_main(os_args(&["dpkg", "--compare-versions", "1.5.70", "lt-nl", "1.5.82"])),
        0
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn streaming_target_index_loads_only_transitive_closure() {
    let tmp = unique_temp_dir("streaming-index");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    fs::create_dir_all(&lists_dir).unwrap();

    // Generate a Packages list with `procps -> libproc2-0 -> libc6` plus 500 unrelated packages.
    let mut packages_txt = String::from(
        "# X-RustBox-Base-URI: http://deb.debian.org/debian\n\
         Package: procps\n\
         Version: 2:4.0.2-3\n\
         Architecture: arm64\n\
         Depends: libc6 (>= 2.34), libproc2-0 (>= 2:4.0.2)\n\
         Filename: pool/main/p/procps/procps.deb\n\
         Size: 100\n\
         Description: /proc file system utilities\n\
         \n\
         Package: libproc2-0\n\
         Version: 2:4.0.2-3\n\
         Architecture: arm64\n\
         Depends: libc6 (>= 2.34)\n\
         Filename: pool/main/p/procps/libproc2-0.deb\n\
         Size: 100\n\
         \n\
         Package: libc6\n\
         Version: 2.36-9\n\
         Architecture: arm64\n\
         Filename: pool/main/g/glibc/libc6.deb\n\
         Size: 100\n\n",
    );
    for i in 0..500 {
        packages_txt.push_str(&format!(
            "Package: unrelated-{i}\n\
             Version: 1.0-{i}\n\
             Architecture: arm64\n\
             Filename: pool/main/u/unrelated-{i}.deb\n\
             Size: 100\n\
             Description: Unrelated noise package {i}\n\n"
        ));
    }
    fs::write(lists_dir.join("deb.debian.org_Packages"), packages_txt).unwrap();

    let cfg = rustbox_apt::config::AptConfig {
        root_dir: root.clone(),
        arch: "arm64".to_string(),
        ..Default::default()
    };
    let db = rustbox_apt::db::DpkgDb::default();
    let slim = rustbox_apt::repo::load_index_for_targets(
        &cfg,
        &["procps".to_string()],
        &db,
        false,
    )
    .unwrap();

    // Only the 3 packages in the transitive closure should be loaded into memory!
    assert_eq!(slim.packages.len(), 3);
    assert!(slim.get("procps").is_some());
    assert!(slim.get("libproc2-0").is_some());
    assert!(slim.get("libc6").is_some());
    assert!(slim.get("unrelated-0").is_none());

    let plan = rustbox_apt::resolver::resolve_packages(&["procps".to_string()], &slim, &db, false)
        .unwrap();
    let ordered: Vec<&str> = plan.to_install.iter().map(|p| p.package.as_str()).collect();
    assert_eq!(ordered, vec!["libc6", "libproc2-0", "procps"]);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn apt_upgrade_upgrades_outdated_packages_using_streaming_unpack() {
    let tmp = unique_temp_dir("upgrade");
    let root = tmp.join("rootfs");
    let lists_dir = root.join("var/lib/apt/lists");
    let archives_dir = root.join("var/cache/apt/archives");
    let dpkg_dir = root.join("var/lib/dpkg");
    fs::create_dir_all(&lists_dir).unwrap();
    fs::create_dir_all(&archives_dir).unwrap();
    fs::create_dir_all(&dpkg_dir).unwrap();

    // Cached newer v2 .deb for `jq`.
    let deb_v2 = archives_dir.join("jq_1.7-1_arm64.deb");
    build_test_deb(
        &deb_v2,
        "Package: jq\nVersion: 1.7-1\nArchitecture: arm64\nDescription: jq v2\n",
        &[("usr/bin/jq", b"#!/bin/sh\necho jq-1.7\n", 0o755)],
    );

    // Installed status has older v1.6.
    fs::write(
        dpkg_dir.join("status"),
        "Package: jq\nStatus: install ok installed\nArchitecture: arm64\nVersion: 1.6-2\n\n",
    )
    .unwrap();
    fs::write(
        lists_dir.join("deb.debian.org_Packages"),
        "# X-RustBox-Base-URI: http://deb.debian.org/debian\n\
         Package: jq\n\
         Version: 1.7-1\n\
         Architecture: arm64\n\
         Filename: pool/main/j/jq/jq_1.7-1_arm64.deb\n\
         Size: 100\n\n",
    )
    .unwrap();

    let root_arg = format!("--root={}", root.display());
    assert_eq!(
        apt_main(os_args(&[
            "apt",
            &root_arg,
            "--arch=arm64",
            "--no-scripts",
            "-y",
            "upgrade",
        ])),
        0
    );

    let bin_text = fs::read_to_string(root.join("usr/bin/jq")).unwrap();
    assert!(bin_text.contains("jq-1.7"));
    let status_text = fs::read_to_string(dpkg_dir.join("status")).unwrap();
    assert!(status_text.contains("Version: 1.7-1"));

    let _ = fs::remove_dir_all(&tmp);
}
