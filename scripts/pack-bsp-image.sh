#!/bin/sh
# Repackage a board-specific BSP SD/eMMC image (.img) combining:
#   - Board kernel image (KERNEL_IMG, e.g. Image / zImage / vmlinuz)
#   - Board Device Tree Blob (DTB_FILE, e.g. bcm2711-rpi-4-b.dtb / rk3588-*.dtb)
#   - Optional initramfs (INITRD_IMG)
#   - RustBox RootFS (ROOTFS_IMG ext4 image, default dist/rootfs-<arch>.ext4)
#   - U-Boot standard extlinux/extlinux.conf boot menu
#
# Usage:
#   BOARD=rpi4 KERNEL_IMG=/path/to/Image DTB_FILE=/path/to/bcm2711-rpi-4-b.dtb \
#       ./scripts/pack-bsp-image.sh

set -eu

BOARD="${BOARD:-generic-arm64}"
ARCH="${ARCH:-arm64}"
DIST_DIR="${DIST_DIR:-dist}"
KERNEL_IMG="${KERNEL_IMG:-}"
DTB_FILE="${DTB_FILE:-}"
INITRD_IMG="${INITRD_IMG:-}"
ROOTFS_IMG="${ROOTFS_IMG:-${DIST_DIR}/rootfs-${ARCH}.ext4}"
OUT_IMG="${OUT_IMG:-${DIST_DIR}/rustbox-bsp-${BOARD}-${ARCH}.img}"
BOOT_MB="${BOOT_MB:-64}"

case "${BOARD}" in
    rpi4|rpi5)
        CONSOLE_ARG="${CONSOLE_ARG:-console=serial0,115200 console=tty1}"
        ROOT_DEV="${ROOT_DEV:-/dev/mmcblk0p2}"
        ;;
    rk3588)
        CONSOLE_ARG="${CONSOLE_ARG:-console=ttyS2,1500000 console=tty1}"
        ROOT_DEV="${ROOT_DEV:-/dev/mmcblk0p2}"
        ;;
    allwinner|sunxi)
        CONSOLE_ARG="${CONSOLE_ARG:-console=ttyS0,115200 console=tty1}"
        ROOT_DEV="${ROOT_DEV:-/dev/mmcblk0p2}"
        ;;
    riscv64)
        CONSOLE_ARG="${CONSOLE_ARG:-console=ttyS0,115200}"
        ROOT_DEV="${ROOT_DEV:-/dev/mmcblk0p2}"
        ;;
    *)
        CONSOLE_ARG="${CONSOLE_ARG:-console=ttyAMA0,115200 console=ttyS0,115200}"
        ROOT_DEV="${ROOT_DEV:-LABEL=rustbox-root}"
        ;;
esac

if [ -z "${KERNEL_IMG}" ] || [ ! -f "${KERNEL_IMG}" ]; then
    echo "Usage: BOARD=<rpi4|rk3588|allwinner|riscv64|generic-arm64> KERNEL_IMG=<path> [DTB_FILE=<path>] [ROOTFS_IMG=<ext4>] $0" >&2
    echo "ERROR: KERNEL_IMG is required and must point to a board kernel binary." >&2
    exit 1
fi

if [ ! -f "${ROOTFS_IMG}" ]; then
    echo "ERROR: ROOTFS_IMG='${ROOTFS_IMG}' not found. Run 'make vm-image ARCH=${ARCH}' first." >&2
    exit 1
fi

for tool in mkfs.vfat mmd mcopy sgdisk; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "ERROR: Required host tool '${tool}' not found (install dosfstools, mtools, gdisk/sgdisk, or run inside Alpine container)." >&2
        exit 1
    fi
done

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

KERNEL_NAME="$(basename "${KERNEL_IMG}")"
BOOT_IMG="${WORK_DIR}/boot.vfat"
truncate -s "${BOOT_MB}M" "${BOOT_IMG}"
mkfs.vfat -F 32 -n BOOT "${BOOT_IMG}" >/dev/null
mmd -i "${BOOT_IMG}" ::/extlinux ::/dtbs

mcopy -i "${BOOT_IMG}" "${KERNEL_IMG}" "::/${KERNEL_NAME}"

DTB_LINE=""
if [ -n "${DTB_FILE}" ] && [ -f "${DTB_FILE}" ]; then
    DTB_NAME="$(basename "${DTB_FILE}")"
    mcopy -i "${BOOT_IMG}" "${DTB_FILE}" "::/dtbs/${DTB_NAME}"
    DTB_LINE="    FDT /dtbs/${DTB_NAME}"
fi

INITRD_LINE=""
if [ -n "${INITRD_IMG}" ] && [ -f "${INITRD_IMG}" ]; then
    INITRD_NAME="$(basename "${INITRD_IMG}")"
    mcopy -i "${BOOT_IMG}" "${INITRD_IMG}" "::/${INITRD_NAME}"
    INITRD_LINE="    INITRD /${INITRD_NAME}"
fi

cat > "${WORK_DIR}/extlinux.conf" <<EOF
TIMEOUT 10
DEFAULT rustbox

LABEL rustbox
    MENU LABEL RustBox OS (${BOARD})
    LINUX /${KERNEL_NAME}
${DTB_LINE}
${INITRD_LINE}
    APPEND ${CONSOLE_ARG} root=${ROOT_DEV} rootwait rw init=/sbin/init
EOF
mcopy -i "${BOOT_IMG}" "${WORK_DIR}/extlinux.conf" "::/extlinux/extlinux.conf"

ROOTFS_BYTES="$(wc -c < "${ROOTFS_IMG}" | tr -d '[:space:]')"
ROOTFS_MB=$(((ROOTFS_BYTES + 1048575) / 1048576))
TOTAL_MB=$((1 + BOOT_MB + ROOTFS_MB + 1))
P2_START=$((2048 + BOOT_MB * 2048))

mkdir -p "$(dirname "${OUT_IMG}")"
rm -f "${OUT_IMG}"
truncate -s "${TOTAL_MB}M" "${OUT_IMG}"
sgdisk -Z "${OUT_IMG}" >/dev/null
sgdisk \
    -n "1:2048:+${BOOT_MB}M"      -t 1:0700 -c 1:BOOT \
    -n "2:${P2_START}:+${ROOTFS_MB}M" -t 2:8300 -c 2:rustbox-root \
    "${OUT_IMG}" >/dev/null

dd if="${BOOT_IMG}"   of="${OUT_IMG}" bs=1M seek=1 conv=notrunc status=none
dd if="${ROOTFS_IMG}" of="${OUT_IMG}" bs=1M seek="$((1 + BOOT_MB))" conv=notrunc status=none

echo "==> BSP image ready: ${OUT_IMG}"
ls -lh "${OUT_IMG}"
echo "Flash to SD/eMMC: dd if=${OUT_IMG} of=/dev/sdX bs=4M status=progress"
