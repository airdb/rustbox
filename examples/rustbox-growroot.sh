#!/bin/sh
# /usr/sbin/rustbox-growroot — First-boot online root partition & ext4 auto-resize.
# Expands the root GPT partition and ext4 filesystem when the backing disk is larger
# than the root partition (e.g. after `qemu-img resize`, cloud VM provisioning, or SD card flash).

set -eu

# 1. Determine the block device backing `/` (pure POSIX sh, no awk)
ROOT_DEV=""
if [ -r /proc/mounts ]; then
    while read -r m_src m_tgt _rest; do
        case "${m_src}" in
            /dev/*)
                if [ "${m_tgt}" = "/" ]; then
                    ROOT_DEV="${m_src}"
                    break
                fi
                ;;
        esac
    done < /proc/mounts
fi
[ -n "${ROOT_DEV}" ] && [ -b "${ROOT_DEV}" ] || exit 0
if command -v readlink >/dev/null 2>&1; then
    RESOLVED_DEV="$(readlink -f "${ROOT_DEV}" 2>/dev/null || true)"
    if [ -n "${RESOLVED_DEV}" ] && [ -b "${RESOLVED_DEV}" ]; then
        ROOT_DEV="${RESOLVED_DEV}"
    fi
fi

DEV_NAME="${ROOT_DEV#/dev/}"

# Split parent disk and partition number:
#   vda2 -> disk=vda, part=2
#   mmcblk0p2 / nvme0n1p2 -> disk=mmcblk0 / nvme0n1, part=2
case "${DEV_NAME}" in
    mmcblk*p[0-9]*|nvme*p[0-9]*|loop*p[0-9]*)
        DISK_NAME="${DEV_NAME%p*}"
        PART_NUM="${DEV_NAME##*p}"
        ;;
    *[0-9])
        DISK_NAME="$(printf '%s' "${DEV_NAME}" | sed 's/[0-9][0-9]*$//')"
        PART_NUM="$(printf '%s' "${DEV_NAME}" | sed 's/^[^0-9]*//')"
        ;;
    *)
        # Unpartitioned whole-disk rootfs (e.g. direct kernel boot on /dev/vda)
        exit 0
        ;;
esac

DISK_DEV="/dev/${DISK_NAME}"
SYS_DISK="/sys/block/${DISK_NAME}"
SYS_PART="${SYS_DISK}/${DEV_NAME}"

[ -b "${DISK_DEV}" ] && [ -r "${SYS_DISK}/size" ] && [ -r "${SYS_PART}/start" ] && [ -r "${SYS_PART}/size" ] || exit 0

DISK_SECTORS="$(cat "${SYS_DISK}/size")"
PART_START="$(cat "${SYS_PART}/start")"
PART_SIZE="$(cat "${SYS_PART}/size")"
PART_END=$((PART_START + PART_SIZE))

# Reserve 34 sectors for GPT backup header; only grow if >= 2 MiB (4096 sectors) free.
FREE_SECTORS=$((DISK_SECTORS - PART_END - 34))
if [ "${FREE_SECTORS}" -lt 4096 ]; then
    exit 0
fi

if ! command -v sfdisk >/dev/null 2>&1 || ! command -v resize2fs >/dev/null 2>&1; then
    exit 0
fi

echo "rustbox-growroot: expanding ${ROOT_DEV} (+$((FREE_SECTORS / 2048)) MiB available on ${DISK_DEV})..."

# Relocate backup GPT header to the end of the enlarged disk if sgdisk is present.
if command -v sgdisk >/dev/null 2>&1; then
    sgdisk -e "${DISK_DEV}" >/dev/null 2>&1 || true
fi

# Extend partition entry in the GPT table without forcing a full-disk BLKRRPART reread.
printf ', +\n' | sfdisk --no-reread -N "${PART_NUM}" --force "${DISK_DEV}" >/dev/null 2>&1 || exit 0

# Compute new partition size from the updated table and notify the live kernel via BLKPG.
NEW_SIZE="$(sfdisk -d "${DISK_DEV}" 2>/dev/null \
    | grep "^${ROOT_DEV}[[:space:]]" \
    | sed -n 's/.*size=[[:space:]]*\([0-9][0-9]*\).*/\1/p' \
    | head -n 1)"

if [ -n "${NEW_SIZE}" ] && [ "${NEW_SIZE}" -gt "${PART_SIZE}" ]; then
    if command -v resizepart >/dev/null 2>&1; then
        resizepart "${DISK_DEV}" "${PART_NUM}" "${NEW_SIZE}" >/dev/null 2>&1 || true
    elif command -v partx >/dev/null 2>&1; then
        partx -u -n "${PART_NUM}" "${DISK_DEV}" >/dev/null 2>&1 || true
    fi
fi

# Online ext4 filesystem expansion (works while `/` is mounted read-write).
resize2fs "${ROOT_DEV}" >/dev/null 2>&1 || true
echo "rustbox-growroot: ${ROOT_DEV} resized."
