//! A remote thermostat (-remote): a unit that switches no equipment of its
//! own and stands in for another thermostat, which Home Assistant keeps it in
//! step with. nlclient simulates the wiring (its backplate simulator's
//! settings in client.config), so it offers the other thermostat's modes and
//! sends the base no switch commands. On a base it keeps the base's sensors;
//! without one, a display on USB power, the whole base is simulated, its
//! temperature made up unless an external temperature regulates (sensor/).
//!
//! nlclient reads client.config once, as it starts. `prepare` writes the
//! unit's with those settings to CONFIG before that, and nestlocal.init binds
//! it over the unit's own; `keep` restarts nlclient when a base comes or goes,
//! or the other thermostat's equipment turns out to be other. nlclient opens
//! on "The wiring to your equipment has changed" when the terminals differ
//! from those its settings have, so the simulated ones are written there too,
//! and the unit's own kept beside them for when it is no remote any more.
//!
//! What the other thermostat has and does comes as one value, over any
//! protocol (STATUSES). nlclient's patched screen code
//! (platform/common/nlclient/src/remote.h) shows it, from SWITCHES.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::cloud::json::{truthy, Fields};
use crate::cloud::store::Store;
use crate::logf;
use crate::nlclient::{nlsettings, settings_ui};
use crate::sensor::boot_time;
use crate::system::clock::monit_nlclient;
use crate::thermostat::bridge::Bridge;

/// The command, its MQTT topic and its key in the state.
pub const COMMAND: &str = "remote_status";
/// The device bucket's field keeping the other thermostat's equipment.
pub const FIELD: &str = "unfr0zen_remote_equipment";
const STOCK_CONFIG: &str = "/etc/nestlabs/client.config";
const CONFIG: &str = "/var/run/unfr0zen/client.config";
/// "heat cool fan", 0 or 1 each: what nlclient shows running.
const SWITCHES: &str = "remote";
/// How long a status counts: Home Assistant sends it again every 5 minutes.
const EXPIRY: Duration = Duration::from_secs(15 * 60);
const POLL: Duration = Duration::from_secs(5);
/// How many polls in a row must want another config before nlclient restarts:
/// a display being seated on its base reads as on and off it.
const SETTLED: u32 = 3;
/// The least time between two restarts: monit takes 5 within 100 cycles of
/// 5 s for a crashing nlclient, and runs the firmware's recovery.
const RESTART_GAP: Duration = Duration::from_secs(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Equipment {
    Heat,
    Cool,
    HeatCool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Idle,
    Fan,
    Heating,
    Cooling,
}

/// Each status by its name (MQTT) and its number, its place here (Zigbee's
/// attribute, Matter's mode): the equipment, then what it does.
pub const STATUSES: [(&str, Option<(Equipment, Action)>); 11] = [
    ("none", None),
    ("heat idle", Some((Equipment::Heat, Action::Idle))),
    ("heat fan", Some((Equipment::Heat, Action::Fan))),
    ("heat heating", Some((Equipment::Heat, Action::Heating))),
    ("cool idle", Some((Equipment::Cool, Action::Idle))),
    ("cool fan", Some((Equipment::Cool, Action::Fan))),
    ("cool cooling", Some((Equipment::Cool, Action::Cooling))),
    ("heat_cool idle", Some((Equipment::HeatCool, Action::Idle))),
    ("heat_cool fan", Some((Equipment::HeatCool, Action::Fan))),
    ("heat_cool heating", Some((Equipment::HeatCool, Action::Heating))),
    ("heat_cool cooling", Some((Equipment::HeatCool, Action::Cooling))),
];

/// The status a command names.
pub fn parse(arg: &str) -> Result<usize, String> {
    STATUSES.iter().position(|(name, _)| *name == arg).ok_or_else(|| {
        format!("expected one of {}", STATUSES.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", "))
    })
}

impl Equipment {
    /// Its name in the bucket, as the statuses have it.
    fn name(self) -> &'static str {
        match self {
            Equipment::Heat => "heat",
            Equipment::Cool => "cool",
            Equipment::HeatCool => "heat_cool",
        }
    }

    /// The equipment last named; heating and cooling until one is.
    fn stored(dev: &Fields) -> Equipment {
        match dev.get(FIELD).and_then(|v| v.as_str()) {
            Some("heat") => Equipment::Heat,
            Some("cool") => Equipment::Cool,
            _ => Equipment::HeatCool,
        }
    }

    /// client.config's backplatesimulationhvactype: 1H, 1C or 1H1C.
    fn hvac_type(self) -> &'static str {
        match self {
            Equipment::Heat => "15",
            Equipment::Cool => "16",
            Equipment::HeatCool => "1",
        }
    }

    /// The terminals nlclient finds with that wiring simulated, as it keeps
    /// them in its settings.
    fn wiring(self) -> [(&'static str, &'static str); 2] {
        let (wires, pins) = match self {
            Equipment::Heat => ("1,0,1,0,0,0,0,0,0,0,1,0,0", "100011000000000"),
            Equipment::Cool => ("0,1,1,0,0,0,0,0,0,1,0,0,0", "010101000000000"),
            Equipment::HeatCool => ("1,1,1,0,0,0,0,0,1,0,1,0,0", "111011000000000"),
        };
        [(WIRING[0], wires), (WIRING[1], pins)]
    }
}

/// `text`, a client.config, simulating `equipment`, on a base or without one.
fn configure(text: &str, equipment: Equipment, base: bool) -> Result<String, String> {
    let made_up = if base { "0" } else { "1" };
    let mut out = text.to_string();
    for (key, value) in [
        ("backplatesimulationrun", made_up),
        ("backplatesimulatetempandhum", made_up),
        ("backplatesimulationhvactype", equipment.hvac_type()),
    ] {
        let start = format!("<a key=\"{key}\" value=\"");
        let at = out.find(&start).ok_or_else(|| format!("no {key} setting"))? + start.len();
        let end = at + out[at..].find('"').ok_or_else(|| format!("unfinished {key} setting"))?;
        out.replace_range(at..end, value);
    }
    Ok(out)
}

/// Whether the display is on a base: its detect line, active low, read as
/// power::watch does. One that cannot be read counts as on a base, whose
/// sensors nlclient then waits for.
fn on_base() -> bool {
    std::fs::read_to_string(crate::device::current().power.backplate).map_or(true, |text| text.trim() != "0")
}

/// The equipment to simulate, and client.config as it should be now.
/// nlclient's own path has the unit's config, or with it bound the last one
/// written, whose other settings are the unit's too.
fn wanted(store: &Store, serial: &str) -> Result<(Equipment, String), String> {
    let dev = store.get(&format!("device.{serial}")).map(|o| o.value).unwrap_or_default();
    let equipment = Equipment::stored(&dev);
    let text = std::fs::read_to_string(STOCK_CONFIG).map_err(|e| format!("{STOCK_CONFIG}: {e}"))?;
    Ok((equipment, configure(&text, equipment, on_base())?))
}

/// Where the terminals nlclient's settings had before a remote's are kept, a
/// line for each of WIRING, empty for none.
fn kept(settings: &Path) -> PathBuf {
    settings.with_file_name("nestlocal-remote-wiring")
}

const WIRING: [&str; 2] = ["hvac_wires", "hvac_pins"];

/// The base's own hvac_wires on a remote, whose settings have simulated ones.
pub fn own_wires(settings: &Path) -> Option<String> {
    std::fs::read_to_string(kept(settings)).ok()?.lines().next().map(str::to_owned)
}

/// Gives nlclient's settings their own terminals back, on a unit that is no
/// remote any more. Only with nlclient stopped, as it would save over them.
pub fn withdraw(settings: &Path) -> std::io::Result<()> {
    let Ok(own) = std::fs::read_to_string(kept(settings)) else { return Ok(()) };
    let mut b = std::fs::read(settings)?;
    for (key, value) in WIRING.into_iter().zip(own.lines()) {
        b = if value.is_empty() { nlsettings::remove(&b, key) } else { nlsettings::set(&b, key, value)? };
    }
    nlsettings::write(settings, &b)?;
    std::fs::remove_file(kept(settings))
}

/// nlclient's config, in place, as nestlocal.init binds this very file, and
/// the terminals in its settings. Only while nlclient does not run: it writes
/// its settings back as it stops.
fn write(equipment: Equipment, text: &str, settings: &Path) -> Result<(), String> {
    std::fs::create_dir_all(settings_ui::DIR)
        .and_then(|()| std::fs::write(CONFIG, text))
        .map_err(|e| format!("{CONFIG}: {e}"))?;
    wire(equipment, settings).map_err(|e| format!("{}: {e}", settings.display()))
}

fn wire(equipment: Equipment, settings: &Path) -> std::io::Result<()> {
    let before = std::fs::read(settings)?;
    if !kept(settings).exists() {
        let own = WIRING.map(|key| String::from_utf8_lossy(nlsettings::value(&before, key).unwrap_or_default()) + "\n");
        crate::system::durable::replace(&kept(settings), own.concat().as_bytes(), 0o600)?;
    }
    let mut b = before.clone();
    for (key, value) in equipment.wiring() {
        b = nlsettings::set(&b, key, value)?;
    }
    if b != before {
        nlsettings::write(settings, &b)?;
    }
    Ok(())
}

/// Whether nlclient is known not to run.
pub fn stopped() -> bool {
    let running = std::process::Command::new("pidof").arg("nlclient").output();
    running.is_ok_and(|pid| pid.status.code() == Some(1))
}

/// Stops nlclient, writes its files and starts it again.
async fn rewire(equipment: Equipment, text: &str, settings: &Path) -> Result<(), String> {
    if !monit_nlclient("stop").await {
        return Err("monit did not stop nlclient".into());
    }
    let mut written = Err("nlclient did not stop".into());
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if stopped() {
            written = write(equipment, text, settings);
            break;
        }
    }
    if !monit_nlclient("start").await {
        return Err("monit did not start nlclient".into());
    }
    written
}

fn show(action: Action) {
    let on = |state: Action| u8::from(action == state);
    // Cooling runs the fan too, as a conventional system does.
    let fan = u8::from(matches!(action, Action::Fan | Action::Cooling));
    let line = format!("{} {} {fan}\n", on(Action::Heating), on(Action::Cooling));
    if let Err(e) = settings_ui::publish(SWITCHES, line.as_bytes()) {
        logf!("remote thermostat: {e}");
    }
}

/// Before nlclient starts: its config, and its switches off until the first
/// status. With nlclient running (nestlocal restarted alone) `keep` changes
/// its config, as nlclient would not read it.
pub fn prepare(store: &Store, serial: &str, settings: &Path) {
    if stopped() {
        if let Err(e) = wanted(store, serial).and_then(|(equipment, text)| write(equipment, &text, settings)) {
            logf!("remote thermostat: {e}");
        }
    }
    show(Action::Idle);
}

type Watcher = Box<dyn Fn() + Send + Sync>;

/// The other thermostat's status as last sent, and who is told when it changes.
#[derive(Default)]
pub struct Remote {
    /// Its number, and when it came since boot, counting sleep.
    status: Mutex<Option<(usize, Duration)>>,
    watchers: Mutex<Vec<Watcher>>,
}

impl Remote {
    /// Calls f whenever the status changes.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        self.watchers.lock().unwrap().push(Box::new(f));
    }

    fn changed(&self) {
        for w in self.watchers.lock().unwrap().iter() {
            w();
        }
    }

    /// The status in force, by its number; 0 for none.
    pub fn status(&self) -> usize {
        self.status
            .lock()
            .unwrap()
            .filter(|(_, at)| boot_time().saturating_sub(*at) < EXPIRY)
            .map_or(0, |(status, _)| status)
    }

    /// Takes a status: nlclient shows it, and the equipment it names, if it
    /// is other than `dev` has, is the change to the device bucket.
    pub fn set(&self, status: usize, dev: &Fields) -> Option<Fields> {
        let before = self.status();
        let (equipment, action) = STATUSES[status].1.unzip();
        {
            // Shown under the lock, as `expire` does: the file is the last one's.
            let mut now = self.status.lock().unwrap();
            *now = Some((status, boot_time()));
            show(action.unwrap_or(Action::Idle));
        }
        if status != before {
            self.changed();
        }
        let equipment = equipment.filter(|e| dev.get(FIELD).and_then(|v| v.as_str()) != Some(e.name()))?;
        Some(crate::fields! {FIELD => equipment.name()})
    }

    /// Forgets a status Home Assistant stopped sending. Whether it did now.
    fn expire(&self) -> bool {
        let mut now = self.status.lock().unwrap();
        let expired = now.take_if(|(_, at)| boot_time().saturating_sub(*at) >= EXPIRY).is_some();
        if expired {
            show(Action::Idle);
        }
        expired
    }
}

/// Turns Auto-Schedule and Home/Away Assist off where they are on.
fn turn_off_own(bridge: &Bridge) {
    let device = bridge.store.get(&format!("device.{}", bridge.serial)).map(|o| o.value).unwrap_or_default();
    for setting in ["learning_mode", "auto_away_enable"] {
        if truthy(device.get(setting)) {
            let _ = bridge.apply("remote thermostat", setting, "OFF");
        }
    }
}

/// Expires the status, and restarts nlclient when its wiring should be other
/// than it read; never while an update installs, which keeps it stopped.
/// Keeps off what would have the unit change its own targets.
pub async fn keep(bridge: Arc<Bridge>, remote: Arc<Remote>, settings: PathBuf) {
    let mut differs = 0;
    let mut restarted: Option<Instant> = None;
    // The last rewiring did not finish: nlclient may be stopped, or read another config.
    let mut unfinished = false;
    loop {
        tokio::time::sleep(POLL).await;
        turn_off_own(&bridge);
        if remote.expire() {
            logf!("remote thermostat: no status for {} minutes: shown idle", EXPIRY.as_secs() / 60);
            remote.changed();
        }
        let Ok((equipment, text)) = wanted(&bridge.store, &bridge.serial) else { continue };
        let same = !unfinished && std::fs::read_to_string(CONFIG).is_ok_and(|now| now == text);
        differs = if same { 0 } else { differs + 1 };
        if differs < SETTLED
            || restarted.is_some_and(|at| at.elapsed() < RESTART_GAP)
            || bridge.updates().is_some_and(|u| !u.hold())
        {
            continue;
        }
        differs = 0;
        restarted = Some(Instant::now());
        logf!("remote thermostat: other wiring to simulate: restarting nlclient");
        let rewired = rewire(equipment, &text, &settings).await;
        unfinished = rewired.is_err();
        if let Err(e) = rewired {
            logf!("remote thermostat: {e}");
        }
        if let Some(updates) = bridge.updates() {
            updates.let_go();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOCK: &str = r#"<a key="backplatesimulationrun" value="0"/>
<a key="backplatesimulatetempandhum" value="0"/>
<a key="backplatesimulationhvactype" value="-1"/>
<a key="cloudregisterurl" value="https://127.0.0.1/entry"/>"#;

    fn values(text: &str) -> Vec<&str> {
        text.lines().map(|l| l.split("value=\"").nth(1).unwrap().split('"').next().unwrap()).collect()
    }

    #[test]
    fn a_base_keeps_its_sensors_and_none_is_simulated_whole() {
        let on = configure(STOCK, Equipment::HeatCool, true).unwrap();
        assert_eq!(values(&on), ["0", "0", "1", "https://127.0.0.1/entry"]);
        // From the last config written, as from the unit's own.
        let off = configure(&on, Equipment::Heat, false).unwrap();
        assert_eq!(values(&off), ["1", "1", "15", "https://127.0.0.1/entry"]);
        assert_eq!(configure(&off, Equipment::HeatCool, true).unwrap(), on);
        assert!(configure("<a key=\"backplatesimulationrun\" value=\"0\"/>", Equipment::Cool, true).is_err());
    }

    #[test]
    fn auto_schedule_and_home_away_assist_stay_off_whenever_the_unit_reports_them_on() {
        let b = crate::thermostat::bridge::tests::test_bridge();
        for on in [false, true, true] {
            let reported = crate::fields! {"learning_mode" => on, "auto_away_enable" => on};
            b.store.merge("device.S", &reported, 0, 0, true);
            turn_off_own(&b);
            let dev = b.store.get("device.S").unwrap().value;
            assert!(!truthy(dev.get("learning_mode")) && !truthy(dev.get("auto_away_enable")), "{dev:?}");
        }
    }

    #[test]
    fn the_simulated_terminals_are_the_ones_nlclient_last_saw() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.config");
        assert!(wire(Equipment::Heat, &path).is_err(), "no settings yet");
        std::fs::write(&path, "<settings>\n  <s key=\"hvac_pins\" value=\"0\"/>\n</settings>\n").unwrap();
        for equipment in [Equipment::Heat, Equipment::Cool, Equipment::HeatCool] {
            wire(equipment, &path).unwrap();
            let b = std::fs::read(&path).unwrap();
            for (key, value) in equipment.wiring() {
                assert_eq!(nlsettings::value(&b, key), Some(value.as_bytes()));
            }
        }
    }

    #[test]
    fn the_units_own_terminals_are_kept_and_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.config");
        let stock = "<settings>\n  <s key=\"hvac_wires\" value=\"1,0,0,0,0,0,0,0,0,0,1,0,0\"/>\n</settings>\n";
        std::fs::write(&path, stock).unwrap();
        assert_eq!(own_wires(&path), None);
        withdraw(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), stock, "never a remote");
        for equipment in [Equipment::HeatCool, Equipment::Cool] {
            wire(equipment, &path).unwrap();
            assert_eq!(own_wires(&path).as_deref(), Some("1,0,0,0,0,0,0,0,0,0,1,0,0"));
        }
        withdraw(&path).unwrap();
        let b = std::fs::read(&path).unwrap();
        assert_eq!(nlsettings::value(&b, "hvac_wires"), Some(b"1,0,0,0,0,0,0,0,0,0,1,0,0".as_slice()));
        assert_eq!(nlsettings::value(&b, "hvac_pins"), None);
        assert_eq!(own_wires(&path), None);
    }

    #[test]
    fn a_status_expires_and_one_that_came_since_does_not() {
        let remote = Remote::default();
        remote.set(1, &Fields::new());
        assert!(!remote.expire());
        *remote.status.lock().unwrap() = Some((1, Duration::ZERO));
        assert_eq!(remote.status(), if boot_time() < EXPIRY { 1 } else { 0 });
        assert_eq!(remote.expire(), boot_time() >= EXPIRY);
    }

    #[test]
    fn a_status_is_its_equipment_and_action_by_name_and_number() {
        for (number, (name, status)) in STATUSES.iter().enumerate() {
            assert_eq!(parse(name), Ok(number));
            let Some((equipment, _)) = status else { continue };
            assert_eq!(name.split(' ').next(), Some(equipment.name()));
            assert_eq!(Equipment::stored(&crate::fields! {FIELD => equipment.name()}), *equipment);
        }
        assert!(parse("heat cooling").is_err());
        assert_eq!(Equipment::stored(&Fields::new()), Equipment::HeatCool);
    }

    #[test]
    fn only_other_equipment_changes_the_bucket() {
        let remote = Remote::default();
        assert_eq!(remote.status(), 0);
        let heating = parse("heat heating").unwrap();
        let change = remote.set(heating, &Fields::new()).unwrap();
        assert_eq!(change, crate::fields! {FIELD => "heat"});
        assert_eq!(remote.status(), heating);
        assert_eq!(remote.set(parse("heat idle").unwrap(), &change), None);
        assert_eq!(remote.set(0, &change), None, "none keeps the equipment");
    }
}
