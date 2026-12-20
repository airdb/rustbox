//! End-to-end integration tests for the RustBox multi-call binary:
//! - BusyBox metadata (`--version`, `--list`, `--list-full`, `--install -s`)
//! - `uutils/coreutils` applets (subcommand + symlink `argv[0]` dispatch)
//! - `reubeno/brush` shell (`sh`/`bash`) invoking bundled RustBox applets with empty `PATH`
//! - `rustbox-init` (`init` lifecycle: sysinit -> wait -> once -> respawn -> ctrlaltdel -> shutdown + `reboot`)

use std::fs;
use std::os::unix::fs as unix_fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn rustbox_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustbox"))
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustbox-test-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn list_and_version_include_all_subsystems() {
    let out = Command::new(rustbox_bin())
        .arg("--list")
        .output()
        .expect("run rustbox --list");
    assert!(out.status.success());
    let list = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = list.lines().collect();

    // Coreutils
    assert!(names.contains(&"ls"));
    assert!(names.contains(&"cat"));
    assert!(names.contains(&"sha256sum"));
    assert!(names.contains(&"["));
    assert!(names.contains(&"chmod"));

    // Brush shell
    assert!(names.contains(&"sh"));
    assert!(names.contains(&"bash"));
    assert!(names.contains(&"brush"));

    // Init suite
    assert!(names.contains(&"init"));
    assert!(names.contains(&"linuxrc"));
    assert!(names.contains(&"halt"));
    assert!(names.contains(&"poweroff"));
    assert!(names.contains(&"reboot"));
    assert!(names.contains(&"systemctl"));
    assert!(!names.contains(&"service"));

    // APT / dpkg suite
    assert!(names.contains(&"apt"));
    assert!(names.contains(&"apt-get"));
    assert!(names.contains(&"deb-systemd-helper"));
    assert!(names.contains(&"deb-systemd-invoke"));
    assert!(names.contains(&"dpkg"));
    assert!(names.contains(&"dpkg-divert"));
    assert!(names.contains(&"dpkg-maintscript-helper"));
    assert!(names.contains(&"dpkg-query"));
    assert!(names.contains(&"dpkg-realpath"));
    assert!(names.contains(&"dpkg-statoverride"));
    assert!(names.contains(&"dpkg-trigger"));
    assert!(names.contains(&"invoke-rc.d"));
    assert!(names.contains(&"update-alternatives"));
    assert!(names.contains(&"update-rc.d"));

    // Native text utilities
    assert!(names.contains(&"grep"));
    assert!(names.contains(&"egrep"));
    assert!(names.contains(&"fgrep"));
    assert!(names.contains(&"sed"));

    // Native archive & system utilities
    assert!(names.contains(&"tar"));
    assert!(names.contains(&"gzip"));
    assert!(names.contains(&"gunzip"));
    assert!(names.contains(&"zcat"));
    assert!(names.contains(&"find"));
    assert!(names.contains(&"xargs"));
    assert!(names.contains(&"ps"));
    assert!(names.contains(&"free"));
    assert!(names.contains(&"locale"));
    assert!(names.contains(&"which"));
    assert!(names.contains(&"clear"));
    assert!(names.contains(&"su"));

    let full = Command::new(rustbox_bin())
        .arg("--list-full")
        .output()
        .expect("run rustbox --list-full");
    assert!(full.status.success());
    let full_list = String::from_utf8_lossy(&full.stdout);
    assert!(full_list.lines().any(|l| l == "sbin/init"));
    assert!(full_list.lines().any(|l| l == "bin/mount"));
    assert!(full_list.lines().any(|l| l == "bin/umount"));
    assert!(full_list.lines().any(|l| l == "bin/sh"));
    assert!(full_list.lines().any(|l| l == "bin/ls"));
    assert!(full_list.lines().any(|l| l == "bin/grep"));
    assert!(full_list.lines().any(|l| l == "bin/sed"));
    assert!(full_list.lines().any(|l| l == "usr/bin/apt"));
    assert!(full_list.lines().any(|l| l == "usr/bin/dpkg"));
    assert!(full_list.lines().any(|l| l == "usr/bin/dpkg-divert"));
    assert!(full_list.lines().any(|l| l == "usr/bin/dpkg-maintscript-helper"));
    assert!(full_list.lines().any(|l| l == "usr/bin/dpkg-query"));
    assert!(full_list.lines().any(|l| l == "usr/bin/dpkg-trigger"));
    assert!(full_list.lines().any(|l| l == "usr/bin/update-alternatives"));
    assert!(full_list.lines().any(|l| l == "usr/bin/locale"));
    assert!(full_list.lines().any(|l| l == "linuxrc"));

    let short_ver = Command::new(rustbox_bin())
        .arg("-v")
        .output()
        .expect("run rustbox -v");
    assert!(short_ver.status.success());
    let short_ver_str = String::from_utf8_lossy(&short_ver.stdout);
    assert!(
        short_ver_str.starts_with("RustBox v"),
        "unexpected -v output: {short_ver_str}"
    );
    assert!(
        short_ver_str.contains("built ") && short_ver_str.contains(" UTC"),
        "-v should include UTC build timestamp: {short_ver_str}"
    );
    assert!(
        !short_ver_str.contains("applets"),
        "-v should stay concise without subsystem/applet list: {short_ver_str}"
    );

    let ver = Command::new(rustbox_bin())
        .arg("--version")
        .output()
        .expect("run rustbox --version");
    assert!(ver.status.success());
    let ver_str = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_str.starts_with("RustBox v"),
        "unexpected --version output: {ver_str}"
    );
    assert!(
        ver_str.contains("built ") && ver_str.contains(" UTC"),
        "--version should include UTC build timestamp: {ver_str}"
    );
    assert!(
        ver_str.contains("applets"),
        "--version should include applet count: {ver_str}"
    );
}

#[test]
fn coreutils_subcommand_and_symlink_dispatch() {
    let tmp = unique_temp_dir("coreutils");
    let file = tmp.join("hello.txt");
    fs::write(&file, "hello rustbox\n").unwrap();

    // Subcommand form: `rustbox cat <file>`
    let out = Command::new(rustbox_bin())
        .args(["cat", file.to_str().unwrap()])
        .output()
        .expect("run rustbox cat");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello rustbox\n");

    // BusyBox `--install -s` symlink installation
    let rootfs = tmp.join("rootfs");
    let install = Command::new(rustbox_bin())
        .args(["--install", "-s", rootfs.to_str().unwrap()])
        .output()
        .expect("run rustbox --install -s");
    assert!(
        install.status.success(),
        "install stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    // Invoke via installed symlink `/usr/bin/wc` and `/bin/echo`
    let wc_out = Command::new(rootfs.join("usr/bin/wc"))
        .args(["-w", file.to_str().unwrap()])
        .output()
        .expect("run symlinked wc");
    assert!(wc_out.status.success());
    assert!(String::from_utf8_lossy(&wc_out.stdout).trim().starts_with('2'));

    let echo_out = Command::new(rootfs.join("bin/echo"))
        .arg("symlink-ok")
        .output()
        .expect("run symlinked echo");
    assert!(echo_out.status.success());

    // Portable relative symlink mode (`--install -s --relative`)
    let rel_rootfs = tmp.join("rel-rootfs");
    let rel_install = Command::new(rustbox_bin())
        .args(["--install", "-s", "--relative", rel_rootfs.to_str().unwrap()])
        .output()
        .expect("run rustbox --install -s --relative");
    assert!(rel_install.status.success());
    assert_eq!(
        fs::read_link(rel_rootfs.join("bin/sh")).unwrap(),
        PathBuf::from("rustbox")
    );
    assert_eq!(
        fs::read_link(rel_rootfs.join("sbin/init")).unwrap(),
        PathBuf::from("../bin/rustbox")
    );
    assert_eq!(
        fs::read_link(rel_rootfs.join("usr/bin/wc")).unwrap(),
        PathBuf::from("../../bin/rustbox")
    );
    assert_eq!(
        fs::read_link(rel_rootfs.join("linuxrc")).unwrap(),
        PathBuf::from("bin/rustbox")
    );
    assert_eq!(String::from_utf8_lossy(&echo_out.stdout).trim(), "symlink-ok");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn brush_shell_executes_bundled_rustbox_applets_without_path() {
    let tmp = unique_temp_dir("shell");
    let sample = tmp.join("data.txt");
    fs::write(&sample, "c\na\nb\n").unwrap();

    // Even with an empty PATH, brush's bundled shims resolve `sort`, `tr`, `grep`, and `sed` inside rustbox!
    let script = format!(
        "sort '{}' | tr a-z A-Z | grep -v '^B$' | sed 's/^/line:/'",
        sample.display()
    );
    let out = Command::new(rustbox_bin())
        .args(["sh", "-c", &script])
        .env("PATH", "")
        .output()
        .expect("run rustbox sh -c");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "line:A\nline:C\n");

    // Also test symlinked `sh` invocation directly via argv[0]
    let sh_link = tmp.join("sh");
    unix_fs::symlink(rustbox_bin(), &sh_link).unwrap();
    let out2 = Command::new(&sh_link)
        .args(["-c", "echo $((21 * 2))"])
        .env("PATH", "")
        .output()
        .expect("run symlinked sh");
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "42");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn init_dry_run_and_full_lifecycle_with_reboot_applet() {
    let tmp = unique_temp_dir("init");
    let log_file = tmp.join("events.log");
    let inittab = tmp.join("inittab");
    let bin = rustbox_bin();

    // Use rustbox's own bundled `sh` for every inittab action!
    let inittab_content = format!(
        "# Test inittab\n\
         ::sysinit:{bin} sh -c 'echo sysinit >> {log}'\n\
         ::wait:{bin} sh -c 'echo wait >> {log}'\n\
         ::once:{bin} sh -c 'echo once >> {log}'\n\
         ::respawn:{bin} sh -c 'echo respawn_start >> {log}; sleep 30'\n\
         ::ctrlaltdel:{bin} sh -c 'echo ctrlaltdel >> {log}'\n\
         ::shutdown:{bin} sh -c 'echo shutdown >> {log}'\n",
        bin = bin.display(),
        log = log_file.display()
    );
    fs::write(&inittab, &inittab_content).unwrap();

    // 1. Verify --dry-run succeeds and prints parsed entries.
    let dry = Command::new(&bin)
        .args(["init", "--dry-run", "-f", inittab.to_str().unwrap()])
        .output()
        .expect("run init --dry-run");
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("sysinit"));
    assert!(dry_out.contains("respawn"));
    assert!(dry_out.contains("shutdown"));

    // 2. Launch `rustbox init --no-pid1-check` and drive the full lifecycle.
    let mut child = Command::new(&bin)
        .args([
            "init",
            "--no-pid1-check",
            "--shutdown-grace-ms",
            "300",
            "-f",
            inittab.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rustbox init");

    let init_pid = child.id();

    // Wait until sysinit, wait, once, and respawn_start have all been logged.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let content = fs::read_to_string(&log_file).unwrap_or_default();
        if content.contains("sysinit")
            && content.contains("wait")
            && content.contains("once")
            && content.contains("respawn_start")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for boot events; log so far:\n{content}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // 3. Send SIGINT to verify ctrlaltdel action.
    unsafe {
        libc::kill(init_pid as i32, libc::SIGINT);
    }
    let cad_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let content = fs::read_to_string(&log_file).unwrap_or_default();
        if content.contains("ctrlaltdel") {
            break;
        }
        assert!(
            Instant::now() < cad_deadline,
            "timed out waiting for ctrlaltdel; log so far:\n{content}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // 4. Trigger graceful reboot using `rustbox reboot -n` targeting our init PID!
    let reboot = Command::new(&bin)
        .args(["reboot", "-n"])
        .env("RUSTBOX_INIT_PID", init_pid.to_string())
        .output()
        .expect("run rustbox reboot -n");
    assert!(
        reboot.status.success(),
        "reboot stderr: {}",
        String::from_utf8_lossy(&reboot.stderr)
    );

    let status = child.wait().expect("wait for init exit");
    assert!(status.success(), "init exited with {status}");

    let final_log = fs::read_to_string(&log_file).unwrap();
    let lines: Vec<&str> = final_log.lines().collect();
    // Verify strict BusyBox phase ordering: sysinit before wait before shutdown.
    let idx_sysinit = lines.iter().position(|&l| l == "sysinit").unwrap();
    let idx_wait = lines.iter().position(|&l| l == "wait").unwrap();
    let idx_ctrlaltdel = lines.iter().position(|&l| l == "ctrlaltdel").unwrap();
    let idx_shutdown = lines.iter().position(|&l| l == "shutdown").unwrap();
    assert!(idx_sysinit < idx_wait);
    assert!(idx_wait < idx_ctrlaltdel);
    assert!(idx_ctrlaltdel < idx_shutdown);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn init_sighup_reloads_inittab_and_poweroff_shuts_down() {
    let tmp = unique_temp_dir("reload");
    let ready = tmp.join("ready.txt");
    let marker = tmp.join("reloaded.txt");
    let inittab = tmp.join("inittab");
    let bin = rustbox_bin();

    fs::write(
        &inittab,
        format!(
            "::respawn:{bin} sh -c 'echo ready > {ready}; sleep 30'\n",
            bin = bin.display(),
            ready = ready.display()
        ),
    )
    .unwrap();

    let mut child = Command::new(&bin)
        .args([
            "init",
            "--no-pid1-check",
            "--shutdown-grace-ms",
            "200",
            "-f",
            inittab.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn init");

    let init_pid = child.id();

    // Wait until init has installed its signal handlers and entered the supervised loop.
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::read_to_string(&ready)
            .map(|s| s.trim() == "ready")
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "timed out waiting for init to enter supervised loop"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Update inittab to add a new respawn entry that writes a marker file, then send SIGHUP.
    let updated = format!(
        "::respawn:{bin} sh -c 'echo reloaded > {marker}; sleep 30'\n",
        bin = bin.display(),
        marker = marker.display()
    );
    fs::write(&inittab, updated).unwrap();
    unsafe {
        libc::kill(init_pid as i32, libc::SIGHUP);
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fs::read_to_string(&marker)
            .map(|s| s.trim() == "reloaded")
            .unwrap_or(false)
        {
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for SIGHUP reload");
        thread::sleep(Duration::from_millis(50));
    }

    let poweroff = Command::new(&bin)
        .args(["poweroff", "-n"])
        .env("RUSTBOX_INIT_PID", init_pid.to_string())
        .output()
        .expect("run rustbox poweroff -n");
    assert!(poweroff.status.success());

    let status = child.wait().expect("wait for init");
    assert!(status.success());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn archive_find_xargs_and_sysutils_work_end_to_end() {
    let tmp = unique_temp_dir("p1-applets");
    let src = tmp.join("tree");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), "alpha\n").unwrap();
    fs::write(src.join("sub/b.txt"), "beta\n").unwrap();

    // 1. tar + gzip/zcat roundtrip via brush with empty PATH
    let tgz = tmp.join("bundle.tar.gz");
    let out_dir = tmp.join("extracted");
    let script = format!(
        "tar -czf '{tgz}' -C '{src}' . && \
         tar -tzf '{tgz}' | grep -q 'b.txt' && \
         tar -xzf '{tgz}' -C '{out_dir}' && \
         printf 'hello-zcat\\n' | gzip | zcat",
        tgz = tgz.display(),
        src = src.display(),
        out_dir = out_dir.display(),
    );
    let out = Command::new(rustbox_bin())
        .env("PATH", "")
        .args(["sh", "-euc", &script])
        .output()
        .expect("run tar/gzip/zcat script");
    assert!(
        out.status.success(),
        "tar/gzip/zcat failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello-zcat\n");
    assert_eq!(
        fs::read_to_string(out_dir.join("sub/b.txt")).unwrap(),
        "beta\n"
    );

    // 2. find -print0 | xargs -0 inside brush
    let find_out = Command::new(rustbox_bin())
        .args([
            "sh",
            "-euc",
            &format!(
                "find '{}' -type f -name '*.txt' -print0 | xargs -0 cat | sort",
                src.display()
            ),
        ])
        .output()
        .expect("run find | xargs");
    assert!(
        find_out.status.success(),
        "find|xargs failed: {}",
        String::from_utf8_lossy(&find_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&find_out.stdout), "alpha\nbeta\n");

    // 3. clear outputs ANSI escape sequence
    let clear_out = Command::new(rustbox_bin())
        .arg("clear")
        .output()
        .expect("run rustbox clear");
    assert!(clear_out.status.success());
    assert_eq!(clear_out.stdout, b"\x1b[H\x1b[2J\x1b[3J");

    // 4. which locates rustbox binary in custom PATH
    let bin_dir = rustbox_bin().parent().unwrap().to_path_buf();
    let which_out = Command::new(rustbox_bin())
        .env("PATH", &bin_dir)
        .args(["which", "rustbox"])
        .output()
        .expect("run rustbox which");
    assert!(which_out.status.success());
    assert!(String::from_utf8_lossy(&which_out.stdout).contains("rustbox"));

    // 5. su --help succeeds
    let su_out = Command::new(rustbox_bin())
        .args(["su", "--help"])
        .output()
        .expect("run rustbox su --help");
    assert!(su_out.status.success());
    assert!(String::from_utf8_lossy(&su_out.stdout).contains("Usage: su"));

    // 6. locale env output, charmap query, and -a inside brush with empty PATH
    let locale_out = Command::new(rustbox_bin())
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("LC_NUMERIC", "POSIX")
        .arg("locale")
        .output()
        .expect("run rustbox locale");
    assert!(locale_out.status.success());
    let locale_str = String::from_utf8_lossy(&locale_out.stdout);
    assert!(locale_str.contains("LANG=C.UTF-8\n"));
    assert!(locale_str.contains("LC_CTYPE=\"C.UTF-8\"\n"));
    assert!(locale_str.contains("LC_NUMERIC=POSIX\n"));
    assert!(locale_str.contains("LC_ALL=\n"));

    let charmap_out = Command::new(rustbox_bin())
        .env_clear()
        .env("LANG", "C.UTF-8")
        .args([
            "sh",
            "-euc",
            "locale charmap && locale -a | grep -qx 'C.utf8'",
        ])
        .output()
        .expect("run locale via brush");
    assert!(
        charmap_out.status.success(),
        "locale via brush failed: {}",
        String::from_utf8_lossy(&charmap_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&charmap_out.stdout), "UTF-8\n");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn dpkg_divert_and_trigger_cli() {
    let tmp = unique_temp_dir("dpkg-divert");
    let admindir = tmp.join("var/lib/dpkg");
    fs::create_dir_all(&admindir).unwrap();
    let admin_str = admindir.to_string_lossy().to_string();

    // --truename on an undiverted file returns the path itself.
    let out = Command::new(rustbox_bin())
        .args(["dpkg-divert", "--admindir", &admin_str, "--truename", "/bin/ping"])
        .output()
        .expect("run dpkg-divert --truename");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "/bin/ping\n");

    // --listpackage on an undiverted file outputs nothing and succeeds.
    let out = Command::new(rustbox_bin())
        .args(["dpkg-divert", "--admindir", &admin_str, "--listpackage", "/bin/ping"])
        .output()
        .expect("run dpkg-divert --listpackage");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");

    // Add a package diversion and query --listpackage / --truename / --list.
    let out = Command::new(rustbox_bin())
        .args([
            "dpkg-divert",
            "--admindir",
            &admin_str,
            "--package",
            "iputils-ping",
            "--divert",
            "/bin/ping.distrib",
            "--add",
            "/bin/ping",
        ])
        .output()
        .expect("run dpkg-divert --add");
    assert!(out.status.success());

    let out = Command::new(rustbox_bin())
        .args(["dpkg-divert", "--admindir", &admin_str, "--listpackage", "/bin/ping"])
        .output()
        .expect("run dpkg-divert --listpackage");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "iputils-ping\n");

    let out = Command::new(rustbox_bin())
        .args(["dpkg-divert", "--admindir", &admin_str, "--truename", "/bin/ping"])
        .output()
        .expect("run dpkg-divert --truename");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "/bin/ping.distrib\n");

    let out = Command::new(rustbox_bin())
        .args(["dpkg-divert", "--admindir", &admin_str, "--list"])
        .output()
        .expect("run dpkg-divert --list");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "diversion of /bin/ping to /bin/ping.distrib by iputils-ping\n"
    );

    // dpkg-trigger --check-supported and named trigger succeed.
    let out = Command::new(rustbox_bin())
        .args(["dpkg-trigger", "--check-supported"])
        .output()
        .expect("run dpkg-trigger --check-supported");
    assert!(out.status.success());

    let out = Command::new(rustbox_bin())
        .args(["dpkg-trigger", "--no-await", "man-db"])
        .output()
        .expect("run dpkg-trigger man-db");
    assert!(out.status.success());

    // dpkg-query -W -f and -S against a synthetic status DB + .list file.
    let info_dir = admindir.join("info");
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(
        admindir.join("status"),
        "Package: iputils-ping\n\
         Status: install ok installed\n\
         Architecture: arm64\n\
         Version: 3:20221126-1+deb12u1\n\
         Description: Tools to test reachability\n\n",
    )
    .unwrap();
    fs::write(info_dir.join("iputils-ping.list"), "/usr/bin/ping\n").unwrap();

    let out = Command::new(rustbox_bin())
        .args([
            "dpkg-query",
            "--admindir",
            &admin_str,
            "-W",
            "--showformat=${Status}|${Version}\\n",
            "iputils-ping",
        ])
        .output()
        .expect("run dpkg-query -W");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "install ok installed|3:20221126-1+deb12u1\n"
    );

    let out = Command::new(rustbox_bin())
        .args(["dpkg-query", "--admindir", &admin_str, "-S", "/usr/bin/ping"])
        .output()
        .expect("run dpkg-query -S");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "iputils-ping: /usr/bin/ping\n"
    );

    let _ = fs::remove_dir_all(&tmp);
}
