#!/bin/sh
# /etc/init.d/rcS — RustBox OS early boot initialization (VM & IoT devices)
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

# 1. Mount kernel virtual filesystems and remount root read-write
# Use explicit /bin/mount before /proc is mounted so brush does not need /proc/self/exe.
/bin/mount -t proc proc /proc 2>/dev/null || true
/bin/mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
/bin/mkdir -p /dev/pts /dev/shm /proc /sys /run /tmp
/bin/mount -t sysfs sysfs /sys 2>/dev/null || true
/bin/mount -t devpts devpts /dev/pts 2>/dev/null || true
/bin/mount -t tmpfs tmpfs /run 2>/dev/null || true
/bin/mount -t tmpfs tmpfs /tmp 2>/dev/null || true
/bin/mount -o remount,rw / 2>/dev/null || true

# 2. Set hostname
if [ -r /etc/hostname ]; then
    hostname "$(cat /etc/hostname)" 2>/dev/null || hostname rustbox
else
    hostname rustbox 2>/dev/null || true
fi

# 3. Load VM network driver on demand (prefer virtio_net; fall back to e1000/e1000e only if no NIC exists)
if command -v modprobe >/dev/null 2>&1; then
    modprobe virtio_net 2>/dev/null || true
    has_nic=0
    for netpath in /sys/class/net/*; do
        [ -d "$netpath" ] || continue
        [ "$(basename "$netpath")" = "lo" ] && continue
        has_nic=1
        break
    done
    if [ "$has_nic" = "0" ]; then
        modprobe e1000 2>/dev/null || true
        modprobe e1000e 2>/dev/null || true
    fi
fi

# 4. Bring up loopback and first Ethernet interface via IPv4 DHCP
if command -v ip >/dev/null 2>&1; then
    ip link set lo up 2>/dev/null || true
    for netpath in /sys/class/net/*; do
        [ -d "$netpath" ] || continue
        iface="$(basename "$netpath")"
        [ "$iface" = "lo" ] && continue
        ip link set "$iface" up 2>/dev/null || true
        if command -v udhcpc >/dev/null 2>&1; then
            udhcpc -i "$iface" -b -q 2>/dev/null || true
        elif command -v dhcpcd >/dev/null 2>&1; then
            dhcpcd -4 -b -q "$iface" 2>/dev/null || true
        fi
        break
    done
fi

# 5. Start lightweight SSH daemon (dropbear) if installed
if command -v dropbear >/dev/null 2>&1; then
    mkdir -p /etc/dropbear
    dropbear -R -E 2>/dev/null || true
fi

# 6. Lower kernel console loglevel before spawning interactive shells (errors/panics still print)
[ -w /proc/sys/kernel/printk ] && echo "3 4 1 7" > /proc/sys/kernel/printk 2>/dev/null || true

echo "RustBox OS boot completed."
