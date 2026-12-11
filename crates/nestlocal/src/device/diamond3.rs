//! The gen3 (diamond3, i.MX6SoloX).

use super::{Ble, Da14580, Device, NcpWake, Power, Radio};

pub static DEVICE: Device = Device {
    name: "diamond3",
    generation: 3,
    // An EM3581 on /dev/spidev_em35x, its lines through the em35x-gpios
    // platform device. Its image serves Thread and Zigbee alike, and loads at
    // 0x08002000 with its address table at 0x08004000, past Nest's 16 KiB
    // bootloader. Nest's wpantund.conf has TXPowerMode 2: the alternate
    // transmit path, into the board's amplifier.
    radio: Some(RADIO),
    ble: Some(Ble::Da14580(Da14580 {
        uart: "/dev/ttyble0",
        node: "/dev/ttymxc4",
        reset: "/sys/bus/platform/devices/0.ble0-da14580-gpios/reset",
        firmware: "/usr/share/dialog/data/firmware/nl_ble_peripheral_app_firmware.bin",
    })),
    display: 480,
    // The sensor MCU's backplate detect line, and the i.MX USB charger.
    power: Power {
        backplate: "/sys/bus/platform/devices/0.sensor-mcu-gpios/detect#/value",
        usb: "/sys/class/power_supply/imx_usb_charger/online",
    },
    // The sensor MCU's UART, raw at 115200 Bd.
    backplate_uart: Some("/dev/ttymxc5"),
    light: true,
    proximity: false,
};

pub const RADIO: Radio = Radio {
    spi: "/dev/spidev_em35x",
    reset: "/sys/bus/platform/devices/0.em35x-gpios/reset",
    host_int: "/sys/bus/platform/devices/0.em35x-gpios/irq",
    wake: Some("/sys/bus/platform/devices/0.em35x-gpios/wake"),
    chip_select: None,
    zigbee_image: include_bytes!(concat!(env!("OUT_DIR"), "/radio-em3581.bin")),
    version_at: 0x2058,
    selects_zigbee: true,
    tx_power_mode: 0x0002,
    ncp_wake: Some(NcpWake::Handshake),
};
