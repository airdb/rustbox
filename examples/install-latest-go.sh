#!/usr/bin/env bash
# install-latest-go.sh — fetch the latest stable Go release and install it.
#
# Usage:
#   install-latest-go.sh [--prefix DIR] [--version go1.24.2] [--force] [--dry-run]
#
#   --prefix DIR     Install under DIR/go (default: /usr/local).
#                    If DIR is not writable, use e.g. --prefix "$HOME/.local".
#   --version VER    Install a specific version instead of the latest
#                    (e.g. go1.24.2 or 1.24.2). Default: latest stable from go.dev.
#   --force          Reinstall even if the same version is already installed.
#   --dry-run        Print what would be downloaded and installed, do nothing.
#
# After installing, add the binary directory to your PATH, e.g.:
#   export PATH="$PREFIX/go/bin:$PATH"
#
# Requires: curl, tar, gzip (or tar with gzip support), and sha256sum/shasum.
# Optional: jq or python3 (falls back to dl.google.com .sha256 / pure sed on go.dev/dl/?mode=json).
set -euo pipefail

PREFIX="/usr/local"
WANT_VERSION=""
FORCE=0
DRY_RUN=0

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || { echo "Missing argument for --prefix" >&2; exit 1; }
            PREFIX="$2"
            shift 2
            ;;
        --version)
            [ $# -ge 2 ] || { echo "Missing argument for --version" >&2; exit 1; }
            WANT_VERSION="$2"
            case "$WANT_VERSION" in
                go*) ;;
                *)   WANT_VERSION="go${WANT_VERSION}" ;;
            esac
            shift 2
            ;;
        --force)   FORCE=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
        *)         echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

# --- Check runtime dependencies -------------------------------------------
MISSING=()
command -v curl >/dev/null 2>&1 || MISSING+=("curl")
command -v tar >/dev/null 2>&1 || MISSING+=("tar")
command -v gzip >/dev/null 2>&1 || MISSING+=("gzip")
if [ ${#MISSING[@]} -gt 0 ]; then
    echo "Missing required tool(s): ${MISSING[*]}" >&2
    if command -v apt >/dev/null 2>&1; then
        echo "Hint: run 'apt update && apt install -y curl ca-certificates tar gzip'" >&2
    fi
    exit 1
fi

# --- Detect OS and architecture -------------------------------------------
OS="$(uname -s)"
case "$OS" in
    Darwin) GOOS=darwin ;;
    Linux)  GOOS=linux ;;
    *)      echo "Unsupported OS: $OS (only macOS and Linux)" >&2; exit 1 ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64)   GOARCH=amd64 ;;
    arm64|aarch64)  GOARCH=arm64 ;;
    *)              echo "Unsupported architecture: $ARCH" >&2; exit 1 ;;
esac

# --- Cleanup trap ----------------------------------------------------------
TMPDIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

# --- Find the release ------------------------------------------------------
VERSION=""
FILENAME=""
SHA256=""

pick_release_from_json() {
    local json_file="$1"
    if command -v jq >/dev/null 2>&1; then
        jq -r --arg want "$WANT_VERSION" --arg os "$GOOS" --arg arch "$GOARCH" '
            [ .[]
              | select(($want != "" and .version == $want) or ($want == "" and .stable == true))
              | . as $rel
              | .files[]
              | select(.os == $os and .arch == $arch and .kind == "archive")
              | "\($rel.version)\n\(.filename)\n\(.sha256)"
            ] | first // empty
        ' "$json_file"
    elif command -v python3 >/dev/null 2>&1; then
        python3 - "$json_file" "$WANT_VERSION" "$GOOS" "$GOARCH" <<'PYEOF'
import json, sys
with open(sys.argv[1]) as fh:
    data = json.load(fh)
want, goos, goarch = sys.argv[2], sys.argv[3], sys.argv[4]
for rel in data:
    if want and rel["version"] != want:
        continue
    if not want and not rel.get("stable"):
        continue
    for f in rel["files"]:
        if f["os"] == goos and f["arch"] == goarch and f["kind"] == "archive":
            print(rel["version"])
            print(f["filename"])
            print(f["sha256"])
            sys.exit(0)
sys.exit(1)
PYEOF
    else
        return 1
    fi
}

if command -v jq >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1; then
    JSON_FILE="${TMPDIR}/releases.json"
    if curl -fsSL --max-time 30 'https://go.dev/dl/?mode=json' -o "$JSON_FILE"; then
        if PICKED="$(pick_release_from_json "$JSON_FILE")" && [ -n "$PICKED" ]; then
            {
                read -r VERSION
                read -r FILENAME
                read -r SHA256
            } <<<"$PICKED"
        fi
    fi
fi

# Fallback without jq/python3 (also works for older --version releases not in ?mode=json):
# 1. Resolve VERSION from https://go.dev/VERSION?m=text (or --version)
# 2. Fetch raw SHA-256 from https://dl.google.com/go/<filename>.sha256
# 3. If needed, extract "sha256" directly from https://go.dev/dl/?mode=json via pure sed
is_sha256() {
    printf '%s\n' "${1:-}" | grep -Eq '^[0-9a-fA-F]{64}$'
}

extract_sha256_from_json() {
    local json_file="$1"
    local fname_esc="${2//./\\.}"
    sed -n "/\"filename\"[[:space:]]*:[[:space:]]*\"${fname_esc}\"/,/}/s/.*\"sha256\"[[:space:]]*:[[:space:]]*\"\([0-9a-fA-F]\{64\}\)\".*/\1/p" "$json_file" | head -n 1
}

if [ -z "$VERSION" ] || [ -z "$FILENAME" ] || ! is_sha256 "$SHA256"; then
    if [ -n "$WANT_VERSION" ]; then
        VERSION="$WANT_VERSION"
    else
        VERSION="$(curl -fsSL --max-time 30 'https://go.dev/VERSION?m=text' | head -n 1 | tr -d '\r')"
    fi
    if [ -z "$VERSION" ]; then
        echo "Failed to determine the latest Go release for ${GOOS}/${GOARCH}." >&2
        exit 1
    fi
    FILENAME="${VERSION}.${GOOS}-${GOARCH}.tar.gz"
    SHA256=""

    # Google's direct download host serves raw 64-hex .sha256 files (unlike go.dev/dl/*.sha256 which returns HTML).
    CANDIDATE="$(curl -fsSL --max-time 30 "https://dl.google.com/go/${FILENAME}.sha256" 2>/dev/null | tr -d ' \t\r\n' || true)"
    if is_sha256 "$CANDIDATE"; then
        SHA256="$CANDIDATE"
    else
        JSON_FILE="${TMPDIR}/releases.json"
        JSON_URL='https://go.dev/dl/?mode=json'
        [ -n "$WANT_VERSION" ] && JSON_URL='https://go.dev/dl/?mode=json&include=all'
        if [ -s "$JSON_FILE" ] || curl -fsSL --max-time 30 "$JSON_URL" -o "$JSON_FILE"; then
            CANDIDATE="$(extract_sha256_from_json "$JSON_FILE" "$FILENAME")"
            if is_sha256 "$CANDIDATE"; then
                SHA256="$CANDIDATE"
            fi
        fi
    fi
fi

if [ -z "$VERSION" ] || [ -z "$FILENAME" ] || ! is_sha256 "$SHA256"; then
    echo "Failed to determine a valid SHA-256 checksum for ${FILENAME:-${GOOS}/${GOARCH}}." >&2
    exit 1
fi

URL="https://go.dev/dl/${FILENAME}"
DEST="${PREFIX}/go"

echo "Latest Go: ${VERSION} (${GOOS}/${GOARCH})"
echo "Download:  ${URL}"
echo "Install:   ${DEST}"

ensure_bashrc() {
    if [ -n "${HOME:-}" ]; then
        BASHRC="${HOME}/.bashrc"
        PATH_LINE="export PATH=\"${DEST}/bin:\$PATH\""
        if [ -f "$BASHRC" ] && grep -Fq "${DEST}/bin" "$BASHRC"; then
            echo "${DEST}/bin is already configured in ${BASHRC}."
        else
            printf '\n# Go\n%s\n' "$PATH_LINE" >> "$BASHRC"
            echo "Added ${DEST}/bin to ${BASHRC}."
        fi
        echo "Done. Run 'source ${BASHRC}' (or open a new shell) to use 'go' immediately."
    else
        echo "Done. Add Go to your PATH:"
        echo "  export PATH=\"${DEST}/bin:\$PATH\""
    fi
}

# --- Skip if already installed --------------------------------------------
if [ -x "${DEST}/bin/go" ] && [ "$FORCE" -eq 0 ]; then
    read -r _ _ INSTALLED _ <<<"$("${DEST}/bin/go" version)"
    if [ "$INSTALLED" = "$VERSION" ]; then
        echo "Already installed: ${VERSION} at ${DEST}. Use --force to reinstall."
        [ "$DRY_RUN" -eq 0 ] && ensure_bashrc
        exit 0
    fi
    echo "Installed version is ${INSTALLED}; upgrading to ${VERSION}."
fi

[ "$DRY_RUN" -eq 1 ] && exit 0

# --- Download and verify ---------------------------------------------------
ARCHIVE="${TMPDIR}/${FILENAME}"

echo "Downloading..."
curl -fL --progress-bar -o "$ARCHIVE" "$URL"

echo "Verifying SHA-256..."
if command -v sha256sum >/dev/null 2>&1; then
    read -r ACTUAL _ <<<"$(sha256sum "$ARCHIVE")"
elif command -v shasum >/dev/null 2>&1; then
    read -r ACTUAL _ <<<"$(shasum -a 256 "$ARCHIVE")"
else
    echo "No sha256sum or shasum found; refusing to install unverified archive" >&2
    exit 1
fi
if [ "$ACTUAL" != "$SHA256" ]; then
    echo "Checksum mismatch! expected ${SHA256}, got ${ACTUAL}" >&2
    exit 1
fi
echo "Checksum OK."

# --- Install ---------------------------------------------------------------
echo "Installing to ${DEST}..."
PARENT="$(dirname "$DEST")"
if [ -w "$PARENT" ] 2>/dev/null || mkdir -p "$PARENT" 2>/dev/null; then
    rm -rf "$DEST"
    tar -C "$PARENT" -xzf "$ARCHIVE"
elif command -v sudo >/dev/null 2>&1; then
    echo "Need write access to ${PARENT} — retrying with sudo."
    sudo mkdir -p "$PARENT"
    sudo rm -rf "$DEST"
    sudo tar -C "$PARENT" -xzf "$ARCHIVE"
else
    echo "No write access to ${PARENT} and sudo is not installed. Retry with --prefix \"\$HOME/.local\"." >&2
    exit 1
fi

"${DEST}/bin/go" version
echo

ensure_bashrc
