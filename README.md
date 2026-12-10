# RustBox

> **安全 · 稳定 · 可定制** —— 面向 **AI Agent / 云端代码沙箱** 与 **极简云原生基础镜像** 的纯 Rust 单二进制用户态底座。

**RustBox** 将 **单静态二进制（`FROM scratch`）**、**Rust 内存安全用户态（139 个常用工具 + Bash + PID 1 `init` + 无 systemd 依赖的 `systemctl`）** 与 **原生 Debian APT 生态（按需装包）** 融合为一体：

- **默认极简**：零外部操作系统依赖，单文件启动，攻击面极小，冷启动快。
- **按需扩展**：内置纯 Rust `apt` / `dpkg` 与 `command-not-found`，在容器/沙箱内遇到缺失工具（`jq`、`git`、`curl`、`python3`、`nginx` 等）可直接从标准 Debian 源按需安装。
- **非特权服务管理**：内置无 systemd 依赖的纯 Rust `systemctl`，直接解析 `/lib/systemd/system/*.service`，在普通非特权容器里即可管理服务、查看进程树、内存/CPU 与日志。
- **模块化裁剪**：通过 Cargo features 像 BusyBox `menuconfig` 一样按需组合，从纯 PID 1 守护器到完整可联网装包的沙箱底座一键构建。

---

## 为什么选择 RustBox？

| 维度 | RustBox (`FROM scratch`) | BusyBox / Alpine | Debian Slim | Distroless |
| --- | --- | --- | --- | --- |
| **用户态实现** | 纯 Rust 静态单二进制（内存安全） | C / musl | C / glibc（数百零散文件） | 无 Shell / 无工具 |
| **默认体积与形态** | 单文件 + 软链接，按 feature 自由裁剪 | 极小 | 较重 | 极小 |
| **Shell 与核心工具** | 139 个 applets（`uutils` + `brush` bash + `grep`/`sed` + `tar`/`gzip`/`find`/`xargs`/`ps`/`free`/`su`） | BusyBox ash + 精简命令 | GNU Coreutils + dash/bash | 无 |
| **软件包生态** | 直接兼容标准 **Debian `.deb` / APT 源**（按需安装） | Alpine `apk` | Debian `apt` | 无 |
| **非特权容器 `systemctl`** | **原生支持**（直接解析 `.service` 单元，含状态树与日志） | 不支持 | 报 `not booted with systemd` | 不支持 |
| **适用场景** | **AI Agent 沙箱、云端代码执行、Debug 容器、MicroVM** | 通用轻量容器 | 传统 Debian 应用 | 纯静态生产运行 |

---

## 典型应用场景

1. **AI Agent / 云端代码沙箱底座**：默认极轻、内存安全、冷启动快；Agent 运行时缺什么命令可通过 `apt` 或 `command-not-found` 按需拉取，需要启动 `nginx` / `redis` 等后台服务时直接用 `systemctl` 管理，无需特权容器。
2. **极简可裁剪的专用镜像构建基座**：按 Cargo features 精确裁出不同形态——纯 PID 1 僵尸进程回收器（`init`）、脚本运行底座（`init,shell`）或可动态扩展的完整 Debian 兼容镜像（默认全量）。
3. **Kubernetes / Docker 现场排障工具箱**：作为 `kubectl debug` 临时调试镜像，一键 `apt bootstrap --network -y` 补齐 `ip`、`dig`、`nc`、`ping`、`curl`、`vim`。
4. **轻量 Linux 发行版 / Initramfs / MicroVM**：内置 `make rootfs` 与 `make initramfs`，单个二进制同时承担 `/sbin/init`、`/bin/bash`、coreutils 与包管理器。

---

## 核心组成（默认 139 个 Applets）

| 子系统 | 来源 / Crate | 提供能力 |
| --- | --- | --- |
| **Coreutils** | [`uutils/coreutils`](https://github.com/uutils/coreutils) (`0.13.0`) | 103 个常用及 Unix 核心工具（`ls`、`cat`、`cp`、`chmod`、`chroot`、`sha256sum`、`stat`、`stty`、`[` 等），含容器感知双行 `uptime` |
| **Shell** | [`reubeno/brush`](https://github.com/reubeno/brush) (`0.5.0`) | `sh`、`ash`、`bash`、`brush` —— 全部内建 applet 注册至 `brush_shell::bundled`，即使 `PATH=""` 也能直接运行 |
| **Text Utils** | `crates/rustbox/src/{grep,sed}.rs` | 原生纯 Rust `grep`、`egrep`、`fgrep`、`sed`（基于 `regex`，支持 BRE/ERE、`-i` 原地编辑等） |
| **Archive Utils** | `crates/rustbox/src/archive.rs` | 原生纯 Rust `tar`、`gzip`、`gunzip`、`zcat`（复用现有 `tar`/`flate2`/`lzma-rs`/`ruzstd`，支持自动魔数解压 `.gz`/`.xz`/`.zst`） |
| **System & Search** | `crates/rustbox/src/{find,sysutils}.rs` | 原生纯 Rust `find`、`xargs`、`ps`、`free`、`which`、`clear` 与免 PAM `su` |
| **Init & Service** | `crates/rustbox-init`（原生） | BusyBox 兼容 PID 1 `init`、`linuxrc`、`halt`、`poweroff`、`reboot`，以及无 systemd 依赖的容器版 `systemctl` |
| **APT / dpkg** | `crates/rustbox-apt`（原生纯 Rust） | `apt`、`apt-get`、`dpkg`、`dpkg-maintscript-helper`、`dpkg-realpath`、`dpkg-statoverride`、`update-alternatives`、`invoke-rc.d`、`update-rc.d`、`deb-systemd-helper`、`deb-systemd-invoke` |

---

## 项目结构

```text
rustbox/
├── Cargo.toml                         # Workspace 与 Release 瘦身配置
├── Dockerfile                         # 多阶段静态 musl 构建 -> FROM scratch（base / init / runtime）
├── docker-compose.yaml                # rustbox / rustbox-init / rustbox-minimal 服务编排
├── Makefile                           # 构建、测试、裁剪、rootfs、initramfs 与 Docker 快捷命令
├── changelog/                         # 按日期记录的迭代变更日志
├── docs/                              # 架构与演进规划文档（含 VM / IoT OS 路线图）
├── examples/
│   ├── inittab / inittab.docker       # Linux rootfs / 容器 PID 1 用 /etc/inittab
│   ├── inittab.local                  # macOS / 非 PID 1 本地安全体验用 inittab
│   ├── sources.list                   # 默认 Debian Bookworm HTTPS APT 源配置
│   ├── passwd / group / nsswitch.conf # 标准 Debian base-passwd 静态系统账号与解析配置
│   ├── issue / motd / profile         # 系统标识、登录欢迎横幅、内置 Tab 补全与 command-not-found Hook
│   └── install-latest-{go,mise}.sh    # 内置于 /usr/local/bin 的 Go / mise 一键安装脚本
└── crates/
    ├── rustbox/                       # 多调用主二进制（集成全部子系统）
    │   └── src/
    │       ├── main.rs                # --invoke-bundled 快速路径 -> argv[0] -> 子命令分发
    │       ├── applets.rs             # 统一 Applet 注册表与 FHS 路径映射
    │       ├── coreutils.rs           # uutils/coreutils v0.13.0 适配层（含本地化与 SIGPIPE）
    │       ├── shell.rs               # brush-shell 集成与 bundled applet 注入
    │       ├── uptime.rs              # 容器感知 uptime（宿主机 + 容器双行输出）
    │       ├── grep.rs / sed.rs       # 纯 Rust grep / sed 文本工具
    │       └── installer.rs           # BusyBox 风格 --list / --list-full / --install [-s] [DIR]
    ├── rustbox-init/                  # 单线程异步信号安全的 PID 1 init 与容器版 systemctl
    │   └── src/
    │       ├── inittab.rs             # /etc/inittab 解析器、8 种 action、默认表
    │       ├── signals.rs             # POSIX self-pipe + 原子标志位信号监视器
    │       ├── process.rs             # 子进程派生、TTY 绑定、askfirst、僵尸回收
    │       ├── init.rs                # PID 1 状态机（sysinit -> wait -> once -> respawn/reload/shutdown）
    │       ├── power.rs               # halt / poweroff / reboot 与 Linux reboot(2)
    │       └── service.rs             # 纯 Rust systemctl（解析 .service 单元、/proc 进程树/内存/CPU/日志）
    └── rustbox-apt/                   # 纯 Rust APT / dpkg 与 Debian 维护脚本辅助套件
        └── src/
            ├── repo.rs / resolver.rs  # rustls HTTPS 拉源、SHA256 校验、传递依赖解析与 Contents 检索
            ├── deb.rs / db.rs         # 纯 Rust .deb (gz/xz/zst) 解包、路径保护与 /var/lib/dpkg/status 管理
            ├── alternatives.rs        # 纯 Rust update-alternatives 实现
            ├── maintscript.rs         # dpkg-maintscript-helper / dpkg-realpath / dpkg-statoverride / invoke-rc.d 等
            └── cli.rs                 # apt / apt-get / dpkg CLI（含 bootstrap / reinstall / command-not-found）
```

---

## 快速体验（Docker）

### 直接运行预构建镜像（支持 `linux/amd64` & `linux/arm64`）

```bash
docker run --rm -it airdb/rustbox

# 指定 arm 架构
DOCKER_DEFAULT_PLATFORM=linux/arm64 docker run --rm -it airdb/rustbox

# 指定 X86_64 架构
DOCKER_DEFAULT_PLATFORM=linux/amd64 docker run --rm -it airdb/rustbox

```

进入容器后的典型体验：

```bash
# 1. 按需更新 Debian 源并安装任意软件（或一键 bootstrap 常用工具集）
apt update
apt bootstrap --min --basic --network -y   # 可自由组合: --min | --basic | --network | --full
apt install -y jq nginx
apt reinstall jq

# 2. 按二进制/文件名反查 Debian 软件包
apt search --bin ifconfig
apt search --file /usr/bin/jq

# 3. 交互式 command-not-found（输入未安装命令自动提示安装）
#    可通过 RUSTBOX_AUTO_INSTALL=prompt|yes|0 控制行为
jq --version

# 4. 在普通非特权容器内直接使用 systemctl 管理服务
systemctl start nginx
systemctl status nginx      # 显示 Loaded/Active/Docs/Main PID/Tasks/Memory(peak)/CPU/CGroup 进程树与日志
systemctl reload nginx
systemctl stop nginx
systemctl list-units
```

### 本地构建与双架构发布

```bash
# 本地单架构快速构建与运行（Docker Compose）
docker compose build rustbox
docker compose run --rm rustbox

# 按指定架构通过 Make + Docker Compose 启动交互式 Shell
DOCKER_DEFAULT_PLATFORM=linux/arm64 make compose-shell
DOCKER_DEFAULT_PLATFORM=linux/amd64 make compose-shell

# 以 rustbox-init 作为真实 PID 1 启动容器
docker compose up rustbox-init
docker compose kill -s HUP rustbox-init     # 热重载 /etc/inittab

# 构建裁剪版（仅 init + brush shell）
docker compose --profile minimal run --rm rustbox-minimal

# 多架构构建并推送（linux/amd64 + linux/arm64）
docker buildx build \
  --platform linux/amd64,linux/arm64 \
  -t airdb/rustbox:latest \
  --push .
```

---

## 从源码构建与按需裁剪

### 构建与测试

```bash
# 运行全部单元与集成测试
cargo test --workspace

# 构建优化后的 Release 单二进制
cargo build --release
```

### Makefile 快捷命令

```bash
make help          # 查看全部可用 target 与变量
make               # 构建 release 单二进制（默认）
make test          # 运行全部单元与集成测试
make check         # 校验默认及最小化 feature 组合（0 warning）
make install       # 安装到 ./_install 并生成全部软链接
make rootfs        # 组装自包含最小 Linux rootfs
make initramfs     # 打包为可启动的 rustbox-initramfs.cpio.gz
make minimal       # 仅编译 init + brush（裁剪版）
make musl-x86_64   # 交叉编译静态 Linux x86_64-unknown-linux-musl 二进制
make musl-aarch64  # 交叉编译静态 Linux aarch64-unknown-linux-musl 二进制
```

### 按需裁剪（Cargo Feature Flags）

```bash
# 默认完整版（coreutils + shell + init + apt + text + archive + utils，共 139 个 applets）
cargo build --release

# 极简 init + shell（适合最小化 initramfs / 专用脚本镜像）
cargo build --release --no-default-features --features init,shell

# 仅保留 rustbox-init（极简 PID 1 僵尸进程回收器）
cargo build --release --no-default-features --features init

# init + apt（最小可装包底座）
cargo build --release --no-default-features --features init,apt
```

可用 features：
- `coreutils`（含 `coreutils-common`、`coreutils-tier1`、`coreutils-unix`）
- `shell`（`brush-shell`：`sh` / `ash` / `bash` / `brush`）
- `init`（`rustbox-init`：`init` / `linuxrc` / `halt` / `poweroff` / `reboot` / `systemctl`）
- `apt`（`rustbox-apt`：`apt` / `apt-get` / `dpkg` 及全套 Debian 维护脚本辅助工具）
- `text`（纯 Rust `grep` / `egrep` / `fgrep` / `sed`）
- `archive`（纯 Rust `tar` / `gzip` / `gunzip` / `zcat`）
- `utils`（纯 Rust `find` / `xargs` / `ps` / `free` / `which` / `clear` / 免 PAM `su`）

---

## BusyBox 风格多调用用法

```bash
# 查看精简/完整版本（含编译时间戳、Git SHA 与目标平台）及所有已编译 applet
rustbox -v
rustbox --version
rustbox --list
rustbox --list-full

# 子命令方式调用
rustbox ls -la
rustbox sha256sum Cargo.toml
rustbox sh -c 'printf "b\na\nc\n" | sort | tr a-z A-Z'

# 一键生成标准 rootfs 软链接目录（bin/, sbin/, usr/bin/, usr/sbin/, linuxrc）
rustbox --install -s /tmp/rustbox-rootfs

# 空 PATH 下 brush 内建 shim 依然可用
PATH="" rustbox sh -c 'printf "b\na\nc\n" | sort | grep -v B | sed "s/^/ok:/"'
```

---

## `rustbox-init` 详解

`rustbox-init` 保持单线程与异步信号安全（仅依赖 `libc`），完整遵循 BusyBox `/etc/inittab` 与信号协议：

| Action | 行为说明 |
| --- | --- |
| `sysinit` | 开机最先顺序执行，等待完成后进入下一阶段 |
| `wait` | 在 `sysinit` 之后顺序执行，等待完成 |
| `once` | 在 `wait` 之后异步启动，不阻塞 |
| `respawn` | 常驻守护，退出后自动重启（含快速崩溃退避保护） |
| `askfirst` | 同 `respawn`，启动前等待控制台回车激活 |
| `ctrlaltdel` | 收到 `SIGINT` 时同步执行 |
| `shutdown` | 关机/重启前同步执行的清理任务 |
| `restart` | 收到 `SIGQUIT` 时 `exec` 替换当前 PID 1 |

信号协议：`SIGINT` (`ctrlaltdel`)、`SIGUSR1` (`halt`)、`SIGUSR2` (`poweroff`)、`SIGTERM` (`reboot`)、`SIGHUP` (热重载 `/etc/inittab`)、`SIGQUIT` (`restart`)、`SIGTSTP`/`SIGCONT` (暂停/恢复 respawn)。

### 本地安全体验 `init`（macOS / Linux 非 PID 1）

```bash
# 1. 检查并打印 inittab 执行计划（dry-run）
rustbox init --dry-run -f examples/inittab.local

# 2. 在非 PID 1 模式下启动受管会话（仅管理自身子进程，不会调用 kill(-1) 或内核 reboot）
rustbox init --no-pid1-check --verbose -f examples/inittab.local

# 3. 另一终端触发优雅重启退出
RUSTBOX_INIT_PID=<上面输出的pid> rustbox reboot -n
```
