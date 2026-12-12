#!/bin/sh
# Boot a built RustBox OS VM image in QEMU (supports UEFI full disk and direct kernel boot).

set -eu

DIST_DIR="${DIST_DIR:-dist}"
BOOT_MODE="${BOOT_MODE:-uefi}"
DISK_FORMAT="${DISK_FORMAT:-qcow2}"
DISK_FILE="${DISK_FILE:-}"
VM_MEM="${VM_MEM:-256M}"
VM_CPUS="${VM_CPUS:-2}"
SSH_PORT="${SSH_PORT:-2222}"
UEFI_BIOS="${UEFI_BIOS:-}"
CLOUD_INIT_IMG="${CLOUD_INIT_IMG:-}"
QEMU_EXTRA_ARGS="${QEMU_EXTRA_ARGS:-}"

HOST_OS="$(uname -s)"
case "$(uname -m)" in
    arm64|aarch64) HOST_ARCH="arm64" ;;
    x86_64|amd64)  HOST_ARCH="amd64" ;;
    *)             HOST_ARCH="$(uname -m)" ;;
esac

ARCH="${ARCH:-$HOST_ARCH}"

case "${ARCH}" in
    arm64)
        QEMU_BIN="${QEMU_BIN:-qemu-system-aarch64}"
        MACHINE_FLAGS="-M virt"
        CONSOLE_DEV="ttyAMA0"
        BIOS_CANDIDATES="
            /opt/homebrew/share/qemu/edk2-aarch64-code.fd
            /usr/local/share/qemu/edk2-aarch64-code.fd
            /usr/share/AAVMF/AAVMF_CODE.fd
            /usr/share/qemu-efi-aarch64/QEMU_EFI.fd
            /usr/share/edk2/aarch64/QEMU_EFI.fd
        "
        TCG_CPU="cortex-a57"
        ;;
    amd64)
        QEMU_BIN="${QEMU_BIN:-qemu-system-x86_64}"
        MACHINE_FLAGS="-M q35"
        CONSOLE_DEV="ttyS0"
        BIOS_CANDIDATES="
            /opt/homebrew/share/qemu/edk2-x86_64-code.fd
            /usr/local/share/qemu/edk2-x86_64-code.fd
            /usr/share/OVMF/OVMF_CODE.fd
            /usr/share/OVMF/OVMF_CODE_4M.fd
            /usr/share/edk2/x64/OVMF_CODE.fd
        "
        TCG_CPU="max"
        ;;
    *)
        echo "Invalid ARCH='${ARCH}'. Expected 'arm64' or 'amd64'." >&2
        exit 1
        ;;
esac

if ! command -v "${QEMU_BIN}" >/dev/null 2>&1; then
    echo "ERROR: '${QEMU_BIN}' not found in PATH." >&2
    if [ "${HOST_OS}" = "Darwin" ]; then
        echo "Install QEMU with: brew install qemu" >&2
    else
        echo "Install QEMU with your distro package manager (e.g. apt install qemu-system)." >&2
    fi
    exit 1
fi

# Auto-select hardware acceleration when running native architecture
if [ "${ARCH}" = "${HOST_ARCH}" ]; then
    if [ "${HOST_OS}" = "Darwin" ]; then
        ACCEL_FLAGS="-accel hvf -cpu host"
    elif [ "${HOST_OS}" = "Linux" ] && [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
        ACCEL_FLAGS="-accel kvm -cpu host"
    else
        ACCEL_FLAGS="-accel tcg -cpu ${TCG_CPU}"
    fi
else
    ACCEL_FLAGS="-accel tcg -cpu ${TCG_CPU}"
fi

NET_FLAGS="-netdev user,id=net0,hostfwd=tcp::${SSH_PORT}-:22 -device virtio-net-pci,netdev=net0"
if [ "${SSH_PORT}" = "0" ] || [ "${SSH_PORT}" = "none" ]; then
    NET_FLAGS="-netdev user,id=net0 -device virtio-net-pci,netdev=net0"
fi

CLOUD_INIT_FLAGS=""
if [ -n "${CLOUD_INIT_IMG}" ]; then
    if [ ! -f "${CLOUD_INIT_IMG}" ]; then
        echo "ERROR: CLOUD_INIT_IMG='${CLOUD_INIT_IMG}' not found." >&2
        exit 1
    fi
    CLOUD_INIT_FLAGS="-drive file=${CLOUD_INIT_IMG},format=raw,if=virtio,readonly=on"
fi

case "${BOOT_MODE}" in
    uefi)
        if [ -z "${UEFI_BIOS}" ]; then
            for cand in ${BIOS_CANDIDATES}; do
                if [ -r "${cand}" ]; then
                    UEFI_BIOS="${cand}"
                    break
                fi
            done
        fi
        if [ -z "${UEFI_BIOS}" ] || [ ! -r "${UEFI_BIOS}" ]; then
            echo "ERROR: Could not find UEFI firmware for ${ARCH}." >&2
            echo "Set UEFI_BIOS=/path/to/edk2-code.fd or use BOOT_MODE=direct." >&2
            exit 1
        fi
        if [ "${DISK_FORMAT}" = "img" ] || [ "${DISK_FORMAT}" = "raw" ]; then
            DISK_FILE="${DISK_FILE:-${DIST_DIR}/rustbox-${ARCH}.img}"
            QEMU_FMT="raw"
        else
            DISK_FILE="${DISK_FILE:-${DIST_DIR}/rustbox-${ARCH}.qcow2}"
            QEMU_FMT="qcow2"
        fi
        if [ ! -f "${DISK_FILE}" ]; then
            echo "ERROR: Disk image '${DISK_FILE}' not found. Run 'make vm-image ARCH=${ARCH}' first." >&2
            exit 1
        fi
        echo "==> Booting RustBox OS (${ARCH}, UEFI, ${DISK_FILE})"
        echo "    Exit QEMU with: Ctrl-A X  (or run 'poweroff' inside the VM)"
        # shellcheck disable=SC2086
        exec "${QEMU_BIN}" \
            ${MACHINE_FLAGS} ${ACCEL_FLAGS} \
            -m "${VM_MEM}" -smp "${VM_CPUS}" \
            -drive "if=pflash,format=raw,readonly=on,file=${UEFI_BIOS}" \
            -drive "file=${DISK_FILE},format=${QEMU_FMT},if=virtio" \
            ${CLOUD_INIT_FLAGS} \
            ${NET_FLAGS} \
            -nographic \
            ${QEMU_EXTRA_ARGS}
        ;;
    direct)
        KERNEL="${DIST_DIR}/vmlinuz-${ARCH}"
        INITRD="${DIST_DIR}/initramfs-${ARCH}.cpio.gz"
        ROOTFS="${DIST_DIR}/rootfs-${ARCH}.ext4"
        for f in "${KERNEL}" "${INITRD}" "${ROOTFS}"; do
            if [ ! -f "${f}" ]; then
                echo "ERROR: Missing '${f}'. Run 'make vm-image ARCH=${ARCH}' first." >&2
                exit 1
            fi
        done
        echo "==> Booting RustBox OS (${ARCH}, direct kernel, ${ROOTFS})"
        echo "    Exit QEMU with: Ctrl-A X  (or run 'poweroff' inside the VM)"
        # shellcheck disable=SC2086
        exec "${QEMU_BIN}" \
            ${MACHINE_FLAGS} ${ACCEL_FLAGS} \
            -m "${VM_MEM}" -smp "${VM_CPUS}" \
            -kernel "${KERNEL}" \
            -initrd "${INITRD}" \
            -drive "file=${ROOTFS},format=raw,if=virtio" \
            ${CLOUD_INIT_FLAGS} \
            -append "console=${CONSOLE_DEV},115200 root=/dev/vda rw init=/sbin/init" \
            ${NET_FLAGS} \
            -nographic \
            ${QEMU_EXTRA_ARGS}
        ;;
    *)
        echo "Invalid BOOT_MODE='${BOOT_MODE}'. Expected 'uefi' or 'direct'." >&2
        exit 1
        ;;
esac
