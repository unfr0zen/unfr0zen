//! nestlocal stands in for Nest's service on the thermostat itself and
//! bridges it to home automation over MQTT, Matter and Zigbee.

// matter/'s handler chain is a deeply nested type.
#![recursion_limit = "512"]

mod cloud;
mod flags;
mod matter;
mod mobile;
mod mqtt;
mod nlclient;
mod sensor;
mod system;
mod thermostat;
mod units;
mod update;
mod zigbee;

use nestlocal::device;

use cloud::{liveness, store, structure, weather};
use nlclient::{band, brightness, calibration, doom, eventlog, screen, settings_ui, settle, theme};
use system::{clock, entropy, logger, network, power, wake, wifi};
use thermostat::{bridge, heatlink, motion, naming, remote};
use update::scratch;

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// What nestlocal.init waits for before it starts nlclient: the BLE chip's
/// stand-in is in place, where one is needed.
const NLCLIENT_MAY_START: &str = "nlclient-may-start";

/// Whether nestlocal holds the gen 3's BLE chip, nlclient talking to its
/// stand-in: for the external thermometer, and for Matter's pairing to borrow.
fn holds_da14580(config: &flags::Config) -> bool {
    config.external_temperature || config.matter
}

/// rustls's cryptography: ring, for the server and the broker alike.
/// rustls deprecates its ring provider for lacking post-quantum key
/// exchange, which it offers with aws-lc-rs alone.
#[allow(deprecated)]
pub fn crypto() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

pub fn install_crypto() {
    let _ = Arc::unwrap_or_clone(crypto()).install_default();
}

/// The hostname, which the unit sets to its serial.
fn hostname() -> std::io::Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into buf.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// The processes running `name`.
pub fn pids(name: &str) -> Vec<i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
            let comm = std::fs::read_to_string(entry.path().join("comm")).ok()?;
            (comm.trim_end() == name).then_some(pid)
        })
        .collect()
}

fn server_tls(cert: &str, key: &str) -> Result<Arc<rustls::ServerConfig>, String> {
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("{cert}: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("{cert}: {e}"))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{key}: {e}"))?;
    let config = rustls::ServerConfig::builder_with_provider(crate::crypto())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("{cert}: {e}"))?;
    Ok(Arc::new(config))
}

/// Ends nestlocal on a panic on any thread, logged, for monit to start it
/// again: otherwise a Zigbee or Matter thread gone leaves it running without it.
fn exit_on_panic() {
    std::panic::set_hook(Box::new(|info| {
        logf!("nestlocal: thread {}: {info}", std::thread::current().name().unwrap_or("unnamed"));
        std::process::exit(101);
    }));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "simulator")]
    if args.first().is_some_and(|arg| arg == "--simulate") {
        install_crypto();
        if let Err(e) = mobile::simulator::run(&args[1..]) {
            eprintln!("simulator: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.first().is_some_and(|arg| arg == "--validate-theme") {
        std::process::exit(if args.len() == 2 {
            nlclient::theme_install::validate_child(std::path::Path::new(&args[1]))
        } else {
            1
        });
    }
    let mut config = match flags::parse(&args) {
        Ok(c) => c,
        Err(None) => {
            eprint!("{}", flags::usage());
            std::process::exit(0);
        }
        Err(Some(e)) => {
            eprint!("{e}\n{}", flags::usage());
            std::process::exit(2);
        }
    };
    if config.syslog {
        #[cfg(unix)]
        if let Err(e) = logger::to_syslog() {
            fatal!("{e}");
        }
        if !config.log_file.is_empty() {
            if let Err(e) = logger::to_file(&config.log_file) {
                logf!("{}: {e}", config.log_file);
            }
        }
    }
    exit_on_panic();
    if config.serial.is_empty() {
        config.serial = hostname().unwrap_or_else(|e| fatal!("{e}"));
    }
    if config.prepare_settings {
        prepare_settings(&config);
        return;
    }
    // An init script older than the binary passes this alone, and none of
    // the options: the rest of prepare_settings would take them as off.
    if !config.seed_structure.is_empty() {
        match structure::seed_structure_id(&config.seed_structure, &config.serial) {
            Ok(true) => logf!("nestlocal: seeded structure_id in {}", config.seed_structure),
            Ok(false) => {}
            Err(e) => fatal!("{e}"),
        }
        return;
    }
    // Without Matter, nlsleepd's library must not set its patterns.
    if !config.matter {
        let _ = std::fs::remove_file(matter::wake_patterns::LIST);
    }

    #[cfg(target_os = "linux")]
    if let (true, Some(ble)) = (holds_da14580(&config), device::current().da14580()) {
        if let Err(e) = sensor::port::start_holder(ble.uart) {
            logf!("BLE stand-in: {e}");
        }
    }
    #[cfg(target_os = "linux")]
    if let (true, Some(device::Ble::Hci(hci))) = (config.external_temperature, &device::current().ble) {
        if let Err(e) = sensor::port::start_holder(hci.uart) {
            logf!("external temperature: the stand-in controller's PTY: {e}");
        }
    }
    entropy::seed();
    install_crypto();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap_or_else(|e| fatal!("{e}"));
    runtime.block_on(run(config));
}

/// Physical sensors nlclient can hear with the configured Bluetooth owner.
fn paired_slots(config: &flags::Config, ble: Option<&device::Ble>) -> Option<usize> {
    if matches!(ble?, device::Ble::Hci(_)) {
        return Some(6 - usize::from(config.external_temperature));
    }
    if !holds_da14580(config) {
        return Some(6);
    }
    // nestlocal relays the gen 3's chip to nlclient for its paired sensors,
    // with nlclient's own BLE on, as setup leaves it.
    #[cfg(target_os = "linux")]
    if sensor::port::stock_ble_off().unwrap_or(false) {
        return Some(0);
    }
    Some(6 - usize::from(config.external_temperature))
}

/// nlclient's settings file, as it should be when nlclient starts.
fn prepare_settings(config: &flags::Config) {
    let path = &config.settings;
    match structure::seed_structure_id(path, &config.serial) {
        Ok(true) => logf!("nestlocal: seeded structure_id in {path}"),
        Ok(false) => {}
        Err(e) => fatal!("{e}"),
    }
    if config.remote {
        remote::prepare(&store::Store::new(&config.state), &config.serial, path.as_ref());
    } else if remote::stopped() {
        if let Err(e) = remote::withdraw(path.as_ref()) {
            logf!("remote thermostat: {e}");
        }
    }
    let identity = std::path::Path::new(&config.external_temperature_store);
    let slots = paired_slots(config, device::current().ble.as_ref());
    let where_id = if slots.is_some() || config.external_temperature {
        let store = store::Store::new(&config.state);
        let settings = device::current().omap().then_some(std::path::Path::new(path));
        sensor::where_id(&store, &config.serial, settings)
    } else {
        None
    };
    if let Some(slots) = slots {
        if let Err(e) = sensor::paired::prepare(config, slots, where_id.as_deref()) {
            logf!("paired sensors: {e}");
        }
    }
    if !config.external_temperature {
        if let Err(e) = sensor::forget_settings(identity, std::path::Path::new(path)) {
            logf!("external temperature: {e}");
        }
    } else if device::current().ble.is_some() || device::current().omap() {
        if let Err(e) =
            sensor::prepare_settings(identity, std::path::Path::new(path), &config.serial, where_id.as_deref())
        {
            logf!("external temperature: {e}");
        }
    }
}

/// The stand-in sensor over gen 3 BLE, the gen E's Bluetooth controller or the gen 1's and gen 2's loopback RCS input, or gone
/// from a unit that no longer has the option.
fn start_sensor(config: &flags::Config, store: &Arc<store::Store>) -> Option<Arc<sensor::Sensor>> {
    let identity = std::path::Path::new(&config.external_temperature_store);
    if !config.external_temperature {
        sensor::withdraw(identity, store, &config.serial);
        return None;
    }
    let device = device::current();
    if device.ble.is_none() && !device.omap() {
        logf!("external temperature: this unit has no supported sensor transport");
        return None;
    }
    let sensor = sensor::Sensor::open(
        identity,
        &config.serial,
        std::path::Path::new(&config.settings),
        config.external_temperature_timeout,
    );
    let sensor = match sensor {
        Ok(sensor) => sensor,
        Err(e) => {
            logf!("external temperature: {e}");
            return None;
        }
    };
    let omap = device.omap();
    let where_id = sensor::where_id(store, &config.serial, omap.then_some(std::path::Path::new(&config.settings)));
    sensor::ensure_buckets(store, &config.serial, &sensor.bucket, where_id.as_deref());
    if omap {
        // Its Sensors view lists the sensor under the room, so it follows a move.
        sensor::keep_location(store, &config.serial, &sensor.bucket);
    } else {
        sensor::keep_selected(store, &config.serial, Some(&sensor));
    }
    let (known, shared) = (store.clone(), format!("shared.{}", config.serial));
    sensor.introduce_with(move || known.get(&shared)?.value.get("current_temperature")?.as_f64());
    #[cfg(target_os = "linux")]
    {
        let result = match &device.ble {
            // run() starts it, with or without the sensor.
            Some(device::Ble::Da14580(_)) => Ok(()),
            Some(device::Ble::Hci(hci)) => sensor::hci::start(sensor.clone(), hci),
            None => sensor::socket::start(sensor.clone(), store.clone(), config.serial.clone()),
        };
        if let Err(e) = result {
            logf!("external temperature: {e}");
            return None;
        }
    }
    Some(sensor)
}

async fn run(config: flags::Config) {
    wake::mark_start();
    logf!("nestlocal: on a {}", device::current().name);
    let store = store::Store::new(&config.state);
    structure::ensure_structure(&store, &config.serial);
    tokio::spawn(store.clone().save_changes());
    let first_start = store.get(&format!("rcs_settings.{}", config.serial)).is_none();
    let paired_keys = paired_slots(&config, device::current().ble.as_ref())
        .map(|slots| sensor::paired::start(&config, &store, slots));
    // Setup leaves nlclient's choice behind: keep regulating with its paired sensor.
    if first_start && paired_keys.is_some() {
        let manager = std::path::Path::new(&config.sensors).with_file_name("rcsmanager.json");
        let settings = std::path::Path::new(&config.settings);
        if let Some(bucket) = sensor::paired::stock_choice(&store, &config.serial, settings, &manager) {
            logf!("paired sensors: {bucket} stays selected, as before setup");
            sensor::select(&store, &config.serial, &bucket);
        }
    }
    let sensor = start_sensor(&config, &store);
    if paired_keys.is_some() && sensor.is_none() {
        sensor::keep_selected(&store, &config.serial, None);
    }
    #[cfg(target_os = "linux")]
    if let (true, Some(ble)) = (holds_da14580(&config), device::current().da14580()) {
        if let Err(e) = sensor::port::start(sensor.clone(), ble, paired_keys.clone().unwrap_or_default()) {
            logf!("BLE stand-in: {e}");
        }
    }
    // nestlocal.init holds nlclient back until here; its first commit takes
    // the screen timeout, brightness and maintenance band, and the
    // backplate's first reading the calibration and the last one before the
    // unit's restart.
    if std::fs::create_dir_all(settings_ui::DIR).is_ok() {
        screen::republish(&store, &config.serial);
        brightness::republish(&store, &config.serial);
        band::republish(&store, &config.serial);
        calibration::republish(&store, &config.serial);
        settle::start(std::path::Path::new(&config.update_store));
        let _ = std::fs::write(std::path::Path::new(settings_ui::DIR).join(NLCLIENT_MAY_START), b"");
    }
    // Before anything looks a name up: until it has read connman's services,
    // network::up() does not wait.
    network::start(config.wake_iface.clone()).await;
    if !config.ntp_server.is_empty() {
        tokio::spawn(clock::keep_clock(config.ntp_server.clone()));
    }
    let outdoor = Arc::new(weather::Outdoor::default());
    outdoor.keep_zone(std::path::Path::new(&config.time_zone_store));
    // The zone nlclient runs, until one is named.
    let settings = std::fs::read(&config.settings).unwrap_or_default();
    if let Some(zone) =
        nlclient::nlsettings::value(&settings, "time_zone_file").and_then(|z| std::str::from_utf8(z).ok())
    {
        outdoor.seed_zone(zone);
    }
    let live = liveness::Liveness::new(config.stale);
    tokio::spawn(live.clone().run());

    // A remote's equipment is that of the thermostat it follows.
    let wwn_boiler = !config.remote && heatlink::using(std::path::Path::new(&config.settings));
    if wwn_boiler {
        logf!("nestlocal: nlclient runs with {}: it heats while it reports can_heat false", heatlink::KEY);
    }
    let mobile = mobile::configured();
    let integrated = mobile || !config.mqtt.is_empty() || config.matter || config.zigbee;
    // Schedule control runs on every unit; the rest serves an integration.
    let bridge = Some({
        // <serial> in either name stands for the unit's serial, lowercase in entity IDs.
        let root = Some(config.ha_entity_root.replace("<serial>", &config.serial.to_lowercase()))
            .filter(|root| !root.is_empty());
        if let Some(root) = root.as_ref().filter(|root| !naming::valid_root(root)) {
            logf!("mqtt: -ha-entity-root {root:?}: not an entity ID root (lowercase letters, digits and _); keeping the last");
        }
        let root = root.filter(|root| naming::valid_root(root));
        let names = naming::Naming::load(
            &config.ha_store,
            &config.serial,
            naming::read_device_name(&config.device_name_file).map(|name| name.replace("<serial>", &config.serial)),
            root,
        );
        bridge::Bridge::new(
            &config.topic,
            &config.discovery,
            &config.serial,
            store.clone(),
            outdoor.clone(),
            Some(live.clone()),
            wwn_boiler,
            names,
        )
    });
    if let Some(bridge) = &bridge {
        bridge.rounding.keep(std::path::Path::new(&config.temperature_rounding_store));
    }
    let integration = bridge.clone().filter(|_| integrated);
    if let (Some(bridge), Some(sensor)) = (&integration, &sensor) {
        bridge.attach_sensor(sensor.clone());
    }
    // Before MQTT starts: its first announcement carries the update entity.
    if let Some(bridge) = &integration {
        let updates =
            update::Updates::new(device::current().name, &config.releases, std::path::Path::new(&config.update_store));
        bridge.attach_updates(updates.clone());
        // Only the update entity tells of a release.
        if !config.mqtt.is_empty() {
            tokio::spawn(updates.keep_checking());
        }
    }
    let installing = integration.clone();
    tokio::spawn(clock::apply_zones(outdoor.clone(), config.settings.clone().into(), move || {
        installing.as_ref().and_then(|b| b.updates()).is_some_and(|u| u.installing())
    }));
    if let Some(bridge) = &integration {
        let mut readers: Vec<Arc<dyn eventlog::Reader>> = vec![bridge.occupancy.clone()];
        if paired_keys.is_some() {
            readers.push(bridge.readings.clone());
        }
        if !config.zigbee && !config.matter_thread && !wwn_boiler {
            bridge.opentherm.settings(config.settings.clone().into());
            readers.push(bridge.opentherm.clone());
        }
        eventlog::watch(readers, config.event_log.clone().into());
        if let Some(uart) = device::current().backplate_uart {
            let _ = bridge.motion.set(Arc::new(motion::Motion::new(uart)));
        }
        brightness::watch(bridge.brightness.clone());
        if config.maintenance_band {
            bridge.band.offer();
            band::watch(bridge.band.clone());
        }
        calibration::watch(bridge.calibration.clone(), std::path::Path::new(&config.state));
        power::watch(bridge.power.clone());
        if config.remote {
            let remote = Arc::new(remote::Remote::default());
            let _ = bridge.remote.set(remote.clone());
            tokio::spawn(remote::keep(bridge.clone(), remote, config.settings.clone().into()));
        }
        bridge.wake_for_boost();
    }
    if mobile {
        if let Err(e) = matter::wake_patterns::write(mobile::WAKE) {
            logf!("mobile: cannot register wake pattern: {e}");
        }
        if let Some(bridge) = integration.clone() {
            let live = live.clone();
            tokio::spawn(async move {
                if let Err(e) = mobile::serve(bridge, live).await {
                    logf!("mobile: {e}");
                }
            });
        }
    }
    let mut broker_port = None;
    if let (false, Some(bridge)) = (config.mqtt.is_empty(), &bridge) {
        let password = match config.mqtt_password_file.as_str() {
            "" => String::new(),
            file => std::fs::read_to_string(file)
                .unwrap_or_else(|e| fatal!("{file}: {e}"))
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        };
        let (broker, tls) =
            mqtt::tls::broker(&config.mqtt, config.mqtt_tls, &config.mqtt_ca).unwrap_or_else(|e| fatal!("{e}"));
        bridge.run(&broker, &config.mqtt_user, &password, tls, config.themes);
        broker_port = Some(broker.port);
    }
    if config.zigbee {
        match zigbee::wakeup::arm() {
            Ok(()) => logf!("zigbee: the radio wakes the unit"),
            Err(e) => logf!("zigbee: {e}: while the unit sleeps, Zigbee messages wait for it to wake"),
        }
        if config.mqtt.is_empty() && !config.matter {
            tokio::spawn(wifi::keep(config.settings.clone().into()));
        }
    }
    if !config.wake_iface.is_empty() {
        let bridge = bridge.clone().filter(|_| broker_port.is_some());
        // Work a command started keeps the unit up, MQTT or not: a supply
        // write that came over Matter or Zigbee, an update.
        let busy = integration.clone();
        wake::start(
            broker_port,
            config.matter,
            config.zigbee,
            config.wake_iface.clone(),
            move || {
                if let Some(bridge) = &bridge {
                    bridge.woke()
                }
            },
            move || busy.as_ref().and_then(|b| b.holds_awake()),
        );
    }
    if let Err(e) = settings_ui::init(config.matter, config.zigbee, config.doom, config.themes) {
        logf!("settings UI: {e}");
    }
    if let Some(bridge) = &bridge {
        bridge.start_schedule_control();
    }
    if matches!(device::current().name, "diamond3" | "onyx") {
        scratch::check();
    }
    if config.doom {
        doom::start();
    }
    if config.themes {
        let themes = theme::start(store.clone(), config.serial.clone(), outdoor.clone());
        if let Some(bridge) = &bridge {
            bridge.attach_themes(themes);
        }
    }
    if let (true, Some(bridge)) = (config.zigbee, &bridge) {
        zigbee::start(bridge.clone(), config.zigbee_store.clone().into(), config.settings.clone().into());
    }
    if let (true, Some(bridge)) = (config.matter, bridge) {
        let settings = matter::Settings {
            passcode: config.matter_passcode,
            discriminator: config.matter_discriminator,
            storage: config.matter_store.clone().into(),
            thread: config.matter_thread,
        };
        matter::start(settings, bridge);
    }

    let tls = server_tls(&config.cert, &config.key).unwrap_or_else(|e| fatal!("{e}"));
    let cloud = Arc::new(cloud::Cloud {
        store,
        outdoor,
        live: Some(live),
        origin: config.origin,
        verbose: config.verbose,
        hold: config.hold,
        paired_keys,
        follows: config.remote,
        starting: Default::default(),
        display_replay: std::sync::Mutex::new(Some(format!("device.{}", config.serial))),
    });
    let stopped = cloud.serve(&config.listen, tls).await;
    fatal!("{stopped}");
}

#[cfg(test)]
mod tests {
    #[test]
    fn thermostat_e_keeps_official_sensor_slots_with_shared_bluetooth() {
        use super::{device, flags, paired_slots};
        let hci = device::Ble::Hci(device::Hci { uart: "/dev/ttyble0", alias: "serial-ble0" });
        let mut config = flags::parse(&[]).ok().unwrap();
        for matter in [false, true] {
            config.matter = matter;
            for external in [false, true] {
                config.external_temperature = external;
                assert_eq!(paired_slots(&config, Some(&hci)), Some(if external { 5 } else { 6 }));
                assert_eq!(paired_slots(&config, None), None);
            }
        }
    }

    #[test]
    fn gen_three_keeps_official_sensor_slots_beside_matter_and_the_thermometer() {
        use super::{device, flags, paired_slots};
        let da14580 = device::Ble::Da14580(device::Da14580 {
            uart: "/dev/ttyble0",
            node: "/dev/ttymxc4",
            reset: "/sys/bus/platform/devices/0.ble0-da14580-gpios/reset",
            firmware: "/usr/share/dialog/data/firmware/nl_ble_peripheral_app_firmware.bin",
        });
        let mut config = flags::parse(&[]).ok().unwrap();
        for (external, matter, slots) in [(false, false, 6), (false, true, 6), (true, false, 5), (true, true, 5)] {
            config.external_temperature = external;
            config.matter = matter;
            assert_eq!(paired_slots(&config, Some(&da14580)), Some(slots));
        }
    }

    #[test]
    fn a_panic_on_any_thread_ends_the_process() {
        if std::env::var_os("NESTLOCAL_PANIC_CHILD").is_some() {
            super::exit_on_panic();
            let _ = std::thread::Builder::new().name("zigbee".into()).spawn(|| panic!("boom")).unwrap().join();
            std::thread::sleep(std::time::Duration::from_secs(10));
            std::process::exit(0);
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_panic_on_any_thread_ends_the_process", "--test-threads=1"])
            .env("NESTLOCAL_PANIC_CHILD", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(101));
    }
}
