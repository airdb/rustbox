#!/bin/sh
# /usr/sbin/rustbox-ota — A/B Dual-Slot OTA Updater & Factory Reset for RustBox IoT OS.
#
# Partition layout (GPT, created by `make iot-image`):
#   Partition 1 (EFI / FAT32):          /boot/grub/grubenv (tracks ota_slot, ota_next_slot, ota_try_count)
#   Partition 2 (PARTLABEL=rootfs-a):   Read-only SquashFS slot A
#   Partition 3 (PARTLABEL=rootfs-b):   Read-only SquashFS slot B
#   Partition 4 (LABEL=rustbox-data):   Writable ext4 OverlayFS upper/work partition
#
# Subcommands:
#   status                                     Show active/inactive slot, boot state, and root overlay status
#   apply [--sha256 <hex>] <rootfs.squashfs>   Validate & flash SquashFS image to inactive slot (1-shot trial)
#   commit                                     Confirm current slot as healthy (prevents automatic rollback)
#   rollback                                   Switch active slot back to the alternate slot on next reboot
#   factory-reset                              Schedule OverlayFS data wipe on next boot

set -eu

EFI_MNT="/run/ota-efi"
DATA_MNT="/run/ota-data"

cleanup() {
    /bin/umount "${EFI_MNT}" 2>/dev/null || true
    rmdir "${EFI_MNT}" 2>/dev/null || true
    /bin/umount "${DATA_MNT}" 2>/dev/null || true
    rmdir "${DATA_MNT}" 2>/dev/null || true
}
trap cleanup EXIT

active_slot() {
    for arg in $(cat /proc/cmdline 2>/dev/null || true); do
        case "${arg}" in
            rustbox.slot=a|rustbox.slot=A|root=PARTLABEL=rootfs-a) echo "a"; return 0 ;;
            rustbox.slot=b|rustbox.slot=B|root=PARTLABEL=rootfs-b) echo "b"; return 0 ;;
        esac
    done
    echo "a"
}

inactive_slot() {
    if [ "$(active_slot)" = "a" ]; then
        echo "b"
    else
        echo "a"
    fi
}

find_dev() {
    query="$1"
    if command -v blkid >/dev/null 2>&1; then
        blkid -t "${query}" -o device 2>/dev/null | head -n 1 || true
    fi
}

mount_efi() {
    efi_dev="$(find_dev "LABEL=EFI")"
    [ -n "${efi_dev}" ] || efi_dev="$(find_dev "PARTLABEL=EFI")"
    if [ -z "${efi_dev}" ] || [ ! -b "${efi_dev}" ]; then
        echo "rustbox-ota: ERROR: EFI partition not found" >&2
        exit 1
    fi
    if command -v modprobe >/dev/null 2>&1; then
        modprobe vfat 2>/dev/null || true
        modprobe nls_cp437 2>/dev/null || true
        modprobe nls_iso8859-1 2>/dev/null || true
        modprobe nls_utf8 2>/dev/null || true
        modprobe nls_ascii 2>/dev/null || true
    fi
    mkdir -p "${EFI_MNT}"
    /bin/mount -t vfat -o rw "${efi_dev}" "${EFI_MNT}"
}

# Write a valid 1024-byte GRUB environment block (`# GRUB Environment Block\n` + key=val + `#` padding)
# using pure POSIX shell + RustBox coreutils (no grub-editenv binary needed on target device!).
write_grubenv() {
    env_file="$1"
    slot="$2"
    next_slot="$3"
    try_count="$4"

    tmp="${env_file}.tmp"
    {
        printf '# GRUB Environment Block\n'
        printf 'ota_slot=%s\n' "${slot}"
        printf 'ota_next_slot=%s\n' "${next_slot}"
        printf 'ota_try_count=%s\n' "${try_count}"
    } > "${tmp}"

    cur_len="$(wc -c < "${tmp}" | tr -d '[:space:]')"
    if [ "${cur_len}" -gt 1024 ]; then
        rm -f "${tmp}"
        echo "rustbox-ota: ERROR: grubenv exceeds 1024 bytes" >&2
        exit 1
    fi
    pad=$((1024 - cur_len))
    if [ "${pad}" -gt 0 ]; then
        tr '\0' '#' < /dev/zero | head -c "${pad}" >> "${tmp}"
    fi
    mv "${tmp}" "${env_file}"
    sync
}

read_grubenv_key() {
    env_file="$1"
    key="$2"
    [ -r "${env_file}" ] || return 0
    grep "^${key}=" "${env_file}" 2>/dev/null | head -n 1 | cut -d= -f2- | tr -d '#'
}

cmd_status() {
    cur="$(active_slot)"
    alt="$(inactive_slot)"
    dev_a="$(find_dev "PARTLABEL=rootfs-a")"
    dev_b="$(find_dev "PARTLABEL=rootfs-b")"
    dev_data="$(find_dev "LABEL=rustbox-data")"

    echo "RustBox A/B OTA Status"
    echo "  Active slot:    ${cur}"
    echo "  Inactive slot:  ${alt}"
    echo "  Slot A device:  ${dev_a:-<not found>}"
    echo "  Slot B device:  ${dev_b:-<not found>}"
    echo "  Overlay data:   ${dev_data:-<not found>}"

    if grep -q " / overlay " /proc/mounts 2>/dev/null; then
        echo "  Root mode:      read-only SquashFS + writable OverlayFS (power-loss safe)"
    else
        echo "  Root mode:      standard writable filesystem"
    fi

    if efi_dev="$(find_dev "LABEL=EFI")" && [ -n "${efi_dev}" ]; then
        mount_efi 2>/dev/null || true
        if [ -r "${EFI_MNT}/boot/grub/grubenv" ]; then
            g_slot="$(read_grubenv_key "${EFI_MNT}/boot/grub/grubenv" ota_slot)"
            g_next="$(read_grubenv_key "${EFI_MNT}/boot/grub/grubenv" ota_next_slot)"
            g_try="$(read_grubenv_key "${EFI_MNT}/boot/grub/grubenv" ota_try_count)"
            echo "  Committed slot: ${g_slot:-a}"
            echo "  Pending trial:  ${g_next:-<none>} (remaining tries: ${g_try:-0})"
        fi
    fi
}

block_dev_size_bytes() {
    dev="$1"
    if command -v blockdev >/dev/null 2>&1; then
        sz="$(blockdev --getsize64 "${dev}" 2>/dev/null || true)"
        if [ -n "${sz}" ]; then
            echo "${sz}"
            return 0
        fi
    fi
    dev_base="$(basename "$(readlink -f "${dev}" 2>/dev/null || echo "${dev}")")"
    if [ -r "/sys/class/block/${dev_base}/size" ]; then
        sectors="$(cat "/sys/class/block/${dev_base}/size" 2>/dev/null | tr -d '[:space:]')"
        if [ -n "${sectors}" ]; then
            echo $((sectors * 512))
            return 0
        fi
    fi
    echo ""
}

validate_squashfs_image() {
    img="$1"
    expected_sha256="$2"
    target_dev="$3"

    img_size="$(wc -c < "${img}" | tr -d '[:space:]')"
    if [ -z "${img_size}" ] || [ "${img_size}" -lt 96 ]; then
        echo "rustbox-ota: ERROR: '${img}' is too small (${img_size:-0} bytes) to be a valid SquashFS image" >&2
        exit 1
    fi

    # Verify SquashFS superblock magic (`hsqs` little-endian or `sqsh` big-endian).
    magic="$(head -c 4 "${img}" 2>/dev/null | tr -cd '[:alpha:]' || true)"
    if [ "${magic}" != "hsqs" ] && [ "${magic}" != "sqsh" ]; then
        echo "rustbox-ota: ERROR: '${img}' does not have a valid SquashFS magic header (expected 'hsqs')" >&2
        exit 1
    fi

    if [ -n "${expected_sha256}" ]; then
        if ! command -v sha256sum >/dev/null 2>&1; then
            echo "rustbox-ota: ERROR: sha256sum not found for --sha256 verification" >&2
            exit 1
        fi
        actual_sha256="$(sha256sum "${img}" | cut -d' ' -f1 | tr '[:upper:]' '[:lower:]')"
        want_sha256="$(printf '%s' "${expected_sha256}" | tr '[:upper:]' '[:lower:]')"
        if [ "${actual_sha256}" != "${want_sha256}" ]; then
            echo "rustbox-ota: ERROR: SHA-256 mismatch for '${img}' (expected ${want_sha256}, got ${actual_sha256})" >&2
            exit 1
        fi
    fi

    dev_size="$(block_dev_size_bytes "${target_dev}")"
    if [ -n "${dev_size}" ] && [ "${img_size}" -gt "${dev_size}" ]; then
        echo "rustbox-ota: ERROR: image size (${img_size} bytes) exceeds target slot '${target_dev}' capacity (${dev_size} bytes)" >&2
        exit 1
    fi
}

cmd_apply() {
    expected_sha256=""
    img=""
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --sha256)
                shift
                if [ "$#" -eq 0 ] || [ -z "$1" ]; then
                    echo "rustbox-ota: ERROR: --sha256 requires a hex digest" >&2
                    exit 1
                fi
                expected_sha256="$1"
                ;;
            --sha256=*)
                expected_sha256="${1#--sha256=}"
                ;;
            -*)
                echo "rustbox-ota: ERROR: unknown apply option '$1'" >&2
                exit 1
                ;;
            *)
                if [ -n "${img}" ]; then
                    echo "Usage: rustbox-ota apply [--sha256 <hex>] <rootfs.squashfs>" >&2
                    exit 1
                fi
                img="$1"
                ;;
        esac
        shift
    done

    if [ -z "${img}" ] || [ ! -r "${img}" ]; then
        echo "Usage: rustbox-ota apply [--sha256 <hex>] <rootfs.squashfs>" >&2
        exit 1
    fi

    cur="$(active_slot)"
    target="$(inactive_slot)"
    target_dev="$(find_dev "PARTLABEL=rootfs-${target}")"
    if [ -z "${target_dev}" ] || [ ! -b "${target_dev}" ]; then
        echo "rustbox-ota: ERROR: inactive slot device PARTLABEL=rootfs-${target} not found" >&2
        exit 1
    fi

    validate_squashfs_image "${img}" "${expected_sha256}" "${target_dev}"

    echo "rustbox-ota: flashing '${img}' -> slot ${target} (${target_dev})..."
    if ! dd if="${img}" of="${target_dev}" bs=1M conv=fsync; then
        echo "rustbox-ota: ERROR: failed to flash '${img}' to '${target_dev}'; boot slot unchanged" >&2
        exit 1
    fi
    sync

    mount_efi
    mkdir -p "${EFI_MNT}/boot/grub"
    write_grubenv "${EFI_MNT}/boot/grub/grubenv" "${cur}" "${target}" "1"
    echo "rustbox-ota: slot ${target} staged for trial boot (auto-rolls back to slot ${cur} if not committed)."
    echo "Run 'reboot' to boot into slot ${target}, then 'rustbox-ota commit' to confirm."
}

cmd_commit() {
    cur="$(active_slot)"
    mount_efi
    mkdir -p "${EFI_MNT}/boot/grub"
    write_grubenv "${EFI_MNT}/boot/grub/grubenv" "${cur}" "" "0"
    echo "rustbox-ota: committed active slot '${cur}' as permanent boot slot."
}

cmd_rollback() {
    alt="$(inactive_slot)"
    mount_efi
    mkdir -p "${EFI_MNT}/boot/grub"
    write_grubenv "${EFI_MNT}/boot/grub/grubenv" "${alt}" "" "0"
    echo "rustbox-ota: switched default boot slot to '${alt}'. Reboot to activate."
}

cmd_factory_reset() {
    data_dev="$(find_dev "LABEL=rustbox-data")"
    if [ -z "${data_dev}" ] || [ ! -b "${data_dev}" ]; then
        echo "rustbox-ota: ERROR: OverlayFS data partition LABEL=rustbox-data not found" >&2
        exit 1
    fi
    mkdir -p "${DATA_MNT}"
    /bin/mount -t ext4 -o rw "${data_dev}" "${DATA_MNT}"
    touch "${DATA_MNT}/.factory_reset"
    sync
    echo "rustbox-ota: factory reset scheduled. OverlayFS upper layer will be wiped on next boot."
}

case "${1:-status}" in
    status)        cmd_status ;;
    apply)         shift; cmd_apply "$@" ;;
    commit)        cmd_commit ;;
    rollback)      cmd_rollback ;;
    factory-reset) cmd_factory_reset ;;
    -h|--help|help)
        echo "Usage: rustbox-ota <status|apply [--sha256 <hex>] <squashfs>|commit|rollback|factory-reset>"
        ;;
    *)
        echo "rustbox-ota: unknown command '$1'" >&2
        echo "Usage: rustbox-ota <status|apply [--sha256 <hex>] <squashfs>|commit|rollback|factory-reset>" >&2
        exit 1
        ;;
esac
