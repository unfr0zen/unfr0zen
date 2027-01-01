//! The weather nlclient's /weather gets: what Home Assistant publishes,
//! in the shape nlclient's nlWeatherParser reads (6.4-8; the same keys in
//! 5.9.4-5):
//!
//!   current.temp_c, current.humidity   required: without both the whole
//!                                      answer is dropped
//!   current.icon                       a condition name, see nest_icon
//!   current.sunrise, current.sunset    epoch s. The screen shows the day
//!                                      image when sunrise < now < sunset
//!   forecast.hourly[]                  hour (1-48), time (epoch s),
//!                                      temp_c, humidity
//!   forecast.daily[]                   up to 6: date (epoch s),
//!                                      temp_low_c, temp_high_c, humidity
//!
//!   location.timezone_long             a zone under /usr/share/zoneinfo,
//!                                      read by its nlTimeZoneParser: the
//!                                      unit's time zone (system/clock.rs)
//!
//! Everything but the first two is optional. The icon picks one of the
//! unit's Weather_*.png: ClearDay/Night, PartlyCloudyDay/Night, Snow,
//! Rain, Cloudy, or Default when there is none. The location stands alone:
//! nlclient reads it from an answer with no weather too.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use chrono::{DateTime, Duration, FixedOffset};
use serde::Deserialize;
use serde_json::Value;

use crate::cloud::json::{num, Fields};
use crate::{fields, logf};

/// Home Assistant's latest readings (set/outdoor_temperature,
/// set/outdoor_humidity), conditions and forecast (set/weather), and time
/// zone (set/time_zone, Zigbee's or Matter's, or the Zigbee coordinator's
/// offset).
#[derive(Default)]
pub struct Outdoor {
    state: Mutex<State>,
    /// Woken when the zone changes (clock::apply_zones).
    zone_changed: tokio::sync::Notify,
    /// A change apply_zones has yet to finish with, which keeps the unit
    /// awake for it.
    zone_pending: AtomicBool,
    watchers: Mutex<Vec<Watcher>>,
}

type Watcher = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    temp: Option<f64>,
    humidity: Option<f64>,
    current: Fields,  // icon, sunrise, sunset
    forecast: Fields, // hourly, daily
    /// Home Assistant's own condition ("rainy", "pouring", ...), finer
    /// than the icon, for themes.
    condition: Option<String>,
    zone: Option<String>,
    /// The zone came by name (set/time_zone), with its own daylight saving
    /// time rules: the Zigbee coordinator's offset does not replace it.
    named: bool,
    /// Where zone files are: clock::ZONEINFO unless set.
    zoneinfo: Option<PathBuf>,
    /// Where the zone that came by name is kept through restarts.
    zone_store: Option<PathBuf>,
    /// The name zone_store holds.
    kept: Option<String>,
}

/// set/weather's payload: Home Assistant's own names, a weather entity's
/// condition, sun.sun's next_rising and next_setting, and the lists
/// weather.get_forecasts returns. daily may be a twice_daily list (NWS has
/// no daily): day and night halves, with the night's temperature as the
/// low.
#[derive(Deserialize, Default)]
pub struct HAWeather {
    #[serde(default)]
    pub condition: String,
    #[serde(default)]
    pub next_rising: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub next_setting: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub hourly: Option<Vec<HAForecast>>,
    #[serde(default)]
    pub daily: Option<Vec<HAForecast>>,
}

#[derive(Deserialize, Clone)]
pub struct HAForecast {
    #[serde(default)]
    pub datetime: Option<DateTime<FixedOffset>>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub templow: Option<f64>,
    #[serde(default)]
    pub humidity: Option<f64>,
    #[serde(default)]
    pub is_daytime: Option<bool>, // twice_daily only
}

/// Folds a twice_daily list into days: each daytime half, with the next
/// half's temperature as its low. A daily list passes as it is.
fn days(forecasts: &[HAForecast]) -> Vec<HAForecast> {
    let mut out = Vec::new();
    for (i, f) in forecasts.iter().enumerate() {
        match f.is_daytime {
            None => out.push(f.clone()),
            Some(true) => {
                let mut day = f.clone();
                if let Some(next) = forecasts.get(i + 1).filter(|n| n.is_daytime == Some(false)) {
                    day.templow = next.temperature;
                }
                out.push(day);
            }
            Some(false) => {}
        }
    }
    out
}

/// Home Assistant's conditions as the names the unit knows. windy and
/// exceptional have no match: the unit shows its default image.
fn nest_icon(condition: &str) -> Option<&'static str> {
    Some(match condition {
        "clear-night" => "clear",
        "sunny" => "sunny",
        "partlycloudy" => "partlycloudy",
        "cloudy" | "windy-variant" => "cloudy",
        "fog" => "fog",
        "rainy" | "pouring" => "rain",
        "lightning" | "lightning-rainy" => "tstorms",
        "snowy" => "snow",
        "snowy-rainy" | "hail" => "sleet",
        _ => return None,
    })
}

fn unix(t: Option<DateTime<FixedOffset>>) -> i64 {
    t.map_or(0, |t| t.timestamp())
}

fn put(m: &mut Fields, k: &str, v: Option<f64>) {
    if let Some(v) = v {
        m.insert(k.into(), num(v));
    }
}

impl Outdoor {
    pub fn set(&self, temp: Option<f64>, humidity: Option<f64>) {
        let mut s = self.state.lock().unwrap();
        let warmth = s.temp;
        if temp.is_some() {
            s.temp = temp;
        }
        if humidity.is_some() {
            s.humidity = humidity;
        }
        let changed = s.temp != warmth;
        drop(s);
        if changed {
            self.watchers.lock().unwrap().iter().for_each(|watcher| watcher());
        }
    }

    /// Calls f whenever the temperature changes.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    /// Home Assistant's latest outdoor temperature, °C.
    pub fn temperature(&self) -> Option<f64> {
        self.state.lock().unwrap().temp
    }

    /// The /weather answer under the query key: the weather once both the
    /// temperature and the humidity are known, and the time zone once
    /// known. None while neither is.
    pub fn answer(&self) -> Option<Fields> {
        let s = self.state.lock().unwrap();
        let mut answer = Fields::new();
        if let (Some(temp), Some(humidity)) = (s.temp, s.humidity) {
            let mut current = fields! {"temp_c" => num(temp), "humidity" => num(humidity.round())};
            current.extend(s.current.clone());
            answer.insert("current".into(), Value::Object(current));
            if !s.forecast.is_empty() {
                answer.insert("forecast".into(), Value::Object(s.forecast.clone()));
            }
        }
        if let Some(zone) = &s.zone {
            answer.insert("location".into(), Value::Object(fields! {"timezone_long" => zone.as_str()}));
        }
        (!answer.is_empty()).then_some(answer)
    }

    /// Takes zone ("Europe/London"), a name from set/time_zone, for the
    /// unit's time zone if the unit has its zone file: true when it differs
    /// from the last.
    pub fn set_zone(&self, zone: &str) -> Result<bool, String> {
        self.set_zone_in(&self.zoneinfo(), zone, true)
    }

    /// Takes zone, one that keeps the Zigbee coordinator's offset, unless a
    /// zone came by name: true when it differs from the last.
    pub fn set_offset_zone(&self, zone: &str) -> Result<bool, String> {
        self.set_zone_in(&self.zoneinfo(), zone, false)
    }

    /// The unit's time zone, once known.
    pub fn zone(&self) -> Option<String> {
        self.state.lock().unwrap().zone.clone()
    }

    /// Whether the zone came by name.
    pub fn has_named_zone(&self) -> bool {
        self.state.lock().unwrap().named
    }

    /// Where zone files are.
    pub fn zoneinfo(&self) -> PathBuf {
        let s = self.state.lock().unwrap();
        s.zoneinfo.clone().unwrap_or_else(|| PathBuf::from(crate::system::clock::ZONEINFO))
    }

    /// Looks zones up in dir instead of clock::ZONEINFO.
    #[cfg(test)]
    pub fn use_zoneinfo(&self, dir: &Path) {
        self.state.lock().unwrap().zoneinfo = Some(dir.into());
    }

    /// Keeps a zone that comes by name in path, and takes the one kept there
    /// as the zone, without waking clock::apply_zones: nlclient took it
    /// before the restart.
    pub fn keep_zone(&self, path: &Path) {
        let kept = std::fs::read_to_string(path).ok();
        let zoneinfo = self.zoneinfo();
        let mut s = self.state.lock().unwrap();
        s.zone_store = Some(path.into());
        let Some(zone) = kept.as_deref().map(str::trim).filter(|z| !z.is_empty()) else {
            return;
        };
        if crate::system::clock::zone_known(&zoneinfo, zone) {
            s.zone = Some(zone.into());
            s.named = true;
            s.kept = Some(zone.into());
        } else {
            logf!("time zone {zone:?} in {}: no zone file", path.display());
        }
    }

    /// Takes zone, nlclient's own (its time_zone_file setting), until
    /// another comes: what the unit runs before anything names one.
    pub fn seed_zone(&self, zone: &str) {
        let zoneinfo = self.zoneinfo();
        let mut s = self.state.lock().unwrap();
        if s.zone.is_none() && crate::system::clock::zone_known(&zoneinfo, zone) {
            s.zone = Some(zone.into());
        }
    }

    /// Waits for the zone to change.
    pub async fn zone_changed(&self) {
        self.zone_changed.notified().await;
    }

    /// Whether a change waits for apply_zones.
    pub fn zone_pending(&self) -> bool {
        self.zone_pending.load(Ordering::Relaxed)
    }

    /// apply_zones is done with the changes so far.
    pub fn zone_applied(&self) {
        self.zone_pending.store(false, Ordering::Relaxed);
    }

    fn set_zone_in(&self, zoneinfo: &Path, zone: &str, named: bool) -> Result<bool, String> {
        if !crate::system::clock::zone_known(zoneinfo, zone) {
            return Err(format!("expected a time zone in {}", zoneinfo.display()));
        }
        let mut s = self.state.lock().unwrap();
        if s.named && !named {
            return Ok(false);
        }
        let changed = s.zone.as_deref() != Some(zone);
        s.zone = Some(zone.into());
        s.named = named;
        // Kept whenever the store holds another: a name the zone already
        // was by offset, and one a failed write left out, are kept too.
        if named && s.kept.as_deref() != Some(zone) {
            if let Some(path) = s.zone_store.clone() {
                match crate::system::durable::replace(&path, zone.as_bytes(), 0o644) {
                    Ok(()) => s.kept = Some(zone.into()),
                    Err(e) => logf!("time zone: {}: {e}", path.display()),
                }
            }
        }
        drop(s);
        if changed {
            self.zone_pending.store(true, Ordering::Relaxed);
            self.zone_changed.notify_one();
        }
        Ok(changed)
    }

    /// Everything known so far, whatever is missing: temp_c, humidity,
    /// the current conditions (icon, sunrise, sunset) and forecast, under
    /// the names of the /weather answer, and Home Assistant's condition.
    pub fn known(&self) -> Fields {
        let s = self.state.lock().unwrap();
        let mut known = Fields::new();
        put(&mut known, "temp_c", s.temp);
        put(&mut known, "humidity", s.humidity);
        known.extend(s.current.clone());
        if let Some(condition) = &s.condition {
            known.insert("condition".into(), condition.as_str().into());
        }
        if !s.forecast.is_empty() {
            known.insert("forecast".into(), Value::Object(s.forecast.clone()));
        }
        known
    }

    pub fn set_weather(&self, w: &HAWeather) {
        let mut current = Fields::new();
        if let Some(icon) = nest_icon(&w.condition) {
            current.insert("icon".into(), icon.into());
        }
        if let (Some(rising), Some(setting)) = (w.next_rising, w.next_setting) {
            // By day the next sunrise is tomorrow's; the unit wants today's.
            let rise = if setting < rising { rising - Duration::hours(24) } else { rising };
            current.insert("sunrise".into(), rise.timestamp().into());
            current.insert("sunset".into(), setting.timestamp().into());
        }

        let hourly: Vec<Value> = w
            .hourly
            .iter()
            .flatten()
            .take(48)
            .enumerate()
            .map(|(i, f)| {
                let mut h = fields! {"hour" => i + 1, "time" => unix(f.datetime)};
                put(&mut h, "temp_c", f.temperature);
                put(&mut h, "humidity", f.humidity);
                Value::Object(h)
            })
            .collect();
        let daily: Vec<Value> = days(w.daily.as_deref().unwrap_or_default())
            .into_iter()
            .take(6)
            .map(|f| {
                let mut d = fields! {"date" => unix(f.datetime)};
                put(&mut d, "temp_high_c", f.temperature);
                put(&mut d, "temp_low_c", f.templow);
                put(&mut d, "humidity", f.humidity);
                Value::Object(d)
            })
            .collect();
        let mut forecast = Fields::new();
        if !hourly.is_empty() {
            forecast.insert("hourly".into(), Value::Array(hourly));
        }
        if !daily.is_empty() {
            forecast.insert("daily".into(), Value::Array(daily));
        }

        let mut s = self.state.lock().unwrap();
        s.current = current;
        s.forecast = forecast;
        s.condition = Some(w.condition.clone()).filter(|c| !c.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn forecast(datetime: &str, temperature: f64, is_daytime: Option<bool>) -> HAForecast {
        HAForecast {
            datetime: DateTime::parse_from_rfc3339(datetime).ok(),
            temperature: Some(temperature),
            templow: None,
            humidity: None,
            is_daytime,
        }
    }

    #[test]
    fn twice_daily_folds_into_days() {
        let lows = |list: &[HAForecast]| days(list).iter().map(|d| (d.temperature, d.templow)).collect::<Vec<_>>();
        // Starting at night: that half is no day, and is dropped.
        assert_eq!(
            lows(&[
                forecast("2026-09-29T18:00:00-04:00", 15.0, Some(false)),
                forecast("2026-09-30T06:00:00-04:00", 27.8, Some(true)),
                forecast("2026-09-30T18:00:00-04:00", 16.5, Some(false)),
                forecast("2026-10-01T06:00:00-04:00", 25.0, Some(true)),
            ]),
            vec![(Some(27.8), Some(16.5)), (Some(25.0), None)]
        );
        // Two days running: the first takes no low from the second.
        assert_eq!(
            lows(&[
                forecast("2026-09-30T06:00:00Z", 20.0, Some(true)),
                forecast("2026-10-01T06:00:00Z", 21.0, Some(true))
            ]),
            vec![(Some(20.0), None), (Some(21.0), None)]
        );
        // A daily list, templow and all, passes as it is.
        let mut daily = forecast("2026-09-30T00:00:00Z", 20.0, None);
        daily.templow = Some(9.0);
        assert_eq!(lows(&[daily]), vec![(Some(20.0), Some(9.0))]);
    }

    #[test]
    fn listeners_hear_of_a_new_temperature_alone() {
        let (outdoor, heard) = (Outdoor::default(), std::sync::Arc::new(Mutex::new(0)));
        let count = heard.clone();
        outdoor.on_change(move || *count.lock().unwrap() += 1);
        for (temp, humidity) in [(Some(4.0), None), (None, Some(80.0)), (Some(4.0), Some(81.0)), (Some(4.5), None)] {
            outdoor.set(temp, humidity);
        }
        assert_eq!(*heard.lock().unwrap(), 2);
    }

    #[test]
    fn forecasts_are_cut_to_what_the_unit_reads() {
        let o = Outdoor::default();
        let hours: Vec<_> =
            (0..60).map(|h| forecast(&format!("2026-09-29T{:02}:00:00Z", h % 24), f64::from(h), None)).collect();
        let days_list: Vec<_> =
            (1..=9).map(|d| forecast(&format!("2026-10-0{d}T12:00:00Z"), f64::from(d), None)).collect();
        o.set_weather(&HAWeather { hourly: Some(hours), daily: Some(days_list), ..Default::default() });
        o.set(Some(10.0), Some(50.0));
        let a = Value::Object(o.answer().unwrap());
        let hourly = a["forecast"]["hourly"].as_array().unwrap();
        assert_eq!((hourly.len(), &hourly[0]["hour"], &hourly[47]["hour"]), (48, &json!(1), &json!(48)));
        let daily = a["forecast"]["daily"].as_array().unwrap();
        assert_eq!((daily.len(), &daily[5]["temp_high_c"]), (6, &json!(6)));
        // A sunrise without a sunset is left out; so is a condition the unit
        // has no image for.
        assert!(a["current"].get("sunrise").is_none() && a["current"].get("icon").is_none());

        // The next set/weather replaces the last: no forecast, no forecast key.
        o.set_weather(&HAWeather {
            condition: "pouring".into(),
            next_rising: DateTime::parse_from_rfc3339("2026-09-30T11:00:00Z").ok(),
            ..Default::default()
        });
        let a = o.answer().unwrap();
        assert!(a.get("forecast").is_none());
        assert_eq!(Value::Object(a), json!({"current": {"temp_c": 10, "humidity": 50, "icon": "rain"}}));
    }

    #[test]
    fn the_time_zone_goes_in_the_location_with_or_without_weather() {
        let zoneinfo = std::env::temp_dir().join(format!("nestlocal-zoneinfo-{}", std::process::id()));
        std::fs::create_dir_all(zoneinfo.join("Europe")).unwrap();
        std::fs::write(zoneinfo.join("Europe/London"), b"TZif").unwrap();
        let o = Outdoor::default();
        for zone in ["Europe/Paris", "Europe", "../Europe/London", "/Europe/London", "Europe/./London", ""] {
            assert!(o.set_zone_in(&zoneinfo, zone, true).is_err(), "{zone:?}");
        }
        assert!(o.answer().is_none());
        assert_eq!(o.set_zone_in(&zoneinfo, "Europe/London", true), Ok(true));
        assert_eq!(o.set_zone_in(&zoneinfo, "Europe/London", true), Ok(false));
        assert_eq!(Value::Object(o.answer().unwrap()), json!({"location": {"timezone_long": "Europe/London"}}));
        o.set(Some(4.0), Some(90.0));
        assert_eq!(
            Value::Object(o.answer().unwrap()),
            json!({"current": {"temp_c": 4, "humidity": 90}, "location": {"timezone_long": "Europe/London"}})
        );
        std::fs::remove_dir_all(&zoneinfo).unwrap();
    }

    #[test]
    fn a_zone_by_name_is_not_replaced_by_one_for_an_offset() {
        let zoneinfo = std::env::temp_dir().join(format!("nestlocal-zoneinfo-named-{}", std::process::id()));
        for zone in ["America/New_York", "Etc/GMT+5", "Etc/GMT+4"] {
            std::fs::create_dir_all(zoneinfo.join(zone).parent().unwrap()).unwrap();
            std::fs::write(zoneinfo.join(zone), b"TZif").unwrap();
        }
        let zone = |o: &Outdoor| o.answer().unwrap()["location"]["timezone_long"].clone();
        let o = Outdoor::default();
        // The offset's zone, until a name comes; then the name, whatever
        // the offset.
        assert_eq!(o.set_zone_in(&zoneinfo, "Etc/GMT+5", false), Ok(true));
        assert_eq!(zone(&o), json!("Etc/GMT+5"));
        assert_eq!(o.set_zone_in(&zoneinfo, "America/New_York", true), Ok(true));
        assert_eq!(o.set_zone_in(&zoneinfo, "Etc/GMT+4", false), Ok(false));
        assert!(o.has_named_zone());
        assert_eq!(zone(&o), json!("America/New_York"));
        std::fs::remove_dir_all(&zoneinfo).unwrap();
    }

    #[test]
    fn a_zone_by_name_is_kept_through_a_restart_and_a_change_wakes_the_waiter() {
        let dir = std::env::temp_dir().join(format!("nestlocal-zone-kept-{}", std::process::id()));
        let zoneinfo = dir.join("zoneinfo");
        for zone in ["America/New_York", "Etc/GMT+5"] {
            std::fs::create_dir_all(zoneinfo.join(zone).parent().unwrap()).unwrap();
            std::fs::write(zoneinfo.join(zone), b"TZif").unwrap();
        }
        let store = dir.join("time-zone");
        let changed = |o: &Outdoor| {
            futures_lite::future::block_on(futures_lite::future::poll_once(Box::pin(o.zone_changed()))).is_some()
        };

        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.keep_zone(&store);
        assert_eq!(o.zone(), None, "nothing kept yet");
        assert_eq!(o.set_offset_zone("Etc/GMT+5"), Ok(true));
        assert!(changed(&o), "the offset's zone is a change");
        assert!(!store.exists(), "an offset's zone is not kept");
        assert_eq!(o.set_zone("America/New_York"), Ok(true));
        assert!(changed(&o));
        assert_eq!(o.set_zone("America/New_York"), Ok(false));
        assert!(!changed(&o), "the same zone again is none");
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "America/New_York");

        // Restarted: the kept name, as a name, and no change to apply.
        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.keep_zone(&store);
        assert_eq!((o.zone().as_deref(), o.has_named_zone()), (Some("America/New_York"), true));
        assert!(!changed(&o));
        assert_eq!(o.set_offset_zone("Etc/GMT+5"), Ok(false), "the coordinator's offset does not replace it");

        // A name the zone already was by offset is kept as a name.
        std::fs::remove_file(&store).unwrap();
        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.keep_zone(&store);
        assert_eq!(o.set_offset_zone("Etc/GMT+5"), Ok(true));
        assert_eq!(o.set_zone("Etc/GMT+5"), Ok(false), "the same zone");
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "Etc/GMT+5");
        assert!(o.zone_pending(), "the offset's zone waits for apply_zones");
        o.zone_applied();
        assert!(!o.zone_pending());

        // A write that failed is made by the same name sent again.
        let later = dir.join("later/time-zone");
        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.keep_zone(&later);
        assert_eq!(o.set_zone("America/New_York"), Ok(true));
        assert!(!later.exists(), "no directory to keep it in");
        std::fs::create_dir_all(later.parent().unwrap()).unwrap();
        assert_eq!(o.set_zone("America/New_York"), Ok(false));
        assert_eq!(std::fs::read_to_string(&later).unwrap(), "America/New_York");

        // nlclient's zone until another comes, as no name.
        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.seed_zone("America/New_York");
        assert_eq!(
            (o.zone().as_deref(), o.has_named_zone(), o.zone_pending()),
            (Some("America/New_York"), false, false)
        );
        assert_eq!(o.set_offset_zone("Etc/GMT+5"), Ok(true));
        o.seed_zone("America/New_York");
        assert_eq!(o.zone().as_deref(), Some("Etc/GMT+5"), "a seed replaces nothing");

        // A kept name the unit has no zone file for is dropped.
        std::fs::write(&store, "No/Such_Zone\n").unwrap();
        let o = Outdoor::default();
        o.use_zoneinfo(&zoneinfo);
        o.keep_zone(&store);
        assert_eq!(o.zone(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn readings_are_kept_until_replaced() {
        let o = Outdoor::default();
        o.set(None, Some(49.5));
        assert!(o.answer().is_none() && o.temperature().is_none(), "an answer without a temperature");
        o.set(Some(-0.5), None);
        o.set(None, None); // nothing new: both stay
        assert_eq!(o.temperature(), Some(-0.5));
        assert_eq!(Value::Object(o.answer().unwrap()), json!({"current": {"temp_c": -0.5, "humidity": 50}}));
    }

    #[test]
    fn known_gives_what_is_known_without_waiting_for_both_readings() {
        let o = Outdoor::default();
        assert!(o.known().is_empty());
        o.set(Some(7.5), None);
        o.set_weather(&HAWeather {
            condition: "rainy".into(),
            hourly: Some(vec![forecast("2026-11-14T15:00:00+00:00", 8.0, None)]),
            ..Default::default()
        });
        assert_eq!(
            Value::Object(o.known()),
            json!({"temp_c": 7.5, "icon": "rain", "condition": "rainy",
            "forecast": {"hourly": [{"hour": 1, "time": 1_794_668_400, "temp_c": 8}]}})
        );
    }
}
