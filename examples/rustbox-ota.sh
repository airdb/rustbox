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
#   status                         Show active/inactive slot, boot state, and root overlay status
#   apply <rootfs.squashfs>        Flash SquashFS image to inactive slot & schedule 1-shot try-boot
#   commit                         Confirm current slot as healthy (prevents automatic rollback)
#   rollback                       Switch active slot back to the alternate slot on next reboot
#   factory-reset                  Schedule OverlayFS data wipe on next boot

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

cmd_apply() {
    img="${1:-}"
    if [ -z "${img}" ] || [ ! -r "${img}" ]; then
        echo "Usage: rustbox-ota apply <rootfs.squashfs>" >&2
        exit 1
    fi

    cur="$(active_slot)"
    target="$(inactive_slot)"
    target_dev="$(find_dev "PARTLABEL=rootfs-${target}")"
    if [ -z "${target_dev}" ] || [ ! -b "${target_dev}" ]; then
        echo "rustbox-ota: ERROR: inactive slot device PARTLABEL=rootfs-${target} not found" >&2
        exit 1
    fi

    echo "rustbox-ota: flashing '${img}' -> slot ${target} (${target_dev})..."
    dd if="${img}" of="${target_dev}" bs=1M conv=fsync 2>/dev/null || dd if="${img}" of="${target_dev}" bs=1M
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
        echo "Usage: rustbox-ota <status|apply <squashfs>|commit|rollback|factory-reset>"
        ;;
    *)
        echo "rustbox-ota: unknown command '$1'" >&2
        echo "Usage: rustbox-ota <status|apply <squashfs>|commit|rollback|factory-reset>" >&2
        exit 1
        ;;
esac
