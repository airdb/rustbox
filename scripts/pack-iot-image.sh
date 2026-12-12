#!/bin/sh
# Assemble power-loss-safe, A/B OTA-capable RustBox IoT OS images inside Docker:
#   - rustbox-iot-<arch>.img       (GPT: EFI + ro SquashFS slot A + ro SquashFS slot B + rw ext4 overlay data)
#   - rustbox-iot-<arch>.qcow2     (compressed QCOW2 for QEMU / KVM testing)
#   - rootfs-<arch>.squashfs       (standalone SquashFS payload for `rustbox-ota apply`)
#
# Runs 100% in userspace (mksquashfs, mke2fs, mkfs.vfat, mtools, sgdisk, qemu-img).

set -eu

ARCH="${1:-}"
ESP_MB="${ESP_MB:-48}"
SLOT_MB="${SLOT_MB:-32}"
DATA_MB="${DATA_MB:-64}"
OUT_DIR="${OUT_DIR:-/iot-out}"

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
WORK_DIR="/tmp/iot-work"
ROOTFS_DIR="${WORK_DIR}/rootfs"
INITRD_DIR="${WORK_DIR}/initramfs"
DATA_DIR="${WORK_DIR}/data"

rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}" "${ROOTFS_DIR}" "${INITRD_DIR}" "${DATA_DIR}/upper" "${DATA_DIR}/work" "${OUT_DIR}"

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
            *"=>"*) lib="$(printf '%s\n' "$line" | awk '{print $3}')" ;;
            /*)     lib="$(printf '%s\n' "$line" | awk '{print $1}')" ;;
        esac
        if [ -n "$lib" ] && [ -e "$lib" ]; then
            lib_base="$(basename "$lib")"
            if [ ! -e "${dest_root}/usr/lib/${lib_base}" ]; then
                cp -L "$lib" "${dest_root}/usr/lib/${lib_base}"
            fi
        fi
    done
}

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

KERNEL_IMG="/boot/vmlinuz-virt"
if [ ! -f "${KERNEL_IMG}" ]; then
    KERNEL_IMG="$(find /boot -maxdepth 1 -name 'vmlinuz*' -type f | head -n 1)"
fi
KVER="$(ls -1 /lib/modules | head -n 1)"
echo "==> Building RustBox IoT OS (${ARCH}, kernel: ${KVER})"

# 1. Assemble RustBox IoT RootFS (destined for read-only SquashFS)
mkdir -p \
    "${ROOTFS_DIR}/bin" "${ROOTFS_DIR}/sbin" \
    "${ROOTFS_DIR}/usr/bin" "${ROOTFS_DIR}/usr/sbin" \
    "${ROOTFS_DIR}/usr/lib" "${ROOTFS_DIR}/usr/lib64" \
    "${ROOTFS_DIR}/usr/local/bin" "${ROOTFS_DIR}/usr/local/sbin" \
    "${ROOTFS_DIR}/usr/local/lib" "${ROOTFS_DIR}/usr/local/share" \
    "${ROOTFS_DIR}/etc/init.d" "${ROOTFS_DIR}/etc/apt/sources.list.d" \
    "${ROOTFS_DIR}/etc/alternatives" "${ROOTFS_DIR}/etc/ssl/certs" \
    "${ROOTFS_DIR}/etc/dropbear" "${ROOTFS_DIR}/etc/wpa_supplicant" \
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
cp /src/examples/rustbox-nocloud.sh "${ROOTFS_DIR}/usr/sbin/rustbox-nocloud"
chmod 0755 "${ROOTFS_DIR}/usr/sbin/rustbox-nocloud"
cp /src/examples/rustbox-ota.sh "${ROOTFS_DIR}/usr/sbin/rustbox-ota"
chmod 0755 "${ROOTFS_DIR}/usr/sbin/rustbox-ota"
cp /src/examples/rustbox-hw.sh "${ROOTFS_DIR}/usr/sbin/rustbox-hw"
chmod 0755 "${ROOTFS_DIR}/usr/sbin/rustbox-hw"

printf 'rustbox-iot\n' > "${ROOTFS_DIR}/etc/hostname"
printf '127.0.0.1\tlocalhost rustbox-iot\n::1\t\tlocalhost rustbox-iot\n' > "${ROOTFS_DIR}/etc/hosts"

BUILD_ID="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
RUSTBOX_VER="$("${ROOTFS_DIR}/bin/rustbox" --version)"
printf 'NAME="RustBox IoT OS"\nID=rustbox\nVERSION_ID="0.1"\nPRETTY_NAME="RustBox IoT OS 0.1 (SquashFS+OverlayFS A/B)"\nBUILD_ID="%s"\nHOME_URL="https://github.com/airdb/rustbox"\nRUSTBOX_VERSION="%s"\n' \
    "${BUILD_ID}" "${RUSTBOX_VER}" > "${ROOTFS_DIR}/etc/os-release"

# Install core networking, SSH, kmod, blkid, and optional wireless/peripheral tools (when IOT_EXTRAS=1)
for bin in \
    /sbin/ip /sbin/dhcpcd /usr/sbin/dhcpcd \
    /usr/sbin/dropbear /usr/bin/dropbearkey \
    /sbin/modprobe /sbin/insmod /sbin/lsmod \
    /sbin/blkid \
    /sbin/wpa_supplicant /usr/sbin/wpa_supplicant /usr/sbin/iw /sbin/iw \
    /usr/sbin/i2cdetect /usr/bin/gpiodetect /usr/bin/gpioget /usr/bin/gpioset; do
    [ -x "$bin" ] && copy_bin_with_libs "$bin" "${ROOTFS_DIR}"
done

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

copy_kernel_modules "${KVER}" "${ROOTFS_DIR}" \
    virtio_pci virtio_mmio virtio_blk virtio_scsi virtio_net virtio_console \
    sd_mod sr_mod cdrom ahci nvme e1000 e1000e \
    ext4 vfat isofs squashfs overlay nls_cp437 nls_iso8859-1 nls_utf8 nls_ascii \
    i6300esb softdog

# 2. Build Read-Only SquashFS rootfs image
SQUASH_IMG="${OUT_DIR}/rootfs-${ARCH}.squashfs"
echo "==> Building read-only SquashFS rootfs..."
mksquashfs "${ROOTFS_DIR}" "${SQUASH_IMG}" -comp gzip -noappend -quiet
ls -lh "${SQUASH_IMG}"

SQUASH_BYTES="$(wc -c < "${SQUASH_IMG}" | tr -d '[:space:]')"
SLOT_BYTES=$((SLOT_MB * 1024 * 1024))
if [ "${SQUASH_BYTES}" -gt "${SLOT_BYTES}" ]; then
    echo "ERROR: SquashFS (${SQUASH_BYTES} bytes) exceeds SLOT_MB=${SLOT_MB} (${SLOT_BYTES} bytes). Increase SLOT_MB." >&2
    exit 1
fi

# 3. Build IoT initramfs (SquashFS + OverlayFS + power-loss fallback + factory reset)
echo "==> Building IoT OverlayFS initramfs..."
mkdir -p \
    "${INITRD_DIR}/bin" "${INITRD_DIR}/sbin" \
    "${INITRD_DIR}/usr/bin" "${INITRD_DIR}/usr/sbin" \
    "${INITRD_DIR}/usr/lib" "${INITRD_DIR}/dev" \
    "${INITRD_DIR}/proc" "${INITRD_DIR}/sys" \
    "${INITRD_DIR}/run" "${INITRD_DIR}/lower" \
    "${INITRD_DIR}/data" "${INITRD_DIR}/newroot" "${INITRD_DIR}/etc"

ln -sf usr/lib "${INITRD_DIR}/lib"
cp /src/rustbox-static "${INITRD_DIR}/bin/rustbox"
chmod 0755 "${INITRD_DIR}/bin/rustbox"

for cmd in sh mount umount mkdir rm cat sleep head echo ls; do
    ln -sf rustbox "${INITRD_DIR}/bin/${cmd}"
done

for bin in /sbin/modprobe /sbin/insmod /sbin/blkid /sbin/switch_root /usr/sbin/switch_root; do
    [ -x "$bin" ] && copy_bin_with_libs "$bin" "${INITRD_DIR}"
done

copy_kernel_modules "${KVER}" "${INITRD_DIR}" \
    virtio_pci virtio_mmio virtio_blk virtio_scsi sd_mod ahci nvme \
    squashfs overlay ext4 vfat

cat > "${INITRD_DIR}/init" <<'EOF'
#!/bin/sh
export PATH="/sbin:/usr/sbin:/bin:/usr/bin"

/bin/mount -t proc proc /proc 2>/dev/null || true
/bin/mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/mount -t sysfs sysfs /sys 2>/dev/null || true

for mod in virtio_pci virtio_mmio virtio_blk squashfs overlay ext4; do
    modprobe "$mod" 2>/dev/null || true
done

ROOT_DEV=""
DATA_DEV="LABEL=rustbox-data"
INIT_BIN="/sbin/init"
FACTORY_RESET=0

for arg in $(cat /proc/cmdline); do
    case "$arg" in
        root=*)                  ROOT_DEV="${arg#root=}" ;;
        rustbox.data=*)          DATA_DEV="${arg#rustbox.data=}" ;;
        init=*)                  INIT_BIN="${arg#init=}" ;;
        rustbox.factory_reset=1) FACTORY_RESET=1 ;;
    esac
done
[ -n "$ROOT_DEV" ] || ROOT_DEV="PARTLABEL=rootfs-a"

resolve_dev() {
    spec="$1"
    case "$spec" in
        LABEL=*|UUID=*|PARTLABEL=*|PARTUUID=*)
            blkid -t "$spec" -o device 2>/dev/null | head -n 1
            ;;
        *)
            [ -b "$spec" ] && printf '%s\n' "$spec"
            ;;
    esac
}

RESOLVED_ROOT=""
FALLBACK_LOADED=0
i=0
while [ "$i" -lt 100 ]; do
    RESOLVED_ROOT="$(resolve_dev "$ROOT_DEV" || true)"
    if [ -n "$RESOLVED_ROOT" ] && [ -b "$RESOLVED_ROOT" ]; then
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

if [ -z "$RESOLVED_ROOT" ]; then
    echo "rustbox-iot-initramfs: ERROR: root slot '$ROOT_DEV' not found"
    exec /bin/sh
fi

mkdir -p /lower /data /newroot
/bin/mount -t squashfs -o ro "$RESOLVED_ROOT" /lower || {
    echo "rustbox-iot-initramfs: ERROR: failed to mount SquashFS '$RESOLVED_ROOT'"
    exec /bin/sh
}

# Mount writable OverlayFS backing partition; fall back to in-memory tmpfs if damaged (never brick!)
RESOLVED_DATA="$(resolve_dev "$DATA_DEV" || true)"
if [ -n "$RESOLVED_DATA" ] && [ -b "$RESOLVED_DATA" ] && /bin/mount -t ext4 -o rw "$RESOLVED_DATA" /data 2>/dev/null; then
    if [ "$FACTORY_RESET" = "1" ] || [ -f /data/.factory_reset ]; then
        echo "rustbox-iot-initramfs: performing factory reset (wiping OverlayFS upper layer)..."
        rm -rf /data/upper /data/work /data/.factory_reset
    fi
else
    echo "rustbox-iot-initramfs: WARN: writable data partition unavailable, falling back to RAM tmpfs overlay"
    /bin/mount -t tmpfs tmpfs /data
fi

mkdir -p /data/upper /data/work
/bin/mount -t overlay overlay -o "lowerdir=/lower,upperdir=/data/upper,workdir=/data/work" /newroot || {
    echo "rustbox-iot-initramfs: ERROR: failed to mount OverlayFS"
    exec /bin/sh
}

/bin/umount /proc 2>/dev/null || true
/bin/umount /sys 2>/dev/null || true
/bin/umount /dev 2>/dev/null || true

exec switch_root /newroot "$INIT_BIN"
EOF
chmod 0755 "${INITRD_DIR}/init"

INITRAMFS_IMG="${WORK_DIR}/initramfs.cpio.gz"
(cd "${INITRD_DIR}" && find . -print0 | cpio -0 -o -H newc --quiet | gzip -9 > "${INITRAMFS_IMG}")

# 4. Build writable OverlayFS ext4 data partition
echo "==> Creating OverlayFS data partition (${DATA_MB} MiB)..."
DATA_IMG="${WORK_DIR}/data.ext4"
truncate -s "${DATA_MB}M" "${DATA_IMG}"
mke2fs -q -t ext4 -d "${DATA_DIR}" -L rustbox-data -m 0 -F "${DATA_IMG}"

# 5. Build UEFI GRUB with A/B OTA rollback logic & initial grubenv
echo "==> Building UEFI GRUB with A/B OTA state machine..."
cat > "${WORK_DIR}/grub-embed.cfg" <<'EOF'
insmod part_gpt
insmod part_msdos
insmod fat
insmod ext2
insmod search
insmod search_fs_file
insmod configfile
insmod loadenv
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

set ota_slot=a
set ota_next_slot=""
set ota_try_count=0
if [ -f /boot/grub/grubenv ]; then
    load_env -f /boot/grub/grubenv
fi

set active_slot="\$ota_slot"
if [ -n "\$ota_next_slot" ]; then
    if [ "\$ota_try_count" = "1" ]; then
        set active_slot="\$ota_next_slot"
        set ota_try_count=0
        save_env -f /boot/grub/grubenv ota_slot ota_next_slot ota_try_count
    fi
fi

if [ "\$active_slot" = "b" ]; then
    set root_part="PARTLABEL=rootfs-b"
else
    set active_slot="a"
    set root_part="PARTLABEL=rootfs-a"
fi

echo "RustBox IoT OS (${ARCH}, slot \${active_slot}) — booting (press Esc for menu)..."

menuentry "RustBox IoT OS (${ARCH} · Active Slot)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=\${root_part} rustbox.slot=\${active_slot} init=/sbin/init
    initrd /boot/initramfs.cpio.gz
}

menuentry "RustBox IoT OS (${ARCH} · Force Slot A)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=PARTLABEL=rootfs-a rustbox.slot=a init=/sbin/init
    initrd /boot/initramfs.cpio.gz
}

menuentry "RustBox IoT OS (${ARCH} · Force Slot B)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=PARTLABEL=rootfs-b rustbox.slot=b init=/sbin/init
    initrd /boot/initramfs.cpio.gz
}

menuentry "RustBox IoT OS (${ARCH} · Factory Reset)" {
    linux /boot/vmlinuz ${CONSOLE_ARG} root=\${root_part} rustbox.slot=\${active_slot} rustbox.factory_reset=1 init=/sbin/init
    initrd /boot/initramfs.cpio.gz
}
EOF

# Generate initial 1024-byte grubenv
{
    printf '# GRUB Environment Block\n'
    printf 'ota_slot=a\n'
    printf 'ota_next_slot=\n'
    printf 'ota_try_count=0\n'
} > "${WORK_DIR}/grubenv"
cur_len="$(wc -c < "${WORK_DIR}/grubenv" | tr -d '[:space:]')"
pad=$((1024 - cur_len))
tr '\0' '#' < /dev/zero | head -c "${pad}" >> "${WORK_DIR}/grubenv"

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
mcopy -i "${ESP_IMG}" "${WORK_DIR}/grubenv" "::/boot/grub/grubenv"
mcopy -i "${ESP_IMG}" "${KERNEL_IMG}" "::/boot/vmlinuz"
mcopy -i "${ESP_IMG}" "${INITRAMFS_IMG}" "::/boot/initramfs.cpio.gz"

# 6. Assemble 4-partition GPT IoT disk image (EFI + rootfs-a + rootfs-b + rustbox-data)
echo "==> Assembling 4-partition A/B IoT disk image & QCOW2..."
RAW_IMG="${OUT_DIR}/rustbox-iot-${ARCH}.img"
QCOW2_IMG="${OUT_DIR}/rustbox-iot-${ARCH}.qcow2"
TOTAL_MB=$((1 + ESP_MB + SLOT_MB + SLOT_MB + DATA_MB + 1))

P1_START=2048
P2_START=$((P1_START + ESP_MB * 2048))
P3_START=$((P2_START + SLOT_MB * 2048))
P4_START=$((P3_START + SLOT_MB * 2048))

rm -f "${RAW_IMG}" "${QCOW2_IMG}"
truncate -s "${TOTAL_MB}M" "${RAW_IMG}"
sgdisk -Z "${RAW_IMG}" >/dev/null
sgdisk \
    -n "1:${P1_START}:+${ESP_MB}M"  -t 1:ef00 -c 1:EFI \
    -n "2:${P2_START}:+${SLOT_MB}M" -t 2:8300 -c 2:rootfs-a \
    -n "3:${P3_START}:+${SLOT_MB}M" -t 3:8300 -c 3:rootfs-b \
    -n "4:${P4_START}:+${DATA_MB}M" -t 4:8300 -c 4:rustbox-data \
    "${RAW_IMG}" >/dev/null

dd if="${ESP_IMG}"    of="${RAW_IMG}" bs=1M seek=1 conv=notrunc status=none
dd if="${SQUASH_IMG}" of="${RAW_IMG}" bs=1M seek="$((1 + ESP_MB))" conv=notrunc status=none
dd if="${SQUASH_IMG}" of="${RAW_IMG}" bs=1M seek="$((1 + ESP_MB + SLOT_MB))" conv=notrunc status=none
dd if="${DATA_IMG}"   of="${RAW_IMG}" bs=1M seek="$((1 + ESP_MB + SLOT_MB + SLOT_MB))" conv=notrunc status=none

qemu-img convert -f raw -O qcow2 -c "${RAW_IMG}" "${QCOW2_IMG}"

echo "==> IoT image build complete! Artifacts in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"
