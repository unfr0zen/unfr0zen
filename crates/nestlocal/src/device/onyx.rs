//! The Thermostat E (onyx, i.MX6UL, 320-pixel LCD).

use super::{diamond3, Ble, Device, Hci, Power, Radio};

pub static DEVICE: Device = Device {
    name: "onyx",
    generation: 4,
    // The gen 3's EM3581, image and lines; Nest's wpantund.conf sets no TXPowerMode.
    radio: Some(Radio { tx_power_mode: 0, ..diamond3::RADIO }),
    ble: Some(Ble::Hci(Hci { uart: "/dev/ttyble0", alias: "serial-ble0" })),
    display: 320,
    power: Power {
        backplate: "/sys/bus/platform/devices/0.sensor-mcu-gpios/detect#/value",
        usb: "/sys/class/power_supply/imx_usb_charger/online",
    },
    backplate_uart: Some("/dev/ttymxc2"),
    light: true,
    proximity: false,
};
