#!/usr/bin/env bash
# install-latest-mise.sh — fetch the latest mise release and install it to /usr/local/bin/mise.
#
# Usage:
#   install-latest-mise.sh [--prefix DIR] [--install-path FILE] [--version vX.Y.Z] [--force] [--dry-run]
#
#   --prefix DIR         Install to DIR/bin/mise (default: /usr/local -> /usr/local/bin/mise).
#   --install-path FILE  Install directly to FILE (overrides --prefix).
#   --version VER        Install a specific mise version (sets MISE_VERSION).
#   --force              Reinstall even if mise is already present at the target path.
#   --dry-run            Print what would be executed without installing.
#
# Wraps the official installer (https://mise.run) with MISE_INSTALL_PATH=/usr/local/bin/mise
# and idempotently adds `mise activate bash` to ~/.bashrc.
#
# Requires: curl (and tar/gzip on most Linux targets).
set -euo pipefail

INSTALL_PATH="/usr/local/bin/mise"
WANT_VERSION=""
FORCE=0
DRY_RUN=0

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)
            [ $# -ge 2 ] || { echo "Missing argument for --prefix" >&2; exit 1; }
            INSTALL_PATH="${2%/}/bin/mise"
            shift 2
            ;;
        --install-path)
            [ $# -ge 2 ] || { echo "Missing argument for --install-path" >&2; exit 1; }
            INSTALL_PATH="$2"
            shift 2
            ;;
        --version)
            [ $# -ge 2 ] || { echo "Missing argument for --version" >&2; exit 1; }
            WANT_VERSION="$2"
            shift 2
            ;;
        --force)   FORCE=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
        *)         echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

# --- Check runtime dependencies -------------------------------------------
if ! command -v curl >/dev/null 2>&1; then
    echo "Missing required tool: curl" >&2
    if command -v apt >/dev/null 2>&1; then
        echo "Hint: run 'apt update && apt install -y curl ca-certificates tar gzip'" >&2
    fi
    exit 1
fi

INSTALL_DIR="$(dirname "$INSTALL_PATH")"
echo "Installer: https://mise.run"
echo "Install:   ${INSTALL_PATH}"
[ -n "$WANT_VERSION" ] && echo "Version:   ${WANT_VERSION}"

ensure_bashrc() {
    if [ -n "${HOME:-}" ]; then
        BASHRC="${HOME}/.bashrc"
        ACTIVATE_LINE="eval \"\$(${INSTALL_PATH} activate bash)\""
        if [ -f "$BASHRC" ] && grep -Fq "mise activate bash" "$BASHRC"; then
            echo "mise activation is already configured in ${BASHRC}."
        else
            {
                printf '\n# mise\n'
                case ":$PATH:" in
                    *":${INSTALL_DIR}:"*) ;;
                    *) printf 'export PATH="%s:$PATH"\n' "$INSTALL_DIR" ;;
                esac
                printf 'if [ -x "%s" ]; then %s; fi\n' "$INSTALL_PATH" "$ACTIVATE_LINE"
            } >> "$BASHRC"
            echo "Added mise activation to ${BASHRC}."
        fi
        echo "Done. Run 'source ${BASHRC}' (or open a new shell) to activate mise immediately."
    else
        echo "Done. Activate mise in your shell:"
        echo "  eval \"\$(${INSTALL_PATH} activate bash)\""
    fi
}

if [ -x "$INSTALL_PATH" ] && [ "$FORCE" -eq 0 ] && [ -z "$WANT_VERSION" ]; then
    CURRENT="$("$INSTALL_PATH" --version 2>/dev/null | head -n 1 || true)"
    echo "Already installed: ${CURRENT:-$INSTALL_PATH}. Use --force to reinstall/upgrade."
    [ "$DRY_RUN" -eq 0 ] && ensure_bashrc
    exit 0
fi

[ "$DRY_RUN" -eq 1 ] && exit 0

# --- Download and run official installer ----------------------------------
TMPDIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

INSTALLER="${TMPDIR}/mise-install.sh"
echo "Downloading installer from https://mise.run..."
curl -fsSL --max-time 30 https://mise.run -o "$INSTALLER"

run_installer() {
    local env_args=("MISE_INSTALL_PATH=${INSTALL_PATH}")
    [ -n "$WANT_VERSION" ] && env_args+=("MISE_VERSION=${WANT_VERSION}")

    if [ -w "$INSTALL_DIR" ] 2>/dev/null || mkdir -p "$INSTALL_DIR" 2>/dev/null; then
        env "${env_args[@]}" sh "$INSTALLER"
    elif command -v sudo >/dev/null 2>&1; then
        echo "Need write access to ${INSTALL_DIR} — retrying with sudo."
        sudo mkdir -p "$INSTALL_DIR"
        sudo env "${env_args[@]}" sh "$INSTALLER"
    else
        echo "No write access to ${INSTALL_DIR} and sudo is not installed. Retry with --prefix \"\$HOME/.local\"." >&2
        exit 1
    fi
}

run_installer

"$INSTALL_PATH" --version
echo

ensure_bashrc
