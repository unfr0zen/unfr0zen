//! The maintenance band: how far the room may drift past the setpoint before
//! heating or cooling runs again, a band per side. The unit picks its own:
//! from firmware 6.2 on it learns them, choosing 0.17, 0.28, 0.39 or 0.50 °C
//! from how its cycles go; older firmware keeps 0.39 °C heating and 0.56 °C
//! cooling. nlclient's patched screen code (platform/common/nlclient/src/band.h)
//! takes a band of the owner's for either side instead, from
//! /var/run/unfr0zen/band ("heat cool", in hundredths of a °C, 0 for the
//! unit's own), at its next bucket commit, and writes what is in force to
//! band.state ("pid heat-set cool-set heat cool", 0 where nothing is known
//! yet). The setup gives nestlocal -maintenance-band where it set nlclient
//! up so.
//!
//! The request is two fields per side of the device bucket, which the store
//! keeps and the held subscribe takes to nlclient, so a change makes it
//! commit at once: the band, and whether it is the unit's own (auto). Auto
//! is the default.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::cloud::json::{number, truthy, Fields};
use crate::cloud::store::Store;

/// The bands that may be set, °C: from the narrowest the unit learns, 0.3 °F,
/// to 1.5 °F, the widest Google's own app offers. nlclient refuses others.
pub const LOWEST: f64 = 0.17;
pub const HIGHEST: f64 = 0.83;
/// The bands offered as choices, °C to the hundredth, for a unit showing °C
/// or °F: the 4th generation's own choices in that scale within LOWEST to
/// HIGHEST, 0.2 to 0.8 °C and 0.3 to 1.5 °F (it adds 1 °C and 2 °F).
pub const PRESETS_CELSIUS: [f64; 5] = [0.2, 0.3, 0.4, 0.5, 0.8];
pub const PRESETS_FAHRENHEIT: [f64; 5] = [0.17, 0.28, 0.39, 0.56, 0.83];

/// A preset's label in the unit's scale, to the tenth: 0.56 °C reads 1 °F.
pub fn preset_label(celsius: f64, fahrenheit: bool) -> String {
    let (value, unit) = if fahrenheit { (celsius * 1.8, "°F") } else { (celsius, "°C") };
    format!("{} {unit}", (value * 10.0).round() / 10.0)
}
/// The band a side takes when it stops being auto with none set or known.
pub const DEFAULT: f64 = 0.39;
const FILE: &str = "band";
const STATE_FILE: &str = "band.state";
const POLL: Duration = Duration::from_secs(5);

/// A side of the band: heating's, below the setpoint, or cooling's, above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Heat,
    Cool,
}

impl Side {
    pub const ALL: [Side; 2] = [Side::Heat, Side::Cool];

    /// The command setting the band, as MQTT's state names it too.
    pub fn command(self) -> &'static str {
        match self {
            Side::Heat => "heat_band",
            Side::Cool => "cool_band",
        }
    }

    /// The command making it the unit's own band, as MQTT's state names it too.
    pub fn auto_command(self) -> &'static str {
        match self {
            Side::Heat => "heat_band_auto",
            Side::Cool => "cool_band_auto",
        }
    }

    /// The device bucket's field holding the band set, °C.
    pub fn field(self) -> &'static str {
        match self {
            Side::Heat => "unfr0zen_heat_band",
            Side::Cool => "unfr0zen_cool_band",
        }
    }

    /// The device bucket's field saying it is the unit's own band.
    pub fn auto_field(self) -> &'static str {
        match self {
            Side::Heat => "unfr0zen_heat_band_auto",
            Side::Cool => "unfr0zen_cool_band_auto",
        }
    }

    /// The command named `name` and whether it is the auto one.
    pub fn of_command(name: &str) -> Option<(Side, bool)> {
        Side::ALL.into_iter().find_map(|side| {
            (name == side.command()).then_some((side, false)).or((name == side.auto_command()).then_some((side, true)))
        })
    }
}

/// What nlclient reports: each side's band in force, °C, unknown until the
/// unit has picked one since nlclient started.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shown {
    pub heat: Option<f64>,
    pub cool: Option<f64>,
}

impl Shown {
    pub fn get(&self, side: Side) -> Option<f64> {
        match side {
            Side::Heat => self.heat,
            Side::Cool => self.cool,
        }
    }
}

/// The state file's text: five whole numbers.
pub fn parse_state(text: &str) -> Option<Shown> {
    let numbers: Vec<u32> = text.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
    let [_, _, _, heat, cool] = numbers[..] else { return None };
    let band = |h: u32| (h != 0).then(|| f64::from(h) / 100.0);
    Some(Shown { heat: band(heat), cool: band(cool) })
}

/// °C to the hundredth.
fn hundredths(celsius: f64) -> f64 {
    (celsius * 100.0).round() / 100.0
}

/// A side's band set, °C, if one is stored within the range.
pub fn stored(dev: &Fields, side: Side) -> Option<f64> {
    number(dev.get(side.field())).map(hundredths).filter(|b| (LOWEST..=HIGHEST).contains(b))
}

/// Whether a side's band is the unit's own: unset, it is.
pub fn automatic(dev: &Fields, side: Side) -> bool {
    dev.get(side.auto_field()).is_none_or(|v| truthy(Some(v))) || stored(dev, side).is_none()
}

/// The request for nlclient: each side's band, hundredths of a °C, 0 auto.
pub fn request(dev: &Fields) -> String {
    let side = |side| if automatic(dev, side) { 0 } else { (stored(dev, side).unwrap_or(0.0) * 100.0).round() as u32 };
    format!("{} {}\n", side(Side::Heat), side(Side::Cool))
}

/// What is reported for a side: its band, °C (auto, the one in force, else
/// the one set), and whether it is auto.
pub fn reported(dev: &Fields, side: Side, shown: Option<Shown>) -> (Option<f64>, bool) {
    let automatic = automatic(dev, side);
    let in_force = shown.and_then(|s| s.get(side));
    let band = if automatic { in_force } else { stored(dev, side).or(in_force) };
    (band, automatic)
}

/// A band as a command gives it, °C: LOWEST to HIGHEST, to the hundredth.
pub fn parse_band(arg: &str) -> Result<f64, String> {
    match arg.trim().parse::<f64>().ok().filter(|b| b.is_finite()).map(hundredths) {
        Some(b) if (LOWEST..=HIGHEST).contains(&b) => Ok(b),
        _ => Err(format!("expected a band, {LOWEST:.2}-{HIGHEST:.2} °C")),
    }
}

/// The fields setting a side's band: it stops being auto.
pub fn band_change(side: Side, celsius: f64) -> Fields {
    crate::fields! {side.field() => celsius, side.auto_field() => false}
}

/// The fields making a side's band the unit's own, or not. Not, it takes the
/// band stored, else the one in force, else DEFAULT.
pub fn auto_change(side: Side, on: bool, dev: &Fields, shown: Option<Shown>) -> Fields {
    if on {
        return crate::fields! {side.auto_field() => true};
    }
    let in_force = shown.and_then(|s| s.get(side)).filter(|b| (LOWEST..=HIGHEST).contains(b));
    band_change(side, stored(dev, side).or(in_force).unwrap_or(DEFAULT))
}

/// Whether `change` touches the band.
pub fn changes(change: &Fields) -> bool {
    Side::ALL.iter().any(|side| change.contains_key(side.field()) || change.contains_key(side.auto_field()))
}

/// Publishes the request the device bucket would hold with `change` merged
/// in, before the merge reaches nlclient.
pub fn publish_with(store: &Store, serial: &str, change: &Fields) {
    let mut dev = store.get(&format!("device.{serial}")).map(|o| o.value).unwrap_or_default();
    dev.extend(change.iter().map(|(k, v)| (k.clone(), v.clone())));
    publish(&dev);
}

/// Publishes the request at startup, before nlclient's first commit.
pub fn republish(store: &Store, serial: &str) {
    publish(&store.get(&format!("device.{serial}")).map(|o| o.value).unwrap_or_default());
}

fn publish(dev: &Fields) {
    if let Err(e) = crate::nlclient::settings_ui::publish(FILE, request(dev).as_bytes()) {
        crate::logf!("maintenance band: {e}");
    }
}

type Watcher = Box<dyn Fn() + Send + Sync>;

/// Whether the unit takes a band of its owner's, what it reports, as last
/// read from its state file (none: nlclient yet to commit), and who is told
/// when that changes.
#[derive(Default)]
pub struct Watch {
    offered: AtomicBool,
    shown: Mutex<Option<Shown>>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Watch {
    pub fn shown(&self) -> Option<Shown> {
        *self.shown.lock().unwrap()
    }

    /// The unit takes a band of its owner's (-maintenance-band), from the
    /// start: its endpoints and entities are there before nlclient reports.
    pub fn offer(&self) {
        self.offered.store(true, Ordering::Relaxed);
    }

    /// Whether the unit takes a band of its owner's: offered, or reported.
    pub fn offered(&self) -> bool {
        self.offered.load(Ordering::Relaxed) || self.shown().is_some()
    }

    /// Calls f whenever what the unit reports changes.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    /// Takes the state file's text (none: no file), telling the watchers of
    /// a change.
    fn update(&self, text: Option<&str>) {
        self.set_shown(text.and_then(parse_state));
    }

    /// Takes what the unit reports, telling the watchers of a change.
    pub fn set_shown(&self, shown: Option<Shown>) {
        if std::mem::replace(&mut *self.shown.lock().unwrap(), shown) != shown {
            for w in self.watchers.lock().unwrap().iter() {
                w();
            }
        }
    }
}

/// Reads the state file whenever nlclient writes it, and every POLL.
pub fn watch(watch: Arc<Watch>) {
    crate::nlclient::settings_ui::follow(STATE_FILE, POLL, move |text| watch.update(text));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn nlclient_gets_each_sides_band_in_hundredths_and_0_while_auto() {
        assert_eq!(request(&fields! {}), "0 0\n");
        let heat = band_change(Side::Heat, 0.17);
        assert_eq!(request(&heat), "17 0\n");
        let mut both = heat.clone();
        both.extend(band_change(Side::Cool, 0.5));
        assert_eq!(request(&both), "17 50\n");
        both.extend(auto_change(Side::Heat, true, &both.clone(), None));
        assert_eq!(request(&both), "0 50\n");
        // A band without its auto field is set; out of range, auto.
        assert_eq!(request(&fields! {"unfr0zen_cool_band" => json!(0.28)}), "0 0\n");
        assert_eq!(
            request(&fields! {"unfr0zen_cool_band" => json!(0.28), "unfr0zen_cool_band_auto" => false}),
            "0 28\n"
        );
        assert_eq!(request(&fields! {"unfr0zen_heat_band" => json!(0.9), "unfr0zen_heat_band_auto" => false}), "0 0\n");
    }

    #[test]
    fn bands_are_hundredths_from_lowest_to_highest() {
        assert_eq!(parse_band("0.17"), Ok(0.17));
        assert_eq!(parse_band(" 0.5 "), Ok(0.5));
        assert_eq!(parse_band("0.333"), Ok(0.33));
        assert_eq!(parse_band("0.83"), Ok(0.83), "1.5 °F");
        for bad in ["0.16", "0.84", "1", "", "auto", "NaN", "inf"] {
            assert!(parse_band(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_state_file_has_the_bands_in_force() {
        assert_eq!(parse_state("812 17 0 17 39\n"), Some(Shown { heat: Some(0.17), cool: Some(0.39) }));
        assert_eq!(parse_state("812 0 0 39 56"), Some(Shown { heat: Some(0.39), cool: Some(0.56) }));
        assert_eq!(parse_state("812 0 0 0 0"), Some(Shown { heat: None, cool: None }));
        for bad in ["", "812 17 0 17", "812 17 0 17 39 1", "a b c d e"] {
            assert_eq!(parse_state(bad), None, "{bad}");
        }
    }

    #[test]
    fn auto_reports_the_band_in_force_and_set_the_band_set() {
        let shown = Some(Shown { heat: Some(0.28), cool: None });
        assert_eq!(reported(&fields! {}, Side::Heat, shown), (Some(0.28), true));
        assert_eq!(reported(&fields! {}, Side::Cool, shown), (None, true));
        assert_eq!(reported(&fields! {}, Side::Heat, None), (None, true));
        let set = band_change(Side::Heat, 0.2);
        assert_eq!(reported(&set, Side::Heat, shown), (Some(0.2), false));
        assert_eq!(reported(&set, Side::Heat, None), (Some(0.2), false));
    }

    #[test]
    fn leaving_auto_takes_the_stored_then_the_band_in_force_then_the_default() {
        let shown = Some(Shown { heat: Some(0.28), cool: None });
        let off = |dev: Fields, side| auto_change(side, false, &dev, shown)[side.field()].clone();
        assert_eq!(off(fields! {"unfr0zen_heat_band" => json!(0.2)}, Side::Heat), json!(0.2));
        assert_eq!(off(fields! {}, Side::Heat), json!(0.28));
        assert_eq!(off(fields! {}, Side::Cool), json!(DEFAULT));
        assert_eq!(auto_change(Side::Cool, false, &fields! {}, shown)["unfr0zen_cool_band_auto"], json!(false));
        assert_eq!(auto_change(Side::Cool, true, &fields! {}, shown), fields! {"unfr0zen_cool_band_auto" => true});
    }

    #[test]
    fn commands_name_their_side() {
        assert_eq!(Side::of_command("heat_band"), Some((Side::Heat, false)));
        assert_eq!(Side::of_command("cool_band_auto"), Some((Side::Cool, true)));
        assert_eq!(Side::of_command("band"), None);
        assert!(changes(&band_change(Side::Cool, 0.3)));
        assert!(!changes(&fields! {"fan_mode" => "on"}));
    }

    #[test]
    fn watchers_hear_of_changes_only() {
        let watch = Watch::default();
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        watch.on_change(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        watch.update(Some("1 0 0 0 0"));
        watch.update(Some("2 0 0 0 0"));
        watch.update(Some("2 0 0 39 39"));
        watch.update(None);
        watch.update(Some("garbage"));
        assert_eq!(told.load(Ordering::Relaxed), 3);
        assert!(!watch.offered());
        watch.offer();
        assert!(watch.offered() && watch.shown().is_none());
    }
}
