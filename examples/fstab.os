# /etc/fstab — RustBox OS static filesystem table
proc        /proc     proc      defaults,nosuid,nodev,noexec  0  0
sysfs       /sys      sysfs     defaults,nosuid,nodev,noexec  0  0
devtmpfs    /dev      devtmpfs  mode=0755,nosuid              0  0
devpts      /dev/pts  devpts    gid=5,mode=620                0  0
tmpfs       /run      tmpfs     mode=0755,nosuid,nodev        0  0
tmpfs       /tmp      tmpfs     mode=1777,nosuid,nodev        0  0
