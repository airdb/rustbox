#!/bin/sh
# Build a lightweight OrbStack Linux Machine archive (dist/rustbox-orb-<arch>.tar.zst)
# compatible with `orb import -n rustbox dist/rustbox-orb-<arch>.tar.zst`.

set -eu

DOCKER="${DOCKER:-docker}"
DIST_DIR="${DIST_DIR:-dist}"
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

echo "==> Building RustBox OrbStack Machine archive for linux/${ARCH} into ${DIST_DIR}/"

if "${DOCKER}" buildx version >/dev/null 2>&1; then
    "${DOCKER}" buildx build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target orb-export \
        --build-arg "FEATURES=${FEATURES}" \
        --build-arg "NO_DEFAULT_FEATURES=${NO_DEFAULT_FEATURES}" \
        --build-arg "RUSTBOX_GIT_SHA=${RUSTBOX_GIT_SHA}" \
        --build-arg "RUSTBOX_BUILD_TIME=${RUSTBOX_BUILD_TIME}" \
        --output "type=local,dest=${DIST_DIR}" \
        .
else
    TMP_TAG="rustbox-orb-export:${ARCH}"
    "${DOCKER}" build \
        --platform "linux/${ARCH}" \
        -f Dockerfile.vm \
        --target orb-export \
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
echo "==> OrbStack Machine archive ready:"
ls -lh "${DIST_DIR}/rustbox-orb-${ARCH}.tar.zst"
echo ""
echo "Import into OrbStack:"
echo "  orb import -n rustbox ${DIST_DIR}/rustbox-orb-${ARCH}.tar.zst"
echo "  orb -m rustbox"
