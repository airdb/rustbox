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

# 2. Auto-expand root partition & ext4 filesystem on first boot if disk was enlarged
if [ -x /usr/sbin/rustbox-growroot ]; then
    /usr/sbin/rustbox-growroot || true
fi

# 3. Set hostname
if [ -r /etc/hostname ]; then
    hostname "$(cat /etc/hostname)" 2>/dev/null || hostname rustbox
else
    hostname rustbox 2>/dev/null || true
fi

# 4. Coldplug PCI / VirtIO / platform / USB / HID drivers on demand via kernel modalias
if command -v modprobe >/dev/null 2>&1; then
    for m in /sys/bus/pci/devices/*/modalias /sys/bus/virtio/devices/*/modalias /sys/bus/platform/devices/*/modalias; do
        [ -r "$m" ] && modprobe "$(cat "$m")" 2>/dev/null || true
    done
    # Second pass for USB/HID devices enumerated after xhci-pci/virtio controllers load (e.g. UTM Display keyboard)
    if [ -d /sys/bus/usb/devices/usb1 ]; then
        modprobe usbhid 2>/dev/null || true
        modprobe hid-generic 2>/dev/null || true
    fi
    for m in /sys/bus/usb/devices/*/modalias /sys/bus/hid/devices/*/modalias; do
        [ -r "$m" ] && modprobe "$(cat "$m")" 2>/dev/null || true
    done
fi

# 5. Apply NoCloud / cloud-init metadata (hostname, SSH keys, static network, first-boot runcmd)
if [ -x /usr/sbin/rustbox-nocloud ]; then
    /usr/sbin/rustbox-nocloud || true
fi

# 6. Bring up loopback and Ethernet interfaces via dual-stack IPv4/IPv6 DHCP (unless NoCloud configured static IP)
if [ ! -f /run/rustbox-net-configured ] && command -v ip >/dev/null 2>&1; then
    # Alpine linux-virt builds AF_PACKET as a loadable module; DHCPv4 requires it.
    command -v modprobe >/dev/null 2>&1 && modprobe af_packet 2>/dev/null || true
    /bin/mkdir -p /run/dhcpcd /var/lib/dhcpcd 2>/dev/null || true
    ip link set lo up 2>/dev/null || true
    for netpath in /sys/class/net/*; do
        [ -d "$netpath" ] || continue
        iface="$(basename "$netpath")"
        [ "$iface" = "lo" ] && continue
        ip link set "$iface" up 2>/dev/null || true
        if command -v udhcpc >/dev/null 2>&1; then
            udhcpc -i "$iface" -b -q 2>/dev/null || true
        elif command -v dhcpcd >/dev/null 2>&1; then
            dhcpcd -A -b -q "$iface" 2>/dev/null || true
        fi
    done
fi

# 7. Start lightweight SSH daemon (dropbear) if installed
if command -v dropbear >/dev/null 2>&1; then
    mkdir -p /etc/dropbear
    dropbear -R -E 2>/dev/null || true
fi

# 8. Lower kernel console loglevel before spawning interactive shells (errors/panics still print)
[ -w /proc/sys/kernel/printk ] && echo "3 4 1 7" > /proc/sys/kernel/printk 2>/dev/null || true

echo "RustBox OS boot completed."
