//! Conversions and rounding the protocols share: °C and °F, the tenths and
//! hundredths values are shown to, and the hundredths of a degree Matter and
//! ZCL carry temperatures in.

/// °C as °F.
pub fn to_fahrenheit(celsius: f64) -> f64 {
    celsius * 1.8 + 32.0
}

/// °F as °C.
pub fn to_celsius(fahrenheit: f64) -> f64 {
    (fahrenheit - 32.0) / 1.8
}

/// A value to the tenth.
pub fn tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// A value to the hundredth.
pub fn hundredths(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// °C as Matter's and ZCL's hundredths of a degree.
pub fn centi(celsius: f64) -> i16 {
    (celsius * 100.0).round() as i16
}

/// Hundredths of a degree as °C.
pub fn from_centi(centi: i16) -> f64 {
    f64::from(centi) / 100.0
}

/// °C as a measured temperature's hundredths of a degree, none outside the
/// -273.15 to 327.67 °C Matter and ZCL can carry.
pub fn measured_centi(celsius: f64) -> Option<i16> {
    let centi = (celsius * 100.0).round();
    (-27315.0..=32767.0).contains(&centi).then_some(centi as i16)
}

/// Hundredths of a degree as the °C argument the commands take.
pub fn degrees(centi: i16) -> String {
    format!("{}", from_centi(centi))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn celsius_and_fahrenheit_convert_both_ways() {
        for (c, f) in [(-40.0, -40.0), (0.0, 32.0), (20.0, 68.0), (37.0, 98.6), (100.0, 212.0)] {
            assert!((to_fahrenheit(c) - f).abs() < 1e-9, "{c} °C");
            assert!((to_celsius(f) - c).abs() < 1e-9, "{f} °F");
        }
    }

    #[test]
    fn values_round_to_the_tenth_and_hundredth_half_away_from_zero() {
        assert_eq!(tenths(18.25), 18.3);
        assert_eq!(tenths(-0.25), -0.3);
        assert_eq!(tenths(21.04), 21.0);
        assert_eq!(hundredths(19.995), 20.0);
        assert_eq!(hundredths(24.44444), 24.44);
        assert_eq!(hundredths(-0.504), -0.5);
    }

    #[test]
    fn hundredths_of_a_degree_round_trip() {
        assert_eq!(centi(21.666), 2167);
        assert_eq!(centi(-0.004), 0);
        assert_eq!(from_centi(2167), 21.67);
        assert_eq!(degrees(2150), "21.5");
        assert_eq!(degrees(-50), "-0.5");
        assert_eq!(degrees(2000), "20");
    }

    #[test]
    fn measured_temperatures_outside_what_the_protocols_carry_are_none() {
        assert_eq!(measured_centi(21.5), Some(2150));
        assert_eq!(measured_centi(-273.15), Some(-27315));
        assert_eq!(measured_centi(327.67), Some(32767));
        assert_eq!(measured_centi(-273.16), None);
        assert_eq!(measured_centi(327.68), None);
        assert_eq!(measured_centi(f64::NAN), None);
    }
}
