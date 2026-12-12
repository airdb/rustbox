#!/bin/sh
# Assemble a lightweight OrbStack Linux Machine rootfs archive (.tar.zst)
# compatible with `orb import -n rustbox dist/rustbox-orb-<arch>.tar.zst`.

set -eu

ARCH="${1:-}"
OUT_DIR="${OUT_DIR:-/orb-out}"

case "$(uname -m)" in
    aarch64|arm64) DEFAULT_ARCH="arm64" ;;
    x86_64|amd64)  DEFAULT_ARCH="amd64" ;;
    *)
        echo "Unsupported container architecture: $(uname -m)" >&2
        exit 1
        ;;
esac
ARCH="${ARCH:-$DEFAULT_ARCH}"

STAGE_DIR="/tmp/orb-stage"
ROOTFS_DIR="${STAGE_DIR}/rootfs"
rm -rf "${STAGE_DIR}"
mkdir -p "${STAGE_DIR}/_orbstack/v1" "${ROOTFS_DIR}" "${OUT_DIR}"

copy_bin_with_libs() {
    src="$1"
    dest_root="$2"
    [ -x "$src" ] || return 0
    mkdir -p "${dest_root}$(dirname "$src")" "${dest_root}/usr/lib"
    cp -L "$src" "${dest_root}${src}"
    chmod 0755 "${dest_root}${src}"

    ldd "$src" 2>/dev/null | while IFS= read -r line; do
        lib=""
        case "$line" in
            *"=>"*) lib="$(printf '%s\n' "$line" | awk '{print $3}')" ;;
            /*)     lib="$(printf '%s\n' "$line" | awk '{print $1}')" ;;
        esac
        if [ -n "$lib" ] && [ -e "$lib" ]; then
            lib_base="$(basename "$lib")"
            if [ ! -e "${dest_root}/usr/lib/${lib_base}" ]; then
                cp -L "$lib" "${dest_root}/usr/lib/${lib_base}"
            fi
        fi
    done
}

echo "==> Assembling RustBox OrbStack Machine rootfs (${ARCH})..."
mkdir -p \
    "${ROOTFS_DIR}/bin" "${ROOTFS_DIR}/sbin" \
    "${ROOTFS_DIR}/usr/bin" "${ROOTFS_DIR}/usr/sbin" \
    "${ROOTFS_DIR}/usr/lib" "${ROOTFS_DIR}/usr/lib64" \
    "${ROOTFS_DIR}/usr/local/bin" "${ROOTFS_DIR}/usr/local/sbin" \
    "${ROOTFS_DIR}/usr/local/lib" "${ROOTFS_DIR}/usr/local/share" \
    "${ROOTFS_DIR}/etc/init.d" "${ROOTFS_DIR}/etc/apt/sources.list.d" \
    "${ROOTFS_DIR}/etc/alternatives" "${ROOTFS_DIR}/etc/ssl/certs" \
    "${ROOTFS_DIR}/var/lib/apt/lists" "${ROOTFS_DIR}/var/cache/apt/archives" \
    "${ROOTFS_DIR}/var/lib/dpkg/info" "${ROOTFS_DIR}/var/lib/dpkg/alternatives" \
    "${ROOTFS_DIR}/var/log" "${ROOTFS_DIR}/var/tmp" "${ROOTFS_DIR}/var/www" \
    "${ROOTFS_DIR}/run" "${ROOTFS_DIR}/dev" "${ROOTFS_DIR}/proc" "${ROOTFS_DIR}/sys" \
    "${ROOTFS_DIR}/opt" "${ROOTFS_DIR}/home" "${ROOTFS_DIR}/mnt" "${ROOTFS_DIR}/srv" \
    "${ROOTFS_DIR}/tmp" "${ROOTFS_DIR}/root"

chmod 1777 "${ROOTFS_DIR}/tmp" "${ROOTFS_DIR}/var/tmp"
ln -sf usr/lib "${ROOTFS_DIR}/lib"
ln -sf usr/lib64 "${ROOTFS_DIR}/lib64"
ln -sf /run "${ROOTFS_DIR}/var/run"
touch "${ROOTFS_DIR}/var/lib/dpkg/status"

cp /src/rustbox-static "${ROOTFS_DIR}/bin/rustbox"
chmod 0755 "${ROOTFS_DIR}/bin/rustbox"

for rel in $("${ROOTFS_DIR}/bin/rustbox" --list-full); do
    case "$rel" in
        bin/*)      target="rustbox" ;;
        sbin/*)     target="../bin/rustbox" ;;
        usr/bin/*)  target="../../bin/rustbox" ;;
        usr/sbin/*) target="../../bin/rustbox" ;;
        *)          target="bin/rustbox" ;;
    esac
    ln -sf "$target" "${ROOTFS_DIR}/${rel}"
done

cp /src/examples/inittab.docker "${ROOTFS_DIR}/etc/inittab"
cp /src/examples/sources.list "${ROOTFS_DIR}/etc/apt/sources.list"
cp /src/examples/issue "${ROOTFS_DIR}/etc/issue"
cp /src/examples/motd "${ROOTFS_DIR}/etc/motd"
cp /src/examples/profile "${ROOTFS_DIR}/etc/profile"
cp /src/examples/profile "${ROOTFS_DIR}/etc/bash.bashrc"
cp /src/examples/passwd "${ROOTFS_DIR}/etc/passwd"
cp /src/examples/group "${ROOTFS_DIR}/etc/group"
cp /src/examples/nsswitch.conf "${ROOTFS_DIR}/etc/nsswitch.conf"
cp /etc/ssl/certs/ca-certificates.crt "${ROOTFS_DIR}/etc/ssl/certs/ca-certificates.crt"
cp /src/examples/install-latest-go.sh "${ROOTFS_DIR}/usr/local/bin/install-latest-go.sh"
chmod 0755 "${ROOTFS_DIR}/usr/local/bin/install-latest-go.sh"
cp /src/examples/install-latest-mise.sh "${ROOTFS_DIR}/usr/local/bin/install-latest-mise.sh"
chmod 0755 "${ROOTFS_DIR}/usr/local/bin/install-latest-mise.sh"

printf 'rustbox\n' > "${ROOTFS_DIR}/etc/hostname"
printf '127.0.0.1\tlocalhost rustbox\n::1\t\tlocalhost rustbox\n' > "${ROOTFS_DIR}/etc/hosts"

BUILD_ID="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
RUSTBOX_VER="$("${ROOTFS_DIR}/bin/rustbox" --version)"
printf 'NAME="RustBox OSFun/Linux"\nID=rustbox\nVERSION_ID="0.1"\nPRETTY_NAME="RustBox OSFun/Linux 0.1"\nBUILD_ID="%s"\nHOME_URL="https://github.com/airdb/rustbox"\nRUSTBOX_VERSION="%s"\n' \
    "${BUILD_ID}" "${RUSTBOX_VER}" > "${ROOTFS_DIR}/etc/os-release"

[ -x /sbin/ip ] && copy_bin_with_libs /sbin/ip "${ROOTFS_DIR}"
for bin in /sbin/dhcpcd /usr/sbin/dhcpcd; do
    [ -x "$bin" ] && copy_bin_with_libs "$bin" "${ROOTFS_DIR}"
done
if [ -f /etc/dhcpcd.conf ]; then
    cp /etc/dhcpcd.conf "${ROOTFS_DIR}/etc/dhcpcd.conf"
    grep -Fq "noipv4ll" "${ROOTFS_DIR}/etc/dhcpcd.conf" || printf '\nnoipv4ll\n' >> "${ROOTFS_DIR}/etc/dhcpcd.conf"
fi
for d in /usr/lib/dhcpcd /libexec; do
    if [ -d "$d" ]; then
        mkdir -p "${ROOTFS_DIR}${d}"
        cp -a "$d"/* "${ROOTFS_DIR}${d}/" 2>/dev/null || true
    fi
done

# Minimal OrbStack machine init script to bring up eth0 via IPv4 DHCP + DNS
cat > "${ROOTFS_DIR}/etc/inittab" <<'EOF'
::sysinit:/etc/init.d/rcS
::ctrlaltdel:/sbin/reboot
::shutdown:/bin/sync
EOF

cat > "${ROOTFS_DIR}/etc/init.d/rcS" <<'EOF'
#!/bin/sh
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
if command -v ip >/dev/null 2>&1; then
    ip link set lo up 2>/dev/null || true
    for netpath in /sys/class/net/*; do
        [ -d "$netpath" ] || continue
        iface="$(basename "$netpath")"
        [ "$iface" = "lo" ] && continue
        ip link set "$iface" up 2>/dev/null || true
        if command -v dhcpcd >/dev/null 2>&1; then
            dhcpcd -A -b -q "$iface" 2>/dev/null || true
        fi
        break
    done
fi
EOF
chmod 0755 "${ROOTFS_DIR}/etc/init.d/rcS"

# Write OrbStack v1 machine export metadata (_orbstack/v1/config.json).
# Must appear before `rootfs/` in the tar stream so `orb import` can read it immediately.
cat > "${STAGE_DIR}/_orbstack/v1/config.json" <<EOF
{"version":1,"record":{"id":"01J0000000000000000RUSTBOX","name":"rustbox","image":{"distro":"alpine","version":"3.21","arch":"${ARCH}","variant":"default"},"config":{"isolated":false,"forward_ssh_agent":true,"isolate_network":false,"default_username":"root","http_port":0,"https_port":0},"os_release":{"name":"RustBox OSFun/Linux","version_id":"0.1","pretty_name":"RustBox OSFun/Linux 0.1"},"builtin":false,"state":"stopped"},"exported_at":"${BUILD_ID}","host_uid":501,"host_gid":20,"source_fs":"btrfs","subvolumes":[]}
EOF

OUT_FILE="${OUT_DIR}/rustbox-orb-${ARCH}.tar.zst"
echo "==> Compressing ${OUT_FILE}..."
tar --numeric-owner -C "${STAGE_DIR}" -cf - _orbstack/v1/config.json rootfs | zstd -19 -T0 -q -o "${OUT_FILE}"
ls -lh "${OUT_FILE}"
