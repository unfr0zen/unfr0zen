//! Keeps Wi-Fi off on a unit that only Zigbee or Thread reaches, where it costs
//! battery for nothing: most of all with no network in reach, as nlclient then
//! keeps the unit awake to look for one. It comes on for what needs it (`need`),
//! and once a day for the time when no coordinator gives it.
//!
//! connman switches it, as it does for nlclient, which turns it on as it
//! starts and as its Network screen opens: it then stays on for GRACE.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use zbus::{OwnedVariant, Variant};

use crate::logf;
use crate::matter::timer::since_boot;
use crate::nlclient::nlsettings::value;
use crate::nlclient::settings_ui;
use crate::system::clock;

const CONNMAN: &str = "net.connman";
const TECHNOLOGY: &str = "net.connman.Technology";
const WIFI: &str = "/net/connman/technology/wifi";
/// Where connman keeps the networks it knows, a folder for each.
const NETWORKS: &str = "/var/lib/connman";
/// connman gives up on a change after 10 s.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long Wi-Fi stays on after nestlocal's start and after nlclient turned
/// it on (time to join a network), and how long a network the unit is reached
/// over may be gone.
const GRACE: Duration = Duration::from_secs(600);
/// How long joining the network and hearing the time may take.
pub const JOIN: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);
/// How often to look, in time awake. connman is still at work for as long
/// after it answers.
const STEP: Duration = Duration::from_secs(5);

static NEEDS: AtomicUsize = AtomicUsize::new(0);
static USABLE: AtomicBool = AtomicBool::new(true);
static CHANGED: Notify = Notify::const_new();

/// Keeps Wi-Fi on, and the unit awake, while it lives.
pub struct Need(());

pub fn need() -> Need {
    NEEDS.fetch_add(1, Ordering::SeqCst);
    CHANGED.notify_one();
    Need(())
}

impl Drop for Need {
    fn drop(&mut self) {
        NEEDS.fetch_sub(1, Ordering::SeqCst);
        CHANGED.notify_one();
    }
}

pub fn needed() -> bool {
    NEEDS.load(Ordering::SeqCst) > 0
}

/// Whether it may come on and then has a network to join, when last seen.
pub fn usable() -> bool {
    USABLE.load(Ordering::SeqCst)
}

/// Wi-Fi as connman has it, and what bears on it.
#[derive(Clone, Copy, Default)]
struct State {
    /// Not off by nlclient's own choice (the user's, or a low battery).
    enabled: bool,
    on: bool,
    connected: bool,
    /// connman knows a network to join.
    saved: bool,
    /// By more than the daily look, or by a Matter exchange that may be under way there.
    needed: bool,
    /// The thermostat went through its setup screens.
    set_up: bool,
    /// The screen is lit: someone may be in the Network settings.
    lit: bool,
    /// The unit is reached over it, whose network is looked for this often once gone.
    reached: Option<Duration>,
    /// When the time last came, since boot.
    told: Duration,
}

/// Times are since boot.
struct Keeper {
    /// Until when Wi-Fi stays on, needed or not.
    until: Duration,
    /// Off, by nestlocal or by nlclient: only nlclient turns it on then.
    off: bool,
    /// The last look for a network, and its need while it goes on.
    looked: Duration,
    look: Option<Need>,
    /// The unit was reached over it when last seen.
    reached: bool,
}

impl Keeper {
    fn new(now: Duration) -> Keeper {
        Keeper { until: now + GRACE, off: false, looked: now, look: None, reached: false }
    }

    /// What to turn Wi-Fi to, if it is not so already. No state: it could not
    /// be told.
    fn next(&mut self, now: Duration, state: Option<State>) -> Option<bool> {
        let Some(state) = state.filter(|state| state.enabled) else {
            self.look = None;
            self.off |= state.is_some();
            return None;
        };
        if (state.on && self.off) || !state.set_up || (state.reached.is_some() && state.connected) {
            self.until = now + GRACE;
        }
        let due = |often: Duration| now >= self.looked + often;
        // The first time as soon as the unit is reached over it.
        let absent = !state.connected && state.reached.is_some_and(|often| due(often) || !self.reached);
        let untold = due(DAY) && now >= state.told + DAY;
        self.reached = state.reached.is_some();
        if self.look.is_some() {
            if state.told > self.looked || now >= self.looked + JOIN {
                self.look = None;
            }
        } else if state.saved && (absent || untold) {
            self.looked = now;
            self.look = Some(need());
        }
        // As long again at most: the display may be set to stay lit.
        let until = if state.on && state.lit { self.until + GRACE } else { self.until };
        let wanted = state.needed || self.look.is_some() || now < until;
        self.off = !wanted;
        (wanted != state.on).then_some(wanted)
    }
}

/// Turns Wi-Fi off and on, for good. `settings` is nlclient's settings file.
pub async fn keep(settings: PathBuf) {
    let Ok(bus) = zbus::Connection::system().await else {
        return;
    };
    let mut keeper = Keeper::new(since_boot());
    loop {
        let state = state(&bus, &settings, keeper.look.is_some()).await;
        if let Some(state) = &state {
            USABLE.store(state.enabled && state.saved, Ordering::SeqCst);
        }
        if let Some(on) = keeper.next(since_boot(), state) {
            let _awake = need();
            let to = if on { "on" } else { "off: nothing needs it" };
            match turn(&bus, on).await {
                Ok(()) => logf!("wifi: {to}"),
                Err(e) => logf!("wifi: {to}: {e}"),
            }
            tokio::time::sleep(STEP).await;
        }
        let _ = tokio::time::timeout(STEP, CHANGED.notified()).await;
    }
}

/// None if it cannot be told.
async fn state(bus: &zbus::Connection, settings: &Path, looking: bool) -> Option<State> {
    let nlclient = std::fs::read(settings).ok()?;
    if !matches!(value(&nlclient, "wifi_state"), None | Some(b"wifi_enabled")) {
        return Some(State::default());
    }
    let call = bus.call_method(Some(CONNMAN), WIFI, Some(TECHNOLOGY), "GetProperties", &());
    let reply = tokio::time::timeout(CALL_TIMEOUT, call).await.ok()?.ok()?;
    let properties: HashMap<String, OwnedVariant> = reply.body().deserialize().ok()?;
    let is = |name: &str| bool::try_from(properties.get(name)?.clone()).ok();
    let connected = is("Connected")?;
    // Matter's controllers have no other way to the unit while it is not on Thread.
    let reached = crate::matter::off_thread().then_some(HOUR).or_else(|| ssh().then_some(DAY));
    Some(State {
        enabled: true,
        on: is("Powered")?,
        connected,
        saved: saved(Path::new(NETWORKS)),
        needed: NEEDS.load(Ordering::SeqCst) > usize::from(looking) || connected && crate::matter::exchange_open(),
        set_up: value(&nlclient, "startup_sequence_completed") == Some(b"1"),
        lit: lit(Path::new("/sys/class/backlight")),
        reached,
        told: clock::told(),
    })
}

async fn turn(bus: &zbus::Connection, on: bool) -> Result<(), String> {
    // The library preloaded into nlclient (localcloud.c) then leaves it off.
    let sign = Path::new(settings_ui::DIR).join("wifi.off");
    let _ = if on { std::fs::remove_file(sign) } else { std::fs::write(sign, b"") };
    let powered = ("Powered", Variant::from(on));
    let call = bus.call_method(Some(CONNMAN), WIFI, Some(TECHNOLOGY), "SetProperty", &powered);
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(reply) => reply.map(drop).map_err(|e| e.to_string()),
        Err(_) => Err("connman did not answer".into()),
    }
}

/// Whether connman joins a Wi-Fi network of those in `networks` by itself.
fn saved(networks: &Path) -> bool {
    std::fs::read_dir(networks).into_iter().flatten().flatten().any(|network| {
        network.file_name().as_encoded_bytes().starts_with(b"wifi_")
            && std::fs::read_to_string(network.path().join("settings"))
                .is_ok_and(|settings| settings.lines().any(|line| line == "Favorite=true"))
    })
}

fn lit(backlights: &Path) -> bool {
    std::fs::read_dir(backlights)
        .into_iter()
        .flatten()
        .flatten()
        .any(|light| std::fs::read(light.path().join("brightness")).is_ok_and(|level| level != b"0\n"))
}

/// Whether the unit has an SSH server, which keeps Wi-Fi on.
pub fn ssh() -> bool {
    let listens = |table| std::fs::read_to_string(table).is_ok_and(|table| ssh_listens(&table));
    ["/proc/net/tcp", "/proc/net/tcp6"].into_iter().any(listens)
}

/// Whether an SSH server listens, in /proc/net/tcp's or tcp6's text.
fn ssh_listens(table: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next().is_some_and(|local| local.ends_with(":0016")) && fields.nth(1) == Some("0A")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: Duration = Duration::from_secs(30);
    const ON: State = State {
        enabled: true,
        on: true,
        connected: true,
        saved: true,
        needed: false,
        set_up: true,
        lit: false,
        reached: None,
        told: Duration::from_secs(40),
    };
    const OFF: State = State { on: false, connected: false, ..ON };

    fn after(seconds: u64) -> Duration {
        START + Duration::from_secs(seconds)
    }

    /// Wi-Fi turned off after the grace, at after(600).
    fn off() -> Keeper {
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(599), Some(ON)), None);
        assert_eq!(keeper.next(after(600), Some(ON)), Some(false));
        assert_eq!(keeper.next(after(605), Some(OFF)), None);
        keeper
    }

    #[test]
    fn wifi_goes_off_and_comes_on_while_something_needs_it() {
        let mut keeper = off();
        assert_eq!(keeper.next(after(3000), Some(State { needed: true, ..OFF })), Some(true));
        assert_eq!(keeper.next(after(3010), Some(State { needed: true, ..ON })), None);
        assert_eq!(keeper.next(after(3020), Some(ON)), Some(false), "no grace: it came on for that alone");
    }

    #[test]
    fn a_wifi_that_nlclient_turned_on_is_left_on_to_join_a_network() {
        let mut keeper = off();
        let on = State { connected: false, ..ON };
        assert_eq!(keeper.next(after(3000), Some(on)), None);
        assert_eq!(keeper.next(after(3599), Some(on)), None);
        assert_eq!(keeper.next(after(3600), Some(ON)), Some(false));
    }

    #[test]
    fn a_wifi_that_nlclient_had_off_itself_is_left_on_once_it_is_on_again() {
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(300), Some(State::default())), None);
        assert_eq!(keeper.next(after(5000), Some(State::default())), None);
        assert_eq!(keeper.next(after(5005), Some(ON)), None);
        assert_eq!(keeper.next(after(5605), Some(ON)), Some(false));
    }

    #[test]
    fn a_state_that_cannot_be_told_gives_wifi_no_more_time() {
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(595), None), None);
        assert_eq!(keeper.next(after(599), Some(ON)), None);
        assert_eq!(keeper.next(after(600), Some(ON)), Some(false));
    }

    #[test]
    fn a_lit_screen_leaves_wifi_as_it_is() {
        let lit = |state| Some(State { lit: true, ..state });
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(900), lit(ON)), None);
        assert_eq!(keeper.next(after(905), Some(ON)), Some(false));
        assert_eq!(keeper.next(after(910), lit(OFF)), None);
        // One that is always lit.
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(1199), lit(ON)), None);
        assert_eq!(keeper.next(after(1200), lit(ON)), Some(false));
        assert_eq!(keeper.next(after(1205), lit(OFF)), None);
    }

    #[test]
    fn wifi_stays_on_through_the_setup_screens() {
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(5000), Some(State { set_up: false, ..ON })), None);
        assert_eq!(keeper.next(after(5599), Some(ON)), None);
        assert_eq!(keeper.next(after(5600), Some(ON)), Some(false));
    }

    #[test]
    fn a_day_without_the_time_has_wifi_on_until_it_comes() {
        let day = DAY.as_secs();
        let mut keeper = off();
        assert_eq!(keeper.next(after(day - 1), Some(OFF)), None);
        assert_eq!(keeper.next(after(day + 10), Some(OFF)), Some(true));
        assert_eq!(keeper.next(after(day + 15), Some(State { connected: false, ..ON })), None);
        assert_eq!(keeper.next(after(day + 20), Some(State { told: after(day + 18), ..ON })), Some(false));
        // Given up after a minute, until the next day.
        assert_eq!(keeper.next(after(2 * day + 20), Some(State { told: after(day + 18), ..OFF })), Some(true));
        assert_eq!(keeper.next(after(2 * day + 80), Some(State { told: after(day + 18), ..ON })), Some(false));
        assert_eq!(keeper.next(after(3 * day), Some(State { told: after(day + 18), ..OFF })), None);
        // The coordinator gives it.
        assert_eq!(keeper.next(after(4 * day), Some(State { told: after(4 * day - 3600), ..OFF })), None);
    }

    #[test]
    fn a_saved_network_out_of_reach_is_looked_for_once_a_day() {
        for (saved, looks) in [(true, Some(true)), (false, None)] {
            let mut keeper = Keeper::new(START);
            let away = State { connected: false, saved, ..ON };
            assert_eq!(keeper.next(after(600), Some(away)), Some(false));
            assert_eq!(keeper.next(after(DAY.as_secs() + 10), Some(State { on: false, ..away })), looks);
        }
    }

    #[test]
    fn a_network_that_connman_joins_by_itself_is_a_saved_one() {
        let dir = std::env::temp_dir().join(format!("nestlocal-networks-{}", std::process::id()));
        let network = dir.join("wifi_020000000001_4e_managed_psk");
        std::fs::create_dir_all(&network).unwrap();
        std::fs::write(dir.join("settings"), "[WiFi]\nEnable=true\n").unwrap();
        assert!(!saved(&dir));
        std::fs::write(network.join("settings"), "[wifi]\nFavorite=false\n").unwrap();
        assert!(!saved(&dir));
        std::fs::write(network.join("settings"), "[wifi]\nFavorite=true\nAutoConnect=true\n").unwrap();
        assert!(saved(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!saved(&dir));
    }

    #[test]
    fn a_unit_reached_over_wifi_keeps_it_on_while_the_network_is_there() {
        let reached = State { reached: Some(DAY), ..ON };
        let gone = State { connected: false, ..reached };
        let mut keeper = Keeper::new(START);
        assert_eq!(keeper.next(after(5000), Some(reached)), None);
        assert_eq!(keeper.next(after(5599), Some(gone)), None);
        assert_eq!(keeper.next(after(5600), Some(gone)), Some(false));
        // Back the next day.
        let later = 5600 + DAY.as_secs();
        assert_eq!(keeper.next(after(later), Some(State { reached: Some(DAY), ..OFF })), Some(true));
        assert_eq!(keeper.next(after(later + 10), Some(reached)), None);
        assert_eq!(keeper.next(after(later + 300), Some(reached)), None);
    }

    #[test]
    fn a_unit_no_longer_reached_over_thread_has_wifi_on_at_once() {
        let mut keeper = off();
        let reached = |state| Some(State { reached: Some(HOUR), ..state });
        assert_eq!(keeper.next(after(3000), reached(OFF)), Some(true));
        // No network in reach: again every hour.
        assert_eq!(keeper.next(after(3059), reached(State { connected: false, ..ON })), None);
        assert_eq!(keeper.next(after(3060), reached(State { connected: false, ..ON })), Some(false));
        assert_eq!(keeper.next(after(6599), reached(OFF)), None);
        assert_eq!(keeper.next(after(6600), reached(OFF)), Some(true));
        assert_eq!(keeper.next(after(6660), reached(State { connected: false, ..ON })), Some(false));
        // Back on Thread, and off it again.
        assert_eq!(keeper.next(after(7000), Some(OFF)), None);
        assert_eq!(keeper.next(after(8000), reached(OFF)), Some(true));
        assert_eq!(keeper.next(after(9000), reached(ON)), None);
        assert_eq!(keeper.next(after(9599), Some(ON)), None);
        assert_eq!(keeper.next(after(9600), Some(ON)), Some(false));
    }

    #[test]
    fn an_ssh_server_is_a_listener_on_port_22() {
        let table = |state: &str, port: &str| {
            format!(
                "  sl  local_address rem_address   st tx_queue\n   0: 00000000:{port} 00000000:0000 {state} 00000000\n"
            )
        };
        assert!(ssh_listens(&table("0A", "0016")));
        assert!(!ssh_listens(&table("01", "0016")), "a connection");
        assert!(!ssh_listens(&table("0A", "01BB")));
        assert!(!ssh_listens(""));
    }
}
