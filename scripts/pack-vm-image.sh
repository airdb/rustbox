#!/bin/sh
# Assemble bootable RustBox OS VM images inside the Alpine vm-builder container.
# Produces in /out:
#   - rustbox-<arch>.img          (GPT + FAT32 UEFI ESP + ext4 rootfs)
#   - rustbox-<arch>.qcow2        (compressed QCOW2 disk image)
#   - vmlinuz-<arch>              (Linux kernel for direct boot)
#   - initramfs-<arch>.cpio.gz    (minimal initramfs with RustBox + virtio/ext4 drivers)
#   - rootfs-<arch>.ext4          (standalone ext4 root filesystem)
#
# Runs 100% in userspace (mke2fs -d, mkfs.vfat + mtools, sgdisk, qemu-img)
# so no --privileged flag or loop devices are required.

set -eu

ARCH="${1:-}"
ESP_MB="${ESP_MB:-48}"
ROOTFS_MB="${ROOTFS_MB:-128}"
OUT_DIR="${OUT_DIR:-/out}"

case "$(uname -m)" in
    aarch64|arm64)
        DEFAULT_ARCH="arm64"
        GRUB_FORMAT="arm64-efi"
        EFI_BOOT_NAME="BOOTAA64.EFI"
        CONSOLE_ARG="console=tty0 console=ttyAMA0,115200"
        ;;
    x86_64|amd64)
        DEFAULT_ARCH="amd64"
        GRUB_FORMAT="x86_64-efi"
        EFI_BOOT_NAME="BOOTX64.EFI"
        CONSOLE_ARG="console=tty0 console=ttyS0,115200"
        ;;
    *)
        echo "Unsupported container architecture: $(uname -m)" >&2
        exit 1
        ;;
esac

ARCH="${ARCH:-$DEFAULT_ARCH}"
WORK_DIR="/tmp/vm-work"
ROOTFS_DIR="${WORK_DIR}/rootfs"
INITRD_DIR="${WORK_DIR}/initramfs"

rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}" "${ROOTFS_DIR}" "${INITRD_DIR}" "${OUT_DIR}"

# Copy a dynamically linked binary and its musl shared library dependencies
# into <dest_root> (preserving /lib -> usr/lib usrmerge layout).
copy_bin_with_libs() {
    src="$1"
    dest_root="$2"
    dest_path="${3:-$src}"

    [ -x "$src" ] || return 0
    mkdir -p "${dest_root}$(dirname "$dest_path")" "${dest_root}/usr/lib"
    cp -L "$src" "${dest_root}${dest_path}"
    chmod 0755 "${dest_root}${dest_path}"

    ldd "$src" 2>/dev/null | while IFS= read -r line; do
        lib=""
        case "$line" in
            *"=>"*)
                lib="$(printf '%s\n' "$line" | awk '{print $3}')"
                ;;
            /*)
                lib="$(printf '%s\n' "$line" | awk '{print $1}')"
                ;;
        esac
        if [ -n "$lib" ] && [ -e "$lib" ]; then
            lib_base="$(basename "$lib")"
            if [ ! -e "${dest_root}/usr/lib/${lib_base}" ]; then
                cp -L "$lib" "${dest_root}/usr/lib/${lib_base}"
            fi
        fi
    done
}

# Copy kernel modules and all their transitive dependencies using modprobe --show-depends.
copy_kernel_modules() {
    kver="$1"
    dest_root="$2"
    shift 2

    mkdir -p "${dest_root}/lib/modules/${kver}"
    for f in modules.order modules.builtin modules.builtin.modinfo; do
        if [ -f "/lib/modules/${kver}/${f}" ]; then
            cp "/lib/modules/${kver}/${f}" "${dest_root}/lib/modules/${kver}/${f}"
        fi
    done

    for mod in "$@"; do
        modprobe --set-version "${kver}" --show-depends "$mod" 2>/dev/null | while read -r action path _rest; do
            if [ "$action" = "insmod" ] && [ -f "$path" ]; then
                rel="${path#/}"
                mkdir -p "${dest_root}/$(dirname "$rel")"
                cp -n "$path" "${dest_root}/${rel}" 2>/dev/null || true
            fi
        done
    done

    depmod -a -b "${dest_root}" "${kver}"
}

# 1. Locate kernel and module version
KERNEL_IMG="/boot/vmlinuz-virt"
if [ ! -f "${KERNEL_IMG}" ]; then
    KERNEL_IMG="$(find /boot -maxdepth 1 -name 'vmlinuz*' -type f | head -n 1)"
fi
if [ -z "${KERNEL_IMG}" ] || [ ! -f "${KERNEL_IMG}" ]; then
    echo "ERROR: Could not find Linux kernel image in /boot" >&2
    exit 1
fi

KVER="$(ls -1 /lib/modules | head -n 1)"
if [ -z "${KVER}" ]; then
    echo "ERROR: Could not find kernel modules in /lib/modules" >&2
    exit 1
fi
echo "==> Using kernel ${KERNEL_IMG} (modules: ${KVER}, arch: ${ARCH})"

# 2. Assemble RustBox OS RootFS
echo "==> Assembling RustBox OS rootfs..."
mkdir -p \
    "${ROOTFS_DIR}/bin" "${ROOTFS_DIR}/sbin" \
    "${ROOTFS_DIR}/usr/bin" "${ROOTFS_DIR}/usr/sbin" \
    "${ROOTFS_DIR}/usr/lib" "${ROOTFS_DIR}/usr/lib64" \
    "${ROOTFS_DIR}/usr/local/bin" "${ROOTFS_DIR}/usr/local/sbin" \
    "${ROOTFS_DIR}/usr/local/lib" "${ROOTFS_DIR}/usr/local/share" \
    "${ROOTFS_DIR}/etc/init.d" "${ROOTFS_DIR}/etc/apt/sources.list.d" \
    "${ROOTFS_DIR}/etc/alternatives" "${ROOTFS_DIR}/etc/ssl/certs" \
    "${ROOTFS_DIR}/etc/dropbear" \
    "${ROOTFS_DIR}/var/lib/apt/lists" "${ROOTFS_DIR}/var/cache/apt/archives" \
    "${ROOTFS_DIR}/var/lib/dpkg/info" "${ROOTFS_DIR}/var/lib/dpkg/alternatives" \
    "${ROOTFS_DIR}/var/log" "${ROOTFS_DIR}/var/tmp" "${ROOTFS_DIR}/var/www" \
    "${ROOTFS_DIR}/run" "${ROOTFS_DIR}/dev" "${ROOTFS_DIR}/proc" "${ROOTFS_DIR}/sys" \
    "${ROOTFS_DIR}/boot" "${ROOTFS_DIR}/opt" "${ROOTFS_DIR}/home" \
    "${ROOTFS_DIR}/mnt" "${ROOTFS_DIR}/srv" "${ROOTFS_DIR}/tmp" "${ROOTFS_DIR}/root"

chmod 1777 "${ROOTFS_DIR}/tmp" "${ROOTFS_DIR}/var/tmp"
ln -sf usr/lib "${ROOTFS_DIR}/lib"
ln -sf usr/lib64 "${ROOTFS_DIR}/lib64"
ln -sf /run "${ROOTFS_DIR}/var/run"
touch "${ROOTFS_DIR}/var/lib/dpkg/status"

cp /src/rustbox-static "${ROOTFS_DIR}/bin/rustbox"
chmod 0755 "${ROOTFS_DIR}/bin/rustbox"

for rel in $("${ROOTFS_DIR}/bin/rustbox" --list-full); do
    case "$rel" in
        bin/*)      target="rustbox" ;;
        sbin/*)     target="../bin/rustbox" ;;
        usr/bin/*)  target="../../bin/rustbox" ;;
        usr/sbin/*) target="../../bin/rustbox" ;;
        *)          target="bin/rustbox" ;;
    esac
    ln -sf "$target" "${ROOTFS_DIR}/${rel}"
done

# OS configuration files
cp /src/examples/inittab.os "${ROOTFS_DIR}/etc/inittab"
cp /src/examples/rcS.os "${ROOTFS_DIR}/etc/init.d/rcS"
chmod 0755 "${ROOTFS_DIR}/etc/init.d/rcS"
cp /src/examples/fstab.os "${ROOTFS_DIR}/etc/fstab"
cp /src/examples/sources.list "${ROOTFS_DIR}/etc/apt/sources.list"
cp /src/examples/issue "${ROOTFS_DIR}/etc/issue"
cp /src/examples/motd "${ROOTFS_DIR}/etc/motd"
cp /src/examples/profile "${ROOTFS_DIR}/etc/profile"
cp /src/examples/profile "${ROOTFS_DIR}/etc/bash.bashrc"
cp /src/examples/passwd "${ROOTFS_DIR}/etc/passwd"
cp /src/examples/group "${ROOTFS_DIR}/etc/group"
cp /src/examples/nsswitch.conf "${ROOTFS_DIR}/etc/nsswitch.conf"
cp /etc/ssl/certs/ca-certificates.crt "${ROOTFS_DIR}/etc/ssl/certs/ca-certificates.crt"
cp /src/examples/install-latest-go.sh "${ROOTFS_DIR}/usr/local/bin/install-latest-go.sh"
chmod 0755 "${ROOTFS_DIR}/usr/local/bin/install-latest-go.sh"
cp /src/examples/install-latest-mise.sh "${ROOTFS_DIR}/usr/local/bin/install-latest-mise.sh"
chmod 0755 "${ROOTFS_DIR}/usr/local/bin/install-latest-mise.sh"
cp /src/examples/rustbox-growroot.sh "${ROOTFS_DIR}/usr/sbin/rustbox-growroot"
chmod 0755 "${ROOTFS_DIR}/usr/sbin/rustbox-growroot"
cp /src/examples/rustbox-nocloud.sh "${ROOTFS_DIR}/usr/sbin/rustbox-nocloud"
chmod 0755 "${ROOTFS_DIR}/usr/sbin/rustbox-nocloud"

printf 'rustbox\n' > "${ROOTFS_DIR}/etc/hostname"
printf '127.0.0.1\tlocalhost rustbox\n::1\t\tlocalhost rustbox\n' > "${ROOTFS_DIR}/etc/hosts"

BUILD_ID="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
RUSTBOX_VER="$("${ROOTFS_DIR}/bin/rustbox" --version)"
printf 'NAME="RustBox OSFun/Linux"\nID=rustbox\nVERSION_ID="0.1"\nPRETTY_NAME="RustBox OSFun/Linux 0.1"\nBUILD_ID="%s"\nHOME_URL="https://github.com/airdb/rustbox"\nRUSTBOX_VERSION="%s"\n' \
    "${BUILD_ID}" "${RUSTBOX_VER}" > "${ROOTFS_DIR}/etc/os-release"

# Copy minimal networking, SSH, kmod, NoCloud, and online root-resize tools + musl libs
echo "==> Installing minimal network/SSH/kmod/growroot utilities into rootfs..."
for bin in \
    /sbin/ip /sbin/dhcpcd /usr/sbin/dhcpcd \
    /usr/sbin/dropbear /usr/bin/dropbearkey \
    /sbin/modprobe /sbin/insmod /sbin/lsmod \
    /sbin/blkid /sbin/sfdisk /usr/sbin/sgdisk \
    /usr/sbin/resizepart /sbin/resizepart \
    /sbin/resize2fs /usr/sbin/resize2fs; do
    [ -x "$bin" ] && copy_bin_with_libs "$bin" "${ROOTFS_DIR}"
done

# Copy dhcpcd config & hook scripts so DHCP configures IPv4/IPv6 + /etc/resolv.conf
if [ -f /etc/dhcpcd.conf ]; then
    cp /etc/dhcpcd.conf "${ROOTFS_DIR}/etc/dhcpcd.conf"
    grep -Fq "noipv4ll" "${ROOTFS_DIR}/etc/dhcpcd.conf" || printf '\nnoipv4ll\n' >> "${ROOTFS_DIR}/etc/dhcpcd.conf"
fi
for d in /usr/lib/dhcpcd /libexec; do
    if [ -d "$d" ]; then
        mkdir -p "${ROOTFS_DIR}${d}"
        cp -a "$d"/* "${ROOTFS_DIR}${d}/" 2>/dev/null || true
    fi
done

# Copy trimmed VM kernel modules into rootfs (including isofs/sr_mod for NoCloud CD-ROMs)
copy_kernel_modules "${KVER}" "${ROOTFS_DIR}" \
    virtio_pci virtio_mmio virtio_blk virtio_scsi virtio_net virtio_console \
    sd_mod sr_mod cdrom ahci nvme e1000 e1000e ext4 vfat isofs nls_cp437 nls_iso8859-1 nls_utf8 nls_ascii

# 3. Build minimal initramfs (RustBox + kmod + blkid + switch_root + storage/fs modules)
echo "==> Building minimal initramfs..."
mkdir -p \
    "${INITRD_DIR}/bin" "${INITRD_DIR}/sbin" \
    "${INITRD_DIR}/usr/bin" "${INITRD_DIR}/usr/sbin" \
    "${INITRD_DIR}/usr/lib" "${INITRD_DIR}/dev" \
    "${INITRD_DIR}/proc" "${INITRD_DIR}/sys" \
    "${INITRD_DIR}/run" "${INITRD_DIR}/newroot" "${INITRD_DIR}/etc"

ln -sf usr/lib "${INITRD_DIR}/lib"
cp /src/rustbox-static "${INITRD_DIR}/bin/rustbox"
chmod 0755 "${INITRD_DIR}/bin/rustbox"

for cmd in sh mount umount mkdir cat sleep head echo ls; do
    ln -sf rustbox "${INITRD_DIR}/bin/${cmd}"
done

for bin in /sbin/modprobe /sbin/insmod /sbin/blkid /sbin/switch_root /usr/sbin/switch_root; do
    [ -x "$bin" ] && copy_bin_with_libs "$bin" "${INITRD_DIR}"
done

copy_kernel_modules "${KVER}" "${INITRD_DIR}" \
    virtio_pci virtio_mmio virtio_blk virtio_scsi sd_mod ahci nvme ext4 vfat

cat > "${INITRD_DIR}/init" <<'EOF'
#!/bin/sh
export PATH="/sbin:/usr/sbin:/bin:/usr/bin"

# Mount /proc first via explicit /bin/mount (argv[0] dispatch) so /proc/self/exe
# is available for brush bundled commands afterwards.
/bin/mount -t proc proc /proc 2>/dev/null || true
/bin/mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/mount -t sysfs sysfs /sys 2>/dev/null || true

# Load fast-path virtio + ext4 drivers first; only probe scsi/ahci/nvme if root is not yet present.
for mod in virtio_pci virtio_mmio virtio_blk ext4; do
    modprobe "$mod" 2>/dev/null || true
done

ROOT_DEV=""
INIT_BIN="/sbin/init"
for arg in $(cat /proc/cmdline); do
    case "$arg" in
        root=*) ROOT_DEV="${arg#root=}" ;;
        init=*) INIT_BIN="${arg#init=}" ;;
    esac
done
[ -n "$ROOT_DEV" ] || ROOT_DEV="LABEL=rustbox-root"

resolve_root() {
    case "$ROOT_DEV" in
        LABEL=*|UUID=*|PARTUUID=*)
            blkid -t "$ROOT_DEV" -o device 2>/dev/null | head -n 1
            ;;
        *)
            [ -b "$ROOT_DEV" ] && printf '%s\n' "$ROOT_DEV"
            ;;
    esac
}

RESOLVED=""
FALLBACK_LOADED=0
i=0
while [ "$i" -lt 100 ]; do
    RESOLVED="$(resolve_root || true)"
    if [ -n "$RESOLVED" ] && [ -b "$RESOLVED" ]; then
        break
    fi
    if [ "$FALLBACK_LOADED" = "0" ] && [ "$i" -ge 3 ]; then
        FALLBACK_LOADED=1
        for mod in virtio_scsi sd_mod ahci nvme; do
            modprobe "$mod" 2>/dev/null || true
        done
    fi
    sleep 0.1
    i=$((i + 1))
done

if [ -z "$RESOLVED" ]; then
    echo "rustbox-initramfs: ERROR: root device '$ROOT_DEV' not found"
    exec /bin/sh
fi

mkdir -p /newroot
/bin/mount -t ext4 -o rw "$RESOLVED" /newroot || /bin/mount "$RESOLVED" /newroot || {
    echo "rustbox-initramfs: ERROR: failed to mount '$RESOLVED'"
    exec /bin/sh
}

/bin/umount /proc 2>/dev/null || true
/bin/umount /sys 2>/dev/null || true
/bin/umount /dev 2>/dev/null || true

exec switch_root /newroot "$INIT_BIN"
EOF
chmod 0755 "${INITRD_DIR}/init"

INITRAMFS_OUT="${OUT_DIR}/initramfs-${ARCH}.cpio.gz"
(cd "${INITRD_DIR}" && find . -print0 | cpio -0 -o -H newc --quiet | gzip -9 > "${INITRAMFS_OUT}")
cp "${KERNEL_IMG}" "${OUT_DIR}/vmlinuz-${ARCH}"

# 4. Build standalone ext4 rootfs image (userspace mke2fs -d, no loop mount)
echo "==> Creating ext4 rootfs (${ROOTFS_MB} MiB)..."
ROOTFS_IMG="${OUT_DIR}/rootfs-${ARCH}.ext4"
rm -f "${ROOTFS_IMG}"
truncate -s "${ROOTFS_MB}M" "${ROOTFS_IMG}"
mke2fs -q -t ext4 -d "${ROOTFS_DIR}" -L rustbox-root -m 0 -F "${ROOTFS_IMG}"

# 5. Build UEFI GRUB standalone bootloader & FAT32 ESP image (userspace mtools)
echo "==> Building UEFI GRUB (${GRUB_FORMAT} -> /EFI/BOOT/${EFI_BOOT_NAME})..."
cat > "${WORK_DIR}/grub-embed.cfg" <<'EOF'
insmod part_gpt
insmod part_msdos
insmod fat
insmod ext2
insmod search
insmod search_fs_file
insmod configfile
insmod linux
search --no-floppy --file --set=root /boot/vmlinuz
if [ "$root" != "memdisk" ]; then
    configfile ($root)/boot/grub/grub.cfg
fi
EOF

cat > "${WORK_DIR}/grub.cfg" <<EOF
set timeout_style=hidden
set timeout=1
set default=0

echo "RustBox OS (${ARCH}) — booting (press Esc for boot menu)..."

menuentry "RustBox OS (${ARCH})" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=LABEL=rustbox-root rw init=/sbin/init
    initrd /boot/initramfs.cpio.gz
}

menuentry "RustBox OS (${ARCH}, Verbose Debug)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=LABEL=rustbox-root rw init=/sbin/init loglevel=7 debug
    initrd /boot/initramfs.cpio.gz
}

menuentry "RustBox OS (${ARCH}, Emergency Shell)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=LABEL=rustbox-root rw init=/bin/sh
    initrd /boot/initramfs.cpio.gz
}
EOF

grub-mkstandalone \
    -O "${GRUB_FORMAT}" \
    -o "${WORK_DIR}/${EFI_BOOT_NAME}" \
    "boot/grub/grub.cfg=${WORK_DIR}/grub-embed.cfg"

ESP_IMG="${WORK_DIR}/esp.img"
truncate -s "${ESP_MB}M" "${ESP_IMG}"
mkfs.vfat -F 32 -n EFI "${ESP_IMG}" >/dev/null
mmd -i "${ESP_IMG}" ::/EFI ::/EFI/BOOT ::/boot ::/boot/grub
mcopy -i "${ESP_IMG}" "${WORK_DIR}/${EFI_BOOT_NAME}" "::/EFI/BOOT/${EFI_BOOT_NAME}"
mcopy -i "${ESP_IMG}" "${WORK_DIR}/grub.cfg" "::/boot/grub/grub.cfg"
mcopy -i "${ESP_IMG}" "${KERNEL_IMG}" "::/boot/vmlinuz"
mcopy -i "${ESP_IMG}" "${INITRAMFS_OUT}" "::/boot/initramfs.cpio.gz"

# 6. Assemble full GPT disk image (.img) and compressed QCOW2 (.qcow2)
echo "==> Assembling GPT disk image & QCOW2..."
RAW_IMG="${OUT_DIR}/rustbox-${ARCH}.img"
QCOW2_IMG="${OUT_DIR}/rustbox-${ARCH}.qcow2"
TOTAL_MB=$((1 + ESP_MB + ROOTFS_MB + 1))
PART2_START_SECTOR=$((2048 + ESP_MB * 2048))

rm -f "${RAW_IMG}" "${QCOW2_IMG}"
truncate -s "${TOTAL_MB}M" "${RAW_IMG}"
sgdisk -Z "${RAW_IMG}" >/dev/null
sgdisk \
    -n "1:2048:+${ESP_MB}M" -t 1:ef00 -c 1:EFI \
    -n "2:${PART2_START_SECTOR}:+${ROOTFS_MB}M" -t 2:8300 -c 2:rustbox-root \
    "${RAW_IMG}" >/dev/null

dd if="${ESP_IMG}" of="${RAW_IMG}" bs=1M seek=1 conv=notrunc status=none
dd if="${ROOTFS_IMG}" of="${RAW_IMG}" bs=1M seek="$((1 + ESP_MB))" conv=notrunc status=none

qemu-img convert -f raw -O qcow2 -c "${RAW_IMG}" "${QCOW2_IMG}"

echo "==> Build complete! Artifacts in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"
