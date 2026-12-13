#!/bin/sh
# /usr/sbin/rustbox-hw — Lightweight IoT hardware, wireless & power helper for RustBox OS.
#
# Subcommands:
#   info                               Show watchdog, wireless, GPIO, I2C, SPI, and power states
#   wifi-connect <ssid> [psk] [iface]  Connect to Wi-Fi via wpa_supplicant + dhcpcd
#   gpio-list                          List GPIO chips (/dev/gpiochip* or /sys/class/gpio)
#   i2c-scan [bus]                     Scan I2C bus via i2cdetect or list /dev/i2c-*
#   spi-list                           List SPI devices (/dev/spidev*)
#   suspend [mem|freeze|standby]       Enter low-power sleep via /sys/power/state

set -eu

cmd_info() {
    echo "RustBox Hardware & Peripherals"
    if [ -c /dev/watchdog ]; then
        echo "  Watchdog:   /dev/watchdog (present)"
    else
        echo "  Watchdog:   none"
    fi

    wifi_ifaces=""
    for p in /sys/class/net/*/wireless; do
        [ -d "$p" ] || continue
        iface="$(basename "$(dirname "$p")")"
        wifi_ifaces="${wifi_ifaces:+${wifi_ifaces} }${iface}"
    done
    echo "  Wi-Fi:      ${wifi_ifaces:-none}"

    bt_devs=""
    for p in /sys/class/bluetooth/hci*; do
        [ -e "$p" ] || continue
        bt_devs="${bt_devs:+${bt_devs} }$(basename "$p")"
    done
    echo "  Bluetooth:  ${bt_devs:-none}"

    gpio_chips=""
    for p in /dev/gpiochip*; do
        [ -e "$p" ] || continue
        gpio_chips="${gpio_chips:+${gpio_chips} }${p}"
    done
    echo "  GPIO:       ${gpio_chips:-none}"

    i2c_devs=""
    for p in /dev/i2c-*; do
        [ -e "$p" ] || continue
        i2c_devs="${i2c_devs:+${i2c_devs} }${p}"
    done
    echo "  I2C:        ${i2c_devs:-none}"

    spi_devs=""
    for p in /dev/spidev*; do
        [ -e "$p" ] || continue
        spi_devs="${spi_devs:+${spi_devs} }${p}"
    done
    echo "  SPI:        ${spi_devs:-none}"

    if [ -r /sys/power/state ]; then
        echo "  Power:      $(cat /sys/power/state)"
    else
        echo "  Power:      unavailable"
    fi
}

cmd_wifi_connect() {
    ssid="${1:-}"
    psk="${2:-}"
    iface="${3:-}"

    if [ -z "${ssid}" ]; then
        echo "Usage: rustbox-hw wifi-connect <ssid> [psk] [iface]" >&2
        exit 1
    fi

    if [ -z "${iface}" ]; then
        for p in /sys/class/net/*/wireless; do
            [ -d "$p" ] || continue
            iface="$(basename "$(dirname "$p")")"
            break
        done
    fi
    if [ -z "${iface}" ]; then
        echo "rustbox-hw: no wireless interface found" >&2
        exit 1
    fi

    if ! command -v wpa_supplicant >/dev/null 2>&1; then
        echo "rustbox-hw: wpa_supplicant not installed (build with IOT_EXTRAS=1 or run 'apt install wpasupplicant')" >&2
        exit 1
    fi

    # Reject newlines/control characters that could inject arbitrary wpa_supplicant directives.
    case "${ssid}${psk}" in
        *"$(printf '\n')"*|*"$(printf '\r')"*)
            echo "rustbox-hw: ERROR: SSID and PSK must not contain newline characters" >&2
            exit 1
            ;;
    esac

    escape_wpa_str() {
        printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'
    }
    esc_ssid="$(escape_wpa_str "${ssid}")"
    esc_psk="$(escape_wpa_str "${psk}")"

    mkdir -p /etc/wpa_supplicant
    conf="/etc/wpa_supplicant/wpa_supplicant.conf"
    # Create config with 0600 permissions from the start (avoid temporary world-readable window).
    (
        umask 077
        {
            echo "ctrl_interface=/run/wpa_supplicant"
            echo "update_config=1"
            echo "network={"
            printf '    ssid="%s"\n' "${esc_ssid}"
            if [ -n "${psk}" ]; then
                printf '    psk="%s"\n' "${esc_psk}"
            else
                echo "    key_mgmt=NONE"
            fi
            echo "}"
        } > "${conf}"
    )
    chmod 0600 "${conf}"

    ip link set "${iface}" up 2>/dev/null || true
    wpa_supplicant -B -i "${iface}" -c "${conf}"
    if command -v dhcpcd >/dev/null 2>&1; then
        dhcpcd -A -b -q "${iface}" 2>/dev/null || true
    fi
    echo "rustbox-hw: connecting ${iface} to '${ssid}'"
}

cmd_gpio_list() {
    if command -v gpiodetect >/dev/null 2>&1; then
        gpiodetect
    else
        ls -l /dev/gpiochip* /sys/class/gpio 2>/dev/null || echo "No GPIO devices found."
    fi
}

cmd_i2c_scan() {
    bus="${1:-}"
    if [ -n "${bus}" ] && command -v i2cdetect >/dev/null 2>&1; then
        i2cdetect -y "${bus}"
    elif command -v i2cdetect >/dev/null 2>&1; then
        i2cdetect -l
    else
        ls -l /dev/i2c-* 2>/dev/null || echo "No I2C buses found."
    fi
}

cmd_spi_list() {
    ls -l /dev/spidev* 2>/dev/null || echo "No SPI devices found."
}

cmd_suspend() {
    mode="${1:-mem}"
    if [ ! -w /sys/power/state ]; then
        echo "rustbox-hw: /sys/power/state is not writable on this platform" >&2
        exit 1
    fi
    sync
    printf '%s\n' "${mode}" > /sys/power/state
}

case "${1:-info}" in
    info)         cmd_info ;;
    wifi-connect) shift; cmd_wifi_connect "$@" ;;
    gpio-list)    cmd_gpio_list ;;
    i2c-scan)     shift; cmd_i2c_scan "$@" ;;
    spi-list)     cmd_spi_list ;;
    suspend)      shift; cmd_suspend "$@" ;;
    -h|--help|help)
        echo "Usage: rustbox-hw <info|wifi-connect <ssid> [psk] [iface]|gpio-list|i2c-scan [bus]|spi-list|suspend [mem|freeze]>"
        ;;
    *)
        echo "rustbox-hw: unknown command '$1'" >&2
        exit 1
        ;;
esac
