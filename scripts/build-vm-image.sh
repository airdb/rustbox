#!/bin/sh
# Build bootable RustBox OS VM images (.img, .qcow2, vmlinuz, initramfs, rootfs.ext4)
# inside a Docker container (no --privileged or host Linux tools required).

set -eu

DOCKER="${DOCKER:-docker}"
DIST_DIR="${DIST_DIR:-dist}"
ESP_MB="${ESP_MB:-48}"
ROOTFS_MB="${ROOTFS_MB:-128}"
FEATURES="${FEATURES:-}"
NO_DEFAULT_FEATURES="${NO_DEFAULT_FEATURES:-0}"
RUSTBOX_GIT_SHA="${RUSTBOX_GIT_SHA:-$(git rev-parse --short HEAD 2>/dev/null || true)}"
RUSTBOX_BUILD_TIME="${RUSTBOX_BUILD_TIME:-}"

if [ -z "${ARCH:-}" ]; then
    case "$(uname -m)" in
        arm64|aarch64) ARCH="arm64" ;;
        x86_64|amd64)  ARCH="amd64" ;;
        *)
            echo "Unsupported host architecture: $(uname -m). Set ARCH=arm64 or ARCH=amd64." >&2
            exit 1
            ;;
    esac
fi

case "${ARCH}" in
    arm64|amd64) ;;
    *)
        echo "Invalid ARCH='${ARCH}'. Expected 'arm64' or 'amd64'." >&2
        exit 1
        ;;
esac

mkdir -p "${DIST_DIR}"

echo "==> Building RustBox OS VM image for linux/${ARCH} into ${DIST_DIR}/"
echo "    ESP_MB=${ESP_MB} ROOTFS_MB=${ROOTFS_MB}"

if "${DOCKER}" buildx version >/dev/null 2>&1; then
    "${DOCKER}" buildx build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target export \
        --build-arg "ESP_MB=${ESP_MB}" \
        --build-arg "ROOTFS_MB=${ROOTFS_MB}" \
        --build-arg "FEATURES=${FEATURES}" \
        --build-arg "NO_DEFAULT_FEATURES=${NO_DEFAULT_FEATURES}" \
        --build-arg "RUSTBOX_GIT_SHA=${RUSTBOX_GIT_SHA}" \
        --build-arg "RUSTBOX_BUILD_TIME=${RUSTBOX_BUILD_TIME}" \
        --output "type=local,dest=${DIST_DIR}" \
        .
else
    TMP_TAG="rustbox-vm-export:${ARCH}"
    "${DOCKER}" build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target export \
        --build-arg "ESP_MB=${ESP_MB}" \
        --build-arg "ROOTFS_MB=${ROOTFS_MB}" \
        --build-arg "FEATURES=${FEATURES}" \
        --build-arg "NO_DEFAULT_FEATURES=${NO_DEFAULT_FEATURES}" \
        --build-arg "RUSTBOX_GIT_SHA=${RUSTBOX_GIT_SHA}" \
        --build-arg "RUSTBOX_BUILD_TIME=${RUSTBOX_BUILD_TIME}" \
        -t "${TMP_TAG}" \
        .
    CID="$("${DOCKER}" create --platform "linux/${ARCH}" "${TMP_TAG}" /nonexistent)"
    trap '"${DOCKER}" rm -f "${CID}" >/dev/null 2>&1 || true' EXIT
    "${DOCKER}" cp "${CID}:/." "${DIST_DIR}/"
fi

echo ""
echo "==> RustBox OS VM artifacts ready in ${DIST_DIR}/:"
ls -lh "${DIST_DIR}/rustbox-${ARCH}.img" \
       "${DIST_DIR}/rustbox-${ARCH}.qcow2" \
       "${DIST_DIR}/vmlinuz-${ARCH}" \
       "${DIST_DIR}/initramfs-${ARCH}.cpio.gz" \
       "${DIST_DIR}/rootfs-${ARCH}.ext4"
echo ""
echo "Boot with QEMU (UEFI full disk):  make vm-run ARCH=${ARCH}"
echo "Boot with QEMU (direct kernel):   make vm-run ARCH=${ARCH} BOOT_MODE=direct"
