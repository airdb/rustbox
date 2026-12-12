#!/bin/sh
# Build power-loss-safe A/B IoT OS images (SquashFS + OverlayFS + Watchdog + OTA)
# into dist/: rustbox-iot-<arch>.img, rustbox-iot-<arch>.qcow2, rootfs-<arch>.squashfs.

set -eu

DOCKER="${DOCKER:-docker}"
DIST_DIR="${DIST_DIR:-dist}"
ESP_MB="${ESP_MB:-48}"
SLOT_MB="${SLOT_MB:-32}"
DATA_MB="${DATA_MB:-64}"
IOT_EXTRAS="${IOT_EXTRAS:-0}"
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

mkdir -p "${DIST_DIR}"

echo "==> Building RustBox IoT OS (SquashFS + OverlayFS A/B) for linux/${ARCH} into ${DIST_DIR}/"
echo "    ESP_MB=${ESP_MB} SLOT_MB=${SLOT_MB} DATA_MB=${DATA_MB} IOT_EXTRAS=${IOT_EXTRAS}"

if "${DOCKER}" buildx version >/dev/null 2>&1; then
    "${DOCKER}" buildx build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target iot-export \
        --build-arg "ESP_MB=${ESP_MB}" \
        --build-arg "SLOT_MB=${SLOT_MB}" \
        --build-arg "DATA_MB=${DATA_MB}" \
        --build-arg "IOT_EXTRAS=${IOT_EXTRAS}" \
        --build-arg "FEATURES=${FEATURES}" \
        --build-arg "NO_DEFAULT_FEATURES=${NO_DEFAULT_FEATURES}" \
        --build-arg "RUSTBOX_GIT_SHA=${RUSTBOX_GIT_SHA}" \
        --build-arg "RUSTBOX_BUILD_TIME=${RUSTBOX_BUILD_TIME}" \
        --output "type=local,dest=${DIST_DIR}" \
        .
else
    TMP_TAG="rustbox-iot-export:${ARCH}"
    "${DOCKER}" build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target iot-export \
        --build-arg "ESP_MB=${ESP_MB}" \
        --build-arg "SLOT_MB=${SLOT_MB}" \
        --build-arg "DATA_MB=${DATA_MB}" \
        --build-arg "IOT_EXTRAS=${IOT_EXTRAS}" \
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
echo "==> RustBox IoT OS artifacts ready in ${DIST_DIR}/:"
ls -lh "${DIST_DIR}/rustbox-iot-${ARCH}.img" \
       "${DIST_DIR}/rustbox-iot-${ARCH}.qcow2" \
       "${DIST_DIR}/rootfs-${ARCH}.squashfs"
echo ""
echo "Boot in QEMU with hardware watchdog:  make iot-run ARCH=${ARCH}"
echo "Flash to SD/eMMC:                     dd if=${DIST_DIR}/rustbox-iot-${ARCH}.img of=/dev/sdX bs=4M status=progress"
