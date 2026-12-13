# AGENTS.md — Developer & AI Agent Guide for RustBox

This document provides concise architectural context, invariants, and workflows for both human developers and AI coding agents working on **RustBox**.

---

## 1. Project Overview

**RustBox** is a BusyBox-style multi-call single binary written in Rust (Edition 2024, MSRV `1.95.0`). Instead of reimplementing standard Unix utilities and a POSIX shell from scratch, it integrates mature Rust crates into one binary and provides a native BusyBox-compatible PID 1 `init`:

| Subsystem | Source / Crate | Applets Provided |
| --- | --- | --- |
| **Coreutils** | `uutils/coreutils` (`uu_*` `0.13.0`, `uucore` `0.13.0`) | 103 common, Tier-1, and Unix utilities (`ls`, `cat`, `cp`, `chmod`, `chroot`, `sha256sum`, `stat`, `stty`, `[`, etc.) |
| **Shell** | `reubeno/brush` (`brush-shell` `0.5.0`) | `sh`, `ash`, `bash`, `brush` — with all RustBox applets wired as bundled shims |
| **Init Suite** | `crates/rustbox-init` (native to this repo) | `init`, `linuxrc`, `halt`, `poweroff`, `reboot`, `systemctl`, `mount`, `umount` |
| **APT / dpkg** | `crates/rustbox-apt` (native pure-Rust to this repo) | `apt`, `apt-get`, `dpkg`, `dpkg-maintscript-helper`, `dpkg-realpath`, `dpkg-statoverride`, `update-alternatives`, `invoke-rc.d`, `update-rc.d`, `deb-systemd-helper`, `deb-systemd-invoke` |
| **Text Utils** | `crates/rustbox/src/{grep,sed}.rs` (native pure-Rust) | `grep`, `egrep`, `fgrep`, `sed` (backed by `regex`) |
| **Archive Utils** | `crates/rustbox/src/archive.rs` (native pure-Rust) | `tar`, `gzip`, `gunzip`, `zcat` (reusing `tar`/`flate2`/`lzma-rs`/`ruzstd`) |
| **System & Search** | `crates/rustbox/src/{find.rs,sysutils/}` (native pure-Rust) | `find`, `xargs`, `ps`, `free`, `which`, `clear`, PAM-free `su` |

Total default build: **141 applets** in one binary.

---

## 2. Repository Map

```text
rustbox/
├── Cargo.toml                           # Workspace root + size-optimized release profile
├── Makefile                             # Build, test, check, install, rootfs, initramfs, Docker & Compose
├── Dockerfile                           # Multi-stage static musl builder -> FROM scratch (targets: base, init, runtime)
├── Dockerfile.vm                        # Rootless VM / OrbStack / IoT image builder
├── docker-compose.yaml                  # Services: rustbox (shell), rustbox-init (PID 1), rustbox-minimal (profile)
├── examples/
│   ├── inittab                          # Linux rootfs / initramfs /etc/inittab example
│   ├── inittab.local                    # Safe non-PID-1 local demo inittab (macOS/Linux)
│   ├── inittab.docker                   # Container PID 1 /etc/inittab mounted by docker-compose.yaml
│   └── inittab.os                       # Standalone OS / VM /etc/inittab template
└── crates/
    ├── rustbox/                         # Multi-call binary crate
    │   ├── Cargo.toml                   # Feature flags: default = ["coreutils", "shell", "init", "apt", "text", "archive", "utils"]
    │   ├── src/
    │   │   ├── main.rs                  # Entrypoint: bundled fast-path -> argv[0] -> subcommand / meta-flags
    │   │   ├── applets.rs               # Unified Applet registry, FHS InstallDir, bundled_command_map()
    │   │   ├── coreutils.rs             # uutils/coreutils adapter macro (SIGPIPE + Fluent i18n + stdout flush)
    │   │   ├── shell.rs                 # brush-shell integration + exec re-dispatch for subcommand mode
    │   │   ├── installer.rs             # --list, --list-full, --install [-s] [DIR]
    │   │   ├── uptime.rs                # Container & MicroVM-aware uptime wrapper
    │   │   └── {grep,sed,archive,find}.rs, sysutils/  # Native pure-Rust text, archive, search & system utilities
    │   └── tests/
    │       ├── integration.rs           # End-to-end tests: --list, --install, PATH="" brush, init lifecycle, SIGHUP reload
    │       └── parser_fuzz.rs           # Tar path-traversal security and parser fuzz tests
    ├── rustbox-apt/                     # Pure-Rust APT / dpkg / OpenPGP verification crate
    │   ├── Cargo.toml
    │   └── src/                         # cli, config, db, deb, deb822, maintscript, pgp, repo/, resolver, sources, alternatives
    └── rustbox-init/                    # BusyBox-compatible PID 1 library crate (only depends on `libc`)
        ├── Cargo.toml
        └── src/
            ├── lib.rs                   # Public entrypoints: init, linuxrc, halt, poweroff, reboot, systemctl, mount, umount
            ├── inittab.rs               # /etc/inittab parser, 8 BusyBox actions, default table, command tokenizer + unit tests
            ├── signals.rs               # POSIX self-pipe + AtomicBool signal monitor & reset_child_signals()
            ├── process.rs               # Child spawn, setsid, TTY attach (TIOCSCTTY), askfirst prompt, zombie reaping
            ├── init.rs                  # PID 1 state machine (sysinit -> wait -> once -> respawn/reload/shutdown)
            ├── power.rs                 # halt/poweroff/reboot CLI, Linux reboot(2), RUSTBOX_INIT_PID signaling
            ├── mount.rs                 # Pure-Rust Linux mount(2) / umount2(2) applets
            ├── service/                 # Container-friendly systemctl applet (parses .service units without systemd)
            └── watchdog.rs              # Linux /dev/watchdog hardware keepalive & magic-close disarm
```

---

## 3. Dispatch & Execution Architecture

When `rustbox` starts (`crates/rustbox/src/main.rs`), execution flows strictly in this order:

1. **Build applet table**: `applets::all_applets()` returns a sorted `Vec<Applet>` based on enabled Cargo features.
2. **Brush bundled fast path** (`shell` feature):
   - Calls `shell::install_bundled_applets(&applets)` to register all `AppletKind::Direct` functions (coreutils + init suite) into `brush_shell::bundled::install(...)`.
   - Calls `shell::maybe_dispatch_bundled()`: if invoked as `<exe> --invoke-bundled <name> [args...]`, immediately runs that applet and exits without initializing Tokio or shell state.
3. **`argv[0]` multi-call dispatch**:
   - Strips directory prefix and optional leading `-` (login shell convention, e.g., `-sh`).
   - If the name matches a registered applet:
     - `AppletKind::Shell` -> calls `brush_shell::entry::run()` directly in-process.
     - `AppletKind::Direct(fn)` -> runs `fn(raw_args)` and exits.
4. **Subcommand & meta-command dispatch** (invoked as `rustbox ...`):
   - Handles `-h`/`--help`, `-V`/`--version`, `--list`, `--list-full`, `--install [-s] [DIR]`.
   - For `<applet> [args...]`:
     - `AppletKind::Direct(fn)`: sets `uucore::set_utility_is_second_arg()` if `AppletCategory::Coreutils`, then invokes `fn(&raw_args[1..])`.
     - `AppletKind::Shell`: replaces the current process via `CommandExt::exec` with `arg0(applet.name)` (prepending `--sh` for `sh`/`ash` unless a meta flag is passed) so `brush_shell::entry::run()` receives clean `std::env::args()`.
     - Unknown applet: prints `<name>: applet not found` to stderr and exits `127`.

---

## 4. Critical Invariants & Gotchas (Read Before Editing)

1. **`brush_shell::bundled::install` is `OnceLock`-based**:
   - It MUST be called before `brush_shell::entry::run()`, otherwise `brush` initializes its own empty default provider map and ignores later calls.
   - **Do NOT enable `brush-shell/experimental-bundled-coreutils`**: it pulls a separate older `uutils` version (`0.12.0`). RustBox intentionally wires `uu_*` `0.13.0` + `rustbox-init` directly into `brush_shell::bundled::install`.
2. **`uutils/coreutils` runtime initialization**:
   - Every `uu_*::uumain` adapter in `crates/rustbox/src/coreutils.rs` MUST initialize SIGPIPE handling and Fluent localization (`uucore::locale::setup_localization`) via `prepare_uutil(...)` and flush stdout via `finalize_uutil()`. Omitting localization causes raw Fluent keys (e.g., `ls-error-...`) to be printed.
   - Only call `uucore::set_utility_is_second_arg()` in subcommand mode (`rustbox <applet>`), never in symlink `argv[0]` or `--invoke-bundled` mode.
3. **`rustbox-init` must remain single-threaded and async-signal-safe**:
   - Never start a Tokio runtime or spawn background threads inside `rustbox-init` — it relies on `fork`/`pre_exec` and POSIX signals.
   - `handle_signal` (`signals.rs`) and `pre_exec` (`process.rs`) MUST ONLY invoke async-signal-safe POSIX functions (`write`, `read`, `sigaction`, `sigprocmask`, `setsid`, `open`, `dup2`, `close`, `ioctl`, `_exit`).
   - Non-PID-1 dev/test mode (`--no-pid1-check`) MUST NEVER call `kill(-1, ...)` or kernel `reboot(2)`; it must only terminate its own tracked child PIDs and return `0`.
   - Boot phase order is strictly: `sysinit` (blocking) -> `wait` (blocking) -> `once` (non-blocking) -> `respawn` / `askfirst` (supervised loop with crash-loop backoff).
4. **Keep minimal Cargo feature combinations warning-free**:
   - When modifying `crates/rustbox/src/{main,applets,coreutils,shell}.rs`, verify that `--no-default-features --features init` and `--no-default-features --features init,shell` compile with **0 warnings**.
5. **Static musl builds require explicit `--target`**:
   - In `Dockerfile` (and any musl build), ALWAYS pass `--target "${HOST_TRIPLE}"` when setting `RUSTFLAGS="-C target-feature=+crt-static"`. Without `--target`, Cargo applies `+crt-static` to host proc-macros (e.g., `async-recursion`, `uucore_procs`), which fails because proc-macros must be dynamic `.so` libraries.

---

## 5. Common Development Commands

```bash
# Build & test everything
cargo test --workspace
make check          # Verifies workspace + minimal feature combinations (init, init+shell)
make clippy         # Clippy lints
make fmt-check      # Formatting check

# Build profiles & trimmed variants
make                # Release binary (target/release/rustbox)
make debug          # Debug binary
make minimal        # Only init + brush shell
make init-only      # Only rustbox-init

# BusyBox installation & Linux packaging
make install PREFIX=/tmp/rb-install
make rootfs PREFIX=/tmp/rb-rootfs
make initramfs      # Produces rustbox-initramfs.cpio.gz

# Safe local testing of rustbox-init (macOS or Linux, without PID 1)
cargo run -- init --dry-run -f examples/inittab.local
cargo run -- init --no-pid1-check --verbose -f examples/inittab.local
# In another terminal:
RUSTBOX_INIT_PID=<pid> cargo run -- reboot -n

# Docker & Docker Compose (FROM scratch static musl images)
docker compose build
docker compose run --rm rustbox
docker compose up rustbox-init
```

---

## 6. How to Add a New Applet

### Adding a `uutils/coreutils` applet
1. Add `uu_<name> = { version = "0.13.0", optional = true }` to `crates/rustbox/Cargo.toml` and include `"dep:uu_<name>"` in the appropriate feature (`coreutils-common`, `coreutils-tier1`, or `coreutils-unix`).
2. Add a `register_uu!(applets, "<feature>", "<name>", <InstallDir>, uu_<name>);` line in `crates/rustbox/src/coreutils.rs`.
3. Run `cargo test --workspace` and `make check`.

### Adding a native Rust applet (new crate or module)
1. Expose an entry function with signature `pub fn <name>_main(args: Vec<OsString>) -> i32` (receiving `argv[0]` as `args[0]`).
2. Register it in `crates/rustbox/src/applets.rs` (`all_applets()`) with its `InstallDir` and `AppletKind::Direct(<name>_main)`.
   - It will automatically become available via `argv[0]` symlink dispatch, `rustbox <name>`, `--list`/`--list-full`, `--install`, AND inside `brush` shell (`PATH=""` bundled shim)!
3. Add integration coverage in `crates/rustbox/tests/integration.rs`.

---

## 7. Verification Checklist Before Finishing Changes

- [ ] `cargo test --workspace` passes (all unit tests in `rustbox-init` + end-to-end tests in `rustbox`).
- [ ] `make check` passes with **0 compiler warnings** across default, `init`-only, and `init,shell` feature sets.
- [ ] If touching `inittab`, `init`, or `power`, verify both `--dry-run` and live non-PID-1 lifecycle tests (`init_dry_run_and_full_lifecycle_with_reboot_applet`, `init_sighup_reloads_inittab_and_poweroff_shuts_down`).
- [ ] If touching `Dockerfile` or `docker-compose.yaml`, ensure `--target "${HOST_TRIPLE}"` stays intact for static musl compilation and `/etc/inittab` paths match.
