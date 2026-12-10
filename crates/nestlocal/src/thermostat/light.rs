//! The light at the unit, in lux, on the gen 3 and Thermostat E (a TI
//! OPT3001 on the display's sensor microcontroller; device::Device::light).
//! occupancy.rs keeps the latest BufferedAmbientLightSensor maxCalibrated:
//! the microcontroller's report divided by the unit's efficiency (U-Boot's
//! ALS_EFF, else product.config's defaultalsefficiency: 1, and 0.2 on the
//! Thermostat E). The sensor measures lux; the firmware reports it in tenths,
//! times its ALS factor, 1.1 for the cover from 1.5.39 on. Lux is the reading
//! / 10. Firmware 1.0.x (Backplate-5.0 and 5.1) scales the report otherwise,
//! and gives none.

use crate::cloud::json::Fields;

/// The light in lux; none where the unit has no light reported or the
/// reading's scale is not known.
pub fn lux(dev: &Fields, reading: u32) -> Option<f64> {
    if !crate::device::current().light {
        return None;
    }
    from_report(dev, reading)
}

fn from_report(dev: &Fields, reading: u32) -> Option<f64> {
    let version = dev.get("backplate_mono_version").and_then(|v| v.as_str()).unwrap_or("");
    (!version.is_empty() && !version.starts_with("1.0.")).then_some(f64::from(reading) / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    #[test]
    fn a_reading_is_tenths_of_lux_from_firmware_1_5_on() {
        let dev = |v: &str| fields! {"backplate_mono_version" => v};
        assert_eq!(from_report(&dev("2.3.52"), 3300), Some(330.0));
        assert_eq!(from_report(&dev("1.5.39"), 0), Some(0.0));
        assert_eq!(from_report(&dev("1.0.36"), 3300), None, "scaled otherwise");
        assert_eq!(from_report(&Fields::new(), 3300), None, "no firmware reported");
    }
}
