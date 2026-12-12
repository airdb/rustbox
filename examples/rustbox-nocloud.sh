#!/bin/sh
# /usr/sbin/rustbox-nocloud — Minimal NoCloud / cloud-init metadata consumer.
#
# Looks for a seed volume labeled `cidata` / `CIDATA` (e.g. /dev/sr0 ISO9660 or
# /dev/vdb FAT/ext4) and applies:
#   - meta-data:      local-hostname / hostname
#   - user-data:      hostname, ssh_authorized_keys (to /root/.ssh/authorized_keys),
#                     runcmd (executed once on first boot)
#   - network-config: optional static IPv4 (IFACE/IP/GATEWAY/DNS or simple YAML
#                     addresses/gateway4/nameservers); writes /run/rustbox-net-configured
#                     so rcS skips DHCP when static networking is applied.

set -eu

# Load ISO9660 / FAT / CD-ROM drivers on demand so cidata volumes can be mounted.
if command -v modprobe >/dev/null 2>&1; then
    modprobe isofs 2>/dev/null || true
    modprobe vfat 2>/dev/null || true
    modprobe nls_cp437 2>/dev/null || true
    modprobe nls_iso8859-1 2>/dev/null || true
    modprobe nls_utf8 2>/dev/null || true
    modprobe nls_ascii 2>/dev/null || true
    modprobe sr_mod 2>/dev/null || true
fi

SEED_DEV=""
if command -v blkid >/dev/null 2>&1; then
    SEED_DEV="$(blkid -t LABEL=cidata -o device 2>/dev/null | head -n 1 || true)"
    if [ -z "${SEED_DEV}" ]; then
        SEED_DEV="$(blkid -t LABEL=CIDATA -o device 2>/dev/null | head -n 1 || true)"
    fi
fi

# Fallback probe for common CD-ROM device if blkid did not find a label
if [ -z "${SEED_DEV}" ] && [ -b /dev/sr0 ]; then
    SEED_DEV="/dev/sr0"
fi

[ -n "${SEED_DEV}" ] && [ -b "${SEED_DEV}" ] || exit 0

SEED_FS=""
if command -v blkid >/dev/null 2>&1; then
    SEED_FS="$(blkid -s TYPE -o value "${SEED_DEV}" 2>/dev/null | head -n 1 || true)"
fi

MNT_DIR="/run/nocloud"
mkdir -p "${MNT_DIR}"
if [ -n "${SEED_FS}" ]; then
    if ! /bin/mount -t "${SEED_FS}" -o ro "${SEED_DEV}" "${MNT_DIR}" 2>/dev/null; then
        rmdir "${MNT_DIR}" 2>/dev/null || true
        exit 0
    fi
elif ! /bin/mount -o ro "${SEED_DEV}" "${MNT_DIR}" 2>/dev/null; then
    rmdir "${MNT_DIR}" 2>/dev/null || true
    exit 0
fi

cleanup() {
    /bin/umount "${MNT_DIR}" 2>/dev/null || true
    rmdir "${MNT_DIR}" 2>/dev/null || true
}
trap cleanup EXIT

strip_quotes() {
    val="$(printf '%s' "$1" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
    case "${val}" in
        \"*\") val="${val#\"}"; val="${val%\"}" ;;
        \'*\') val="${val#\'}"; val="${val%\'}" ;;
    esac
    printf '%s' "${val}"
}

NEW_HOSTNAME=""

# 1. Parse meta-data (local-hostname / hostname)
if [ -r "${MNT_DIR}/meta-data" ]; then
    while IFS= read -r line || [ -n "${line}" ]; do
        case "${line}" in
            local-hostname:*|hostname:*)
                raw="${line#*:}"
                val="$(strip_quotes "${raw}")"
                [ -n "${val}" ] && NEW_HOSTNAME="${val}"
                ;;
        esac
    done < "${MNT_DIR}/meta-data"
fi

# 2. Parse user-data (hostname, ssh_authorized_keys, runcmd)
RUNCMD_FILE="/run/nocloud-runcmd.sh"
rm -f "${RUNCMD_FILE}"
if [ -r "${MNT_DIR}/user-data" ]; then
    section=""
    while IFS= read -r line || [ -n "${line}" ]; do
        # Strip trailing CR for CRLF files
        line="$(printf '%s' "${line}" | tr -d '\r')"
        case "${line}" in
            ""|"#"*) continue ;;
            hostname:*)
                section=""
                raw="${line#*:}"
                val="$(strip_quotes "${raw}")"
                [ -n "${val}" ] && NEW_HOSTNAME="${val}"
                ;;
            ssh_authorized_keys:*)
                section="ssh_keys"
                ;;
            runcmd:*)
                section="runcmd"
                ;;
            [a-zA-Z0-9_-]*:*)
                section=""
                ;;
            *)
                trimmed="$(printf '%s' "${line}" | sed 's/^[[:space:]]*//')"
                case "${trimmed}" in
                    "- "*)
                        item="$(strip_quotes "${trimmed#- }")"
                        if [ "${section}" = "ssh_keys" ] && [ -n "${item}" ]; then
                            mkdir -p /root/.ssh
                            chmod 0700 /root/.ssh
                            touch /root/.ssh/authorized_keys
                            chmod 0600 /root/.ssh/authorized_keys
                            if ! grep -Fqx -- "${item}" /root/.ssh/authorized_keys 2>/dev/null; then
                                printf '%s\n' "${item}" >> /root/.ssh/authorized_keys
                            fi
                        elif [ "${section}" = "runcmd" ] && [ -n "${item}" ]; then
                            printf '%s\n' "${item}" >> "${RUNCMD_FILE}"
                        fi
                        ;;
                esac
                ;;
        esac
    done < "${MNT_DIR}/user-data"
fi

# Apply hostname if provided
if [ -n "${NEW_HOSTNAME}" ]; then
    printf '%s\n' "${NEW_HOSTNAME}" > /etc/hostname
    hostname "${NEW_HOSTNAME}" 2>/dev/null || true
    printf '127.0.0.1\tlocalhost %s\n::1\t\tlocalhost %s\n' "${NEW_HOSTNAME}" "${NEW_HOSTNAME}" > /etc/hosts
    echo "rustbox-nocloud: hostname set to '${NEW_HOSTNAME}'"
fi

# 3. Parse optional network-config (simple key=value or minimal netplan YAML subset)
NET_IFACE=""
NET_ADDR=""
NET_GW=""
NET_DNS=""

if [ -r "${MNT_DIR}/network-config" ] && command -v ip >/dev/null 2>&1; then
    while IFS= read -r line || [ -n "${line}" ]; do
        line="$(printf '%s' "${line}" | tr -d '\r')"
        trimmed="$(printf '%s' "${line}" | sed 's/^[[:space:]]*//')"
        case "${trimmed}" in
            ""|"#"*) continue ;;
            IFACE=*)   NET_IFACE="$(strip_quotes "${trimmed#IFACE=}")" ;;
            IP=*)      NET_ADDR="$(strip_quotes "${trimmed#IP=}")" ;;
            GATEWAY=*) NET_GW="$(strip_quotes "${trimmed#GATEWAY=}")" ;;
            DNS=*)     NET_DNS="$(strip_quotes "${trimmed#DNS=}")" ;;
            gateway4:*)
                NET_GW="$(strip_quotes "${trimmed#gateway4:}")"
                ;;
            addresses:*)
                val="$(printf '%s' "${trimmed#addresses:}" | tr -d '[]"'\'' ')"
                first="${val%%,*}"
                [ -n "${first}" ] && [ -z "${NET_ADDR}" ] && NET_ADDR="${first}"
                ;;
            nameservers:*)
                val="$(printf '%s' "${trimmed#nameservers:}" | tr -d '[]"'\'' ')"
                [ -n "${val}" ] && NET_DNS="$(printf '%s' "${val}" | tr ',' ' ')"
                ;;
            "- "[0-9]*.[0-9]*.[0-9]*.[0-9]*/*)
                [ -z "${NET_ADDR}" ] && NET_ADDR="$(strip_quotes "${trimmed#- }")"
                ;;
            "- "[0-9]*.[0-9]*.[0-9]*.[0-9]*)
                item="$(strip_quotes "${trimmed#- }")"
                NET_DNS="${NET_DNS:+${NET_DNS} }${item}"
                ;;
        esac
    done < "${MNT_DIR}/network-config"

    if [ -n "${NET_ADDR}" ]; then
        if [ -z "${NET_IFACE}" ]; then
            for netpath in /sys/class/net/*; do
                [ -d "${netpath}" ] || continue
                cand="$(basename "${netpath}")"
                [ "${cand}" = "lo" ] && continue
                NET_IFACE="${cand}"
                break
            done
        fi
        if [ -n "${NET_IFACE}" ] && [ -d "/sys/class/net/${NET_IFACE}" ]; then
            ip link set lo up 2>/dev/null || true
            ip link set "${NET_IFACE}" up 2>/dev/null || true
            ip addr flush dev "${NET_IFACE}" 2>/dev/null || true
            ip addr add "${NET_ADDR}" dev "${NET_IFACE}" 2>/dev/null || true
            if [ -n "${NET_GW}" ]; then
                ip route replace default via "${NET_GW}" dev "${NET_IFACE}" 2>/dev/null || true
            fi
            if [ -n "${NET_DNS}" ]; then
                : > /etc/resolv.conf
                for ns in ${NET_DNS}; do
                    printf 'nameserver %s\n' "${ns}" >> /etc/resolv.conf
                done
            fi
            touch /run/rustbox-net-configured
            echo "rustbox-nocloud: configured static network ${NET_ADDR} on ${NET_IFACE}"
        fi
    fi
fi

# 4. Run first-boot runcmd once
DONE_STAMP="/var/lib/rustbox-nocloud.done"
if [ -s "${RUNCMD_FILE}" ] && [ ! -f "${DONE_STAMP}" ]; then
    echo "rustbox-nocloud: running first-boot runcmd..."
    /bin/sh "${RUNCMD_FILE}" || true
    mkdir -p "$(dirname "${DONE_STAMP}")"
    touch "${DONE_STAMP}"
fi
rm -f "${RUNCMD_FILE}"
