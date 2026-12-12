#!/bin/sh
# Zero-dependency headless QEMU boot smoke test for RustBox OS VM images.
#
# Launches scripts/run-vm.sh with a FIFO wired to serial stdin, waits for boot,
# runs verification commands, sends `poweroff`, and asserts QEMU exits 0.

set -eu

VM_BOOT_TIMEOUT="${VM_BOOT_TIMEOUT:-90}"
VM_CMD_TIMEOUT="${VM_CMD_TIMEOUT:-20}"
VM_SHUTDOWN_TIMEOUT="${VM_SHUTDOWN_TIMEOUT:-30}"

export SSH_PORT="${SSH_PORT:-0}"
case " ${QEMU_EXTRA_ARGS:-} " in
    *" -snapshot "*) ;;
    *) QEMU_EXTRA_ARGS="${QEMU_EXTRA_ARGS:-} -snapshot" ;;
esac
export QEMU_EXTRA_ARGS

TMP_DIR="$(mktemp -d)"
IN_FIFO="${TMP_DIR}/in"
LOG_FILE="${TMP_DIR}/boot.log"
mkfifo "${IN_FIFO}"
: > "${LOG_FILE}"

QEMU_PID=""
TAIL_PID=""

cleanup() {
    if [ -n "${TAIL_PID}" ]; then
        kill "${TAIL_PID}" 2>/dev/null || true
    fi
    if [ -n "${QEMU_PID}" ] && kill -0 "${QEMU_PID}" 2>/dev/null; then
        kill "${QEMU_PID}" 2>/dev/null || true
        sleep 0.5
        kill -9 "${QEMU_PID}" 2>/dev/null || true
    fi
    exec 3>&- 2>/dev/null || true
    rm -rf "${TMP_DIR}"
}
trap cleanup EXIT INT TERM

# Keep FIFO open read-write on FD 3 so QEMU never sees premature EOF.
exec 3<>"${IN_FIFO}"

./scripts/run-vm.sh <&3 >"${LOG_FILE}" 2>&1 &
QEMU_PID=$!

tail -f "${LOG_FILE}" &
TAIL_PID=$!

wait_for_any() {
    timeout_s="$1"
    shift
    elapsed=0
    while [ "${elapsed}" -lt "${timeout_s}" ]; do
        for pat in "$@"; do
            if grep -Fq -- "${pat}" "${LOG_FILE}" 2>/dev/null; then
                return 0
            fi
        done
        if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
            return 1
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done
    return 1
}

# 1. Wait for boot completion / shell prompt
if ! wait_for_any "${VM_BOOT_TIMEOUT}" "RustBox OS boot completed." "root@rustbox:~#"; then
    echo "" >&2
    echo "[FAIL] Timed out waiting for RustBox OS boot / shell prompt" >&2
    exit 1
fi

# 2. Verify interactive serial shell responds
sleep 1
printf '\necho __RUSTBOX_VM_READY__\n' >&3
if ! wait_for_any "${VM_CMD_TIMEOUT}" "__RUSTBOX_VM_READY__"; then
    printf '\necho __RUSTBOX_VM_READY__\n' >&3
    if ! wait_for_any "${VM_CMD_TIMEOUT}" "__RUSTBOX_VM_READY__"; then
        echo "" >&2
        echo "[FAIL] Interactive shell prompt did not respond" >&2
        exit 1
    fi
fi

# 3. Verify kernel, os-release, and mount table
printf 'uname -a && cat /etc/os-release && mount | head -n 5 && echo __RUSTBOX_CHECKS_OK__\n' >&3
if ! wait_for_any "${VM_CMD_TIMEOUT}" "__RUSTBOX_CHECKS_OK__"; then
    echo "" >&2
    echo "[FAIL] Verification commands did not complete" >&2
    exit 1
fi

# 4. Trigger clean shutdown via rustbox-init poweroff
printf 'poweroff\n' >&3
elapsed=0
while [ "${elapsed}" -lt "${VM_SHUTDOWN_TIMEOUT}" ]; do
    if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
        break
    fi
    sleep 1
    elapsed=$((elapsed + 1))
done

if kill -0 "${QEMU_PID}" 2>/dev/null; then
    echo "" >&2
    echo "[FAIL] QEMU did not exit after 'poweroff'" >&2
    exit 1
fi

set +e
wait "${QEMU_PID}"
RC=$?
set -e
QEMU_PID=""

if [ "${RC}" -ne 0 ]; then
    echo "" >&2
    echo "[FAIL] QEMU exited with non-zero status ${RC}" >&2
    exit 1
fi

echo ""
echo "[PASS] RustBox OS VM booted, responded on serial console, and powered off cleanly."
