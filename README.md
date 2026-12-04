# RustBox

**RustBox** 是一个用 Rust 构建的 BusyBox 风格多调用单二进制（multi-call binary）工具集。它没有重复造轮子，而是将社区最成熟的三个 Rust 基础组件整合到一个统一的可执行文件中：

1. **[`uutils/coreutils`](https://github.com/uutils/coreutils)**（`v0.13.0`）：100+ 跨平台与 Unix 核心工具（`ls`, `cat`, `cp`, `mv`, `rm`, `chmod`, `chown`, `chroot`, `sha256sum`, `dd`, `df`, `du`, `stat`, `stty`, `timeout`, `[` 等）。
2. **[`reubeno/brush`](https://github.com/reubeno/brush)**（`v0.5.0`）：POSIX / Bash 兼容的现代 Rust Shell，提供 `sh`、`ash`、`bash`、`brush` 四个入口，并将 RustBox 的全部内建 applet 接入 `brush_shell::bundled`——即使在没有任何 `/bin` 软链接的空 `PATH` 容器里，Shell 内部也能直接调用全部 RustBox 命令。
3. **`rustbox-init`**（本项目原生实现）：完整复刻 BusyBox `init/init.c` 与 `init/halt.c` 语义的 PID 1 初始化进程及电源管理工具（`init`、`linuxrc`、`halt`、`poweroff`、`reboot`）。
4. **`rustbox-apt`**（本项目原生纯 Rust 实现）：轻量级 APT / dpkg 客户端（`apt`、`apt-get`、`dpkg`），内置 `rustls + webpki-roots` 根证书，支持 `sources.list` / Deb822 `.sources`、SHA256 校验、依赖解析、纯 Rust `.deb`（`gz`/`xz`/`zst`）解包与 `/var/lib/dpkg/status` 数据库管理，可在 `FROM scratch` 镜像里直接拉取并安装 Debian 软件包。

---

## 项目结构

```text
rustbox/
├── Cargo.toml                      # Workspace 配置与 Release 瘦身配置
├── examples/
│   ├── inittab                     # Linux rootfs / initramfs 生产示例 /etc/inittab
│   └── inittab.local               # macOS / 非 PID 1 本地安全体验用 inittab
└── crates/
    ├── rustbox-init/               # 原生 Rust 实现的 BusyBox init 套件
    │   └── src/
    │       ├── inittab.rs          # /etc/inittab 解析器、8 种 action、默认表、命令分词
    │       ├── signals.rs          # POSIX self-pipe + 原子标志位信号监视器
    │       ├── process.rs          # 子进程派生、TTY 绑定、askfirst 提示、僵尸回收
    │       ├── init.rs             # PID 1 状态机（sysinit -> wait -> once -> respawn/reload/shutdown）
    │       └── power.rs            # halt / poweroff / reboot 与 Linux reboot(2) 系统调用
    └── rustbox/                    # 多调用主二进制（集成 uutils + brush + rustbox-init）
        └── src/
            ├── main.rs             # --invoke-bundled 快速路径 -> argv[0] 分发 -> 子命令分发
            ├── applets.rs          # 统一 Applet 注册表与 FHS 路径映射
            ├── coreutils.rs        # uutils/coreutils v0.13.0 适配层（含本地化与 SIGPIPE 初始化）
            ├── shell.rs            # brush-shell 集成层与 bundled applet 注入
            └── installer.rs        # BusyBox 风格 --list / --list-full / --install [-s] [DIR]
```

---

## 快速开始

### 构建与测试

```bash
# 运行全部单元测试与端到端集成测试
cargo test --workspace

# 构建优化后的 Release 单二进制
cargo build --release
```

### 使用 Makefile（推荐，兼容 BusyBox 习惯）

```bash
make help                           # 查看全部可用 target 与变量
make                                # 构建 release 单二进制（默认）
make debug                          # 构建 debug 版本
make test                           # 运行全部单元与集成测试
make install                        # 安装到 ./_install 并生成全部软链接
make rootfs                         # 组装自包含最小 Linux rootfs（含 /etc/inittab 与 rcS）
make initramfs                      # 打包为可启动的 rustbox-initramfs.cpio.gz
make minimal                        # 仅编译 init + brush（裁剪版）
make musl-x86_64                    # 交叉编译静态 Linux x86_64-unknown-linux-musl 二进制
```

### 按需裁剪（类似 BusyBox menuconfig）

通过 Cargo feature flags 自由组合模块：

```bash
# 默认完整版（coreutils + shell + init）
cargo build --release

# 极简 init + shell（适合最小化 initramfs）
cargo build --release --no-default-features --features init,shell

# 仅保留 rustbox-init
cargo build --release --no-default-features --features init
```

可用 features：
- `coreutils`（包含 `coreutils-common`、`coreutils-tier1`、`coreutils-unix`）
- `shell`（`brush-shell`：`sh` / `ash` / `bash` / `brush`）
- `init`（`rustbox-init`：`init` / `linuxrc` / `halt` / `poweroff` / `reboot`）
- `apt`（`rustbox-apt`：`apt` / `apt-get` / `dpkg`）

---

## BusyBox 风格用法

```bash
# 查看版本与所有已编译 applet
rustbox --help
rustbox --version
rustbox --list
rustbox --list-full

# 子命令方式调用
rustbox ls -la
rustbox sha256sum Cargo.toml
rustbox sh -c 'seq 1 5 | tac'

# 一键生成标准 rootfs 软链接目录（bin/, sbin/, usr/bin/, usr/sbin/, linuxrc）
rustbox --install -s /tmp/rustbox-rootfs
/tmp/rustbox-rootfs/bin/ls -la
/tmp/rustbox-rootfs/bin/sh -c 'echo hello from rustbox'
```

在 `rustbox sh` 中，所有 RustBox 内建工具（包括 `uutils` 与 `init` 套件）已自动注册到 `brush` 的 bundled shim 中，即使 `PATH=""` 也能运行：

```bash
PATH="" rustbox sh -c 'printf "b\na\nc\n" | sort | tr a-z A-Z'
```

---

## `rustbox-init` 详解

`rustbox-init` 完整遵循 BusyBox `init` 的设计哲学（轻量、无 runlevel 负担、基于 `/etc/inittab` 驱动）：

### `/etc/inittab` 格式

```text
<id>:<runlevels>:<action>:<process>
```

支持全部 8 种 BusyBox action：

| Action | 行为说明 |
| --- | --- |
| `sysinit` | 开机最先顺序执行，等待完成后才进入下一阶段 |
| `wait` | 在 `sysinit` 之后顺序执行，等待完成 |
| `once` | 在 `wait` 之后异步启动，不阻塞 |
| `respawn` | 常驻守护，退出后自动重启（含快速崩溃退避保护） |
| `askfirst` | 同 `respawn`，启动前先打印 `Please press Enter to activate this console.` 等待回车 |
| `ctrlaltdel` | 收到 `SIGINT`（Linux Ctrl+Alt+Del）时同步执行 |
| `shutdown` | 关机/重启前同步执行的清理任务（如 `swapoff`、`umount`） |
| `restart` | 收到 `SIGQUIT` 时 `exec` 替换当前 init 进程 |

若 `/etc/inittab` 不存在，自动回退到与 BusyBox 一致的内置默认表（`rcS`、`askfirst -/bin/sh`、`ctrlaltdel /sbin/reboot`、`shutdown`、`restart /sbin/init`）。

### 信号协议（与 BusyBox `init` 一致）

| 信号 | 触发动作 | 对应命令 |
| --- | --- | --- |
| `SIGINT` | 执行 `ctrlaltdel` | Ctrl+Alt+Del |
| `SIGUSR1` | 优雅停机（Halt） | `halt` |
| `SIGUSR2` | 优雅断电（PowerOff） | `poweroff` |
| `SIGTERM` | 优雅重启（Reboot） | `reboot` |
| `SIGHUP` | 热重载 `/etc/inittab`（保留未变进程、停止已删项、拉起新增项） | `kill -HUP 1` |
| `SIGQUIT` | 执行 `restart` 替换 PID 1 | `kill -QUIT 1` |
| `SIGTSTP` / `SIGCONT` | 暂停 / 恢复 respawn 守护 | — |

### 本地安全体验 `init`（无需重启或虚拟机）

```bash
# 1. 检查并打印 inittab 执行计划（dry-run）
rustbox init --dry-run -f examples/inittab.local

# 2. 在非 PID 1 模式下启动受管会话（安全：只管理自身子进程，不调用 kill(-1) 或内核 reboot）
rustbox init --no-pid1-check --verbose -f examples/inittab.local

# 3. 在另一个终端通过 rustbox reboot 发送重启信号，触发 shutdown 钩子并优雅退出
RUSTBOX_INIT_PID=<上面输出的pid> rustbox reboot -n
```

---

## 打包为 Docker 镜像（`FROM scratch`）

项目提供了多阶段 [Dockerfile](Dockerfile)（在 `rust:1-alpine` 中静态链接 musl 二进制，最终产物直接 `FROM scratch`，不包含任何外部操作系统层）：

```bash
# 1. 构建默认 BusyBox 风格镜像（CMD ["/bin/sh"]）
docker build -t rustbox:latest .
docker run --rm -it rustbox:latest

# 2. 构建以 rustbox-init 作为 PID 1 启动的容器镜像
docker build --target init -t rustbox:init .
docker run --rm -it rustbox:init

# 3. 构建裁剪版（仅 init + brush shell）
docker build --build-arg NO_DEFAULT_FEATURES=1 --build-arg FEATURES=init,shell -t rustbox:minimal .

# 4. 多架构构建（amd64 + arm64）
docker buildx build --platform linux/amd64,linux/arm64 -t rustbox:latest .

# 也可直接通过 Makefile 快捷执行：
make docker-build
make docker-run
make docker-build-init
make docker-run-init
```

### 使用 Docker Compose

已提供 [compose.yaml](compose.yaml)（包含 `rustbox`、`rustbox-init` 与 `minimal` profile 下的 `rustbox-minimal` 三个服务）：

```bash
# 构建镜像
docker compose build

# 启动交互式 BusyBox 风格 Shell
docker compose run --rm rustbox

# 以 rustbox-init 作为真实 PID 1 启动容器（挂载 examples/inittab.docker 到 /etc/inittab）
docker compose up rustbox-init
# 修改 examples/inittab.docker 后发送 SIGHUP 测试热重载：
docker compose kill -s HUP rustbox-init

# 构建并运行裁剪版（init + brush）
docker compose --profile minimal run --rm rustbox-minimal

# Makefile 快捷方式：
make compose-build
make compose-shell
make compose-init
make compose-down
```
