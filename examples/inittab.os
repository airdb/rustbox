# RustBox OS /etc/inittab (VM & IoT devices)
::sysinit:/etc/init.d/rcS

# Serial consoles (ARM64 QEMU/RPi uses ttyAMA0, x86_64 uses ttyS0)
ttyAMA0::respawn:-/bin/bash
ttyS0::respawn:-/bin/bash
# Virtual console uses askfirst so headless VMs do not spawn an idle bash process
tty1::askfirst:-/bin/bash

::ctrlaltdel:/sbin/reboot
::shutdown:/bin/sync
::shutdown:/bin/umount -a -r
