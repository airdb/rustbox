# RustBox OS：面向 VM 主机与 IoT 设备的独立 Linux 系统镜像规划

本文档记录将 **RustBox** 从轻量级容器根文件系统进一步演进为**可独立启动的完整 Linux 操作系统镜像**（用于本地 VM、云主机，以及最终部署到 IoT / 边缘 / 移动嵌入式设备）的架构设计、缺口分析与分阶段落地方案。

---

## 1. 目标定位

将 RustBox 作为一个真正完整的极简 Linux 发行版来运行：

- **同一套用户态 RootFS 通吃所有平台**：静态 musl 单文件 `/bin/rustbox`（128+ applets + PID 1 `rustbox-init` + `systemctl` + `< 2 MB` 峰值内存的纯 Rust `apt`/`dpkg`）在不同硬件上完全复用。
- **开发验证闭环（macOS / OrbStack）**：在 macOS 本机借助 OrbStack 的 Docker 引擎一键构建系统镜像，用 QEMU / UTM 启动验证真实内核开机流程。
- **最终落地形态（IoT / 嵌入式 / 云 VM）**：
  - 通用 VM / 云主机：`rustbox-<arch>.qcow2` / `.img`（GPT + UEFI + `ext4`）
  - 嵌入式 / 开发板 / IoT 设备：刷写至 SD 卡 / eMMC 的 `.img`（或 SquashFS + OverlayFS 防断电只读根分区），按需替换板级内核与设备树（DTB）。

---

## 2. 现状与缺口对比（容器 vs 独立 OS）

### RustBox 已具备的能力
- **静态多调用单二进制**：`/bin/rustbox`（musl 静态链接，零 glibc 依赖，约 6–8 MB）
- **原生 PID 1**：`rustbox-init`（`/sbin/init`、`/linuxrc`、`halt`、`poweroff`、`reboot`、`systemctl`）
- **交互 Shell 与文本工具**：`brush`（`sh`/`bash`，含内置 Tab 补全）+ 103 个 `uutils/coreutils` + 原生 `grep`/`sed`
- **超低内存包管理**：纯 Rust `apt` / `apt-get` / `dpkg`（可在 64 MB 内存环境中安装 Debian 软件包）
- **基础系统文件**：FHS 目录骨架（含 `/opt`、`/srv`、`/mnt`、`/home`、`/run`）、`/etc/passwd` & `/etc/group`、`/etc/os-release`、预置 `/etc/ssl/certs/ca-certificates.crt`
- **现有打包基础**：`Makefile` 已支持 `make rootfs` 与 `make initramfs`（生成 `rustbox-initramfs.cpio.gz`）

### 独立 OS / VM 仍需补齐的 4 块拼图

| 模块 | 为什么容器不需要 | 独立 OS / IoT 必需方案 |
| --- | --- | --- |
| **1. Linux 内核** | 容器共享宿主机内核 | VM 用 `linux-image-cloud-{arm64,amd64}` 或 Alpine `linux-virt`（自带 `virtio-blk`/`virtio-net`/`ext4`）；IoT 板卡替换为板级内核 + DTB |
| **2. 磁盘分区与引导** | Docker 直接挂载目录 | GPT + FAT32 ESP（UEFI GRUB / EFI stub）+ `ext4` 根分区；微虚拟机/开发期可直启 `vmlinuz` + `initramfs` + `rootfs.ext4` |
| **3. 开机挂载工具** | 宿主机挂载 `/proc`/`/sys`/`/dev` | 需 `mount` / `umount`（建议在 `rustbox-init` 中用纯 Rust 调用 `libc::mount` / `umount2` 原生实现，约 150 行、零外部依赖） |
| **4. 联网与远程登录** | 容器由 Docker 注入网卡与 `exec` | `ip`（`iproute2`）+ DHCP 客户端（`udhcpc` / `dhcpcd`）+ 轻量 SSH（IoT 推荐 `dropbear`，约 200 KB；云主机可选 `openssh-server`） |

---

## 3. 目标镜像架构与产物规划

### 3.1 标准可启动整盘镜像布局（`~45–65 MB`）

```text
rustbox-<arch>.img / rustbox-<arch>.qcow2 (GPT)
├── 分区 1: EFI System Partition (FAT32, ~32 MB)
│   ├── /EFI/BOOT/BOOTAA64.EFI  (或 BOOTX64.EFI)
│   ├── /boot/vmlinuz           (Linux 内核)
│   └── /boot/initramfs.cpio.gz (最小引导盘，挂载根分区)
└── 分区 2: RootFS (ext4, 自动扩容或固定小容量)
    ├── /bin/rustbox + 全部 applet 软链接 (/sbin/init 为 PID 1)
    ├── /etc/inittab + /etc/init.d/rcS + /etc/fstab + /etc/hostname
    ├── /etc/ssl/certs/ca-certificates.crt + /etc/apt/sources.list
    ├── 最小联网与 SSH: ip + udhcpc/dhcpcd + dropbear
    └── /lib/modules/<kernel-ver>/ (按需裁剪的网卡/存储/Wi-Fi 驱动)
```

### 3.2 一键构建产物（建议输出到 `dist/`）

在 macOS（OrbStack）下通过容器内构建（`make vm-image`，不污染 macOS 宿主机环境），一次输出三类产物：

1. **`dist/rustbox-<arch>.img`**：GPT + UEFI 裸盘镜像，可直接 `dd` 烧录到 SD 卡 / U 盘 / eMMC，或导入 UTM / VirtualBox。
2. **`dist/rustbox-<arch>.qcow2`**：压缩写时复制磁盘镜像，可直接用于 QEMU / KVM / Proxmox / 云平台导入。
3. **`dist/vmlinuz-<arch>` + `dist/initramfs-<arch>.cpio.gz` + `dist/rootfs-<arch>.ext4`**：无 bootloader 直启套件，适合 QEMU 快速调试、Firecracker 微虚拟机及嵌入式 U-Boot 启动。

---

## 4. macOS + OrbStack 环境下的运行方式对比

| 方式 | 机制 | 适用场景 | 命令形态 |
| --- | --- | --- | --- |
| **OrbStack Machine（`.tar.zst`）** | 共享 OrbStack 内核的轻量 Linux 主机 | 日常本机开发、`orb -m rustbox`、`/mnt/mac` 文件互通（~5–10 MB） | `orb import -n rustbox rustbox-orb.tar.zst` |
| **QEMU / UTM 完整 VM（`.qcow2` / `.img`）** | 独立 Linux 内核 + `rustbox-init` PID 1 完整开机 | 验证真实操作系统开机、内核驱动、磁盘挂载、DHCP/SSH，对齐 IoT 行为 | `qemu-system-aarch64 ...` 或 UTM 导入 |
| **IoT / SBC 真实硬件（`.img`）** | 替换板级内核/DTB + 复用同一套 RustBox RootFS | 树莓派 / RK3588 / 全志 / 工控网关 / 边缘设备 | `dd if=rustbox-arm64.img of=/dev/sdX bs=4M status=progress` |

> 说明：OrbStack 的 `orb import` 仅支持 `.tar.zst` 格式的 Linux Machine 归档，不支持直接引导独立内核的 `.iso` / `.qcow2`；但可以直接复用 OrbStack 里的 Docker 引擎来运行 Linux 构建容器生成 `.img` / `.qcow2`。

---

## 5. 建议参考的 OS 启动配置模板

### 5.1 `/etc/fstab`（`examples/fstab.os`）
```text
proc        /proc     proc      defaults,nosuid,nodev,noexec  0  0
sysfs       /sys      sysfs     defaults,nosuid,nodev,noexec  0  0
devtmpfs    /dev      devtmpfs  mode=0755,nosuid              0  0
devpts      /dev/pts  devpts    gid=5,mode=620                0  0
tmpfs       /run      tmpfs     mode=0755,nosuid,nodev        0  0
tmpfs       /tmp      tmpfs     mode=1777,nosuid,nodev        0  0
```

### 5.2 `/etc/init.d/rcS`（`examples/rcS.os`）
```sh
#!/bin/sh
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

# 1. 挂载内核虚拟文件系统并重挂根分区为读写
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts /dev/shm /proc /sys /run /tmp
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devpts devpts /dev/pts 2>/dev/null || true
mount -t tmpfs tmpfs /run 2>/dev/null || true
mount -t tmpfs tmpfs /tmp 2>/dev/null || true
mount -o remount,rw / 2>/dev/null || true

# 2. 设置主机名
[ -r /etc/hostname ] && hostname "$(cat /etc/hostname)" 2>/dev/null || hostname rustbox

# 3. 拉起回环网卡与首个以太网卡（DHCP）
if command -v ip >/dev/null 2>&1; then
    ip link set lo up 2>/dev/null || true
    for iface in eth0 end0 enp0s1 ens3; do
        if [ -d "/sys/class/net/${iface}" ]; then
            ip link set "$iface" up 2>/dev/null || true
            if command -v udhcpc >/dev/null 2>&1; then
                udhcpc -i "$iface" -b -q 2>/dev/null || true
            elif command -v dhcpcd >/dev/null 2>&1; then
                dhcpcd -b "$iface" 2>/dev/null || true
            fi
            break
        fi
    done
fi

# 4. 启动轻量 SSH（dropbear）
if command -v dropbear >/dev/null 2>&1; then
    mkdir -p /etc/dropbear
    dropbear -R -E 2>/dev/null || true
fi

echo "RustBox OS boot completed."
```

### 5.3 `/etc/inittab`（`examples/inittab.os`）
```text
# RustBox OS /etc/inittab (VM & IoT devices)
::sysinit:/etc/init.d/rcS

# 串口控制台（ARM64 QEMU/树莓派为 ttyAMA0，x86_64 为 ttyS0，物理屏幕为 tty1）
ttyAMA0::respawn:-/bin/bash
ttyS0::respawn:-/bin/bash
tty1::respawn:-/bin/bash

::ctrlaltdel:/sbin/reboot
::shutdown:/bin/sync
::shutdown:/sbin/umount -a -r
```

### 5.4 本机 macOS（Apple Silicon）QEMU 验证命令参考
```bash
# 方式 A：直启内核 + rootfs.ext4（最快，秒级开机）
qemu-system-aarch64 \
  -M virt -accel hvf -cpu host -m 256M -smp 2 \
  -kernel dist/vmlinuz-arm64 \
  -initrd dist/initramfs-arm64.cpio.gz \
  -drive file=dist/rootfs-arm64.ext4,format=raw,if=virtio \
  -append "console=ttyAMA0 root=/dev/vda rw init=/sbin/init" \
  -netdev user,id=net0,hostfwd=tcp::2222-:22 \
  -device virtio-net-pci,netdev=net0 \
  -nographic

# 方式 B：UEFI 整盘镜像启动（与真实主机 / UTM 一致）
qemu-system-aarch64 \
  -M virt -accel hvf -cpu host -m 256M -smp 2 \
  -bios /opt/homebrew/share/qemu/edk2-aarch64-code.fd \
  -drive file=dist/rustbox-arm64.qcow2,format=qcow2,if=virtio \
  -netdev user,id=net0,hostfwd=tcp::2222-:22 \
  -device virtio-net-pci,netdev=net0 \
  -nographic
```

---

## 6. 分阶段实施清单（Roadmap）

### Phase 1：可启动 VM / OS 最小闭环（MVP）
- [x] 在 `crates/rustbox-init` 中新增纯 Rust 原生 `mount` 与 `umount` applet（Linux 使用 `libc::mount` / `libc::umount2`，支持 `-t`、`-o remount,rw`、`-a`、`-r`；非 Linux 平台安全编译无警告）
- [x] 新增 `examples/inittab.os`、`examples/rcS.os`、`examples/fstab.os`
- [x] 新增 `Dockerfile.vm` 与 `scripts/build-vm-image.sh`，在 Docker 容器内集成内核提取、最小网络/SSH 工具（`iproute2`、`udhcpc`/`dhcpcd`、`dropbear`）、GPT/UEFI 引导与 `ext4` / `qcow2` 打包
- [x] 在 `Makefile` 中新增 `make vm-image`（支持 `ARCH=arm64|amd64`）与 `make vm-run`（QEMU 启动）
- [x] 在 GitHub Actions 中新增 QEMU 无头启动冒烟测试（验证内核启动 -> `rustbox-init` PID 1 -> 登录提示符 -> `poweroff` 正常关机）

### Phase 2：云主机与 OrbStack 开发体验增强
- [x] 支持 `make orb-image` 生成兼容 `orb import -n rustbox` 的 `.tar.zst` 归档包
- [x] 支持极简 `NoCloud` / `cloud-init` 配置读取（从 `/dev/sr0` 或元数据盘注入 SSH 公钥、主机名与静态网络）
- [x] 支持首次启动自动扩容根分区（`growpart` / `resize2fs`）

### Phase 3：面向真实 IoT / 移动嵌入式设备加固
- [x] **防断电根文件系统**：只读 `SquashFS` 根分区 + `OverlayFS` 可写数据分区，异常掉电不损坏系统（`make iot-image` / `make iot-run` / `make iot-test`）
- [x] **A/B 双分区 OTA 升级**：双根分区（`rootfs-a` / `rootfs-b`）+ GRUB `grubenv` 启动计数自动回滚（`rustbox-ota status|apply|commit|rollback|factory-reset`）
- [x] **硬件看门狗（Watchdog）集成**：在 `rustbox-init` 主事件循环中原生支持 `/dev/watchdog` 定期喂狗与正常关机 magic-close 解除
- [x] **精简内核与板级 BSP**：提供针对具体设备（树莓派 / RK3588 / 全志 / RISC-V / ARM64）的内核 + DTB 替换打包脚本（`scripts/pack-bsp-image.sh` / `make bsp-image`）
- [x] **无线与外设支持**：提供 `rustbox-hw`（Wi-Fi / 蓝牙 / GPIO / I2C / SPI / 休眠控制）及可选 `IOT_EXTRAS=1` 构建参数集成 `wpa_supplicant` / `iw` / `i2c-tools` / `libgpiod`
