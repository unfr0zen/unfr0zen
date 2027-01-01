//! Matter's GATT service on the Thermostat E's Broadcom controller. BlueZ
//! owns the HCI UART and gives C2 indications a sequenced-packet socket.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use async_io::Async;
use embassy_futures::select::{select4, Either4};
use futures_lite::StreamExt;
use rs_matter::transport::network::{
    btp::{AdvData, Btp},
    BtAddr,
};
use rs_matter::{BasicCommData, Matter};
use zbus::{ObjectPath, OwnedVariant, Variant};

const APP: &str = "/org/unfr0zen/matter";
const SERVICE_PATH: &str = "/org/unfr0zen/matter/service";
const C1_PATH: &str = "/org/unfr0zen/matter/service/c1";
const C2_PATH: &str = "/org/unfr0zen/matter/service/c2";
const AD_PATH: &str = "/org/unfr0zen/matter/advertisement";
/// The ATT MTU every LE link has.
const MIN_MTU: u16 = 23;
/// Matter's fast advertising, every 20 to 60 ms, in 0.625 ms units. BlueZ 5.47
/// leaves the interval to the kernel, whose 1.28 s takes up most of the 10 s
/// some commissioners give a connection.
const ADVERTISING: [(&str, &str); 2] = [("adv_min_interval", "32"), ("adv_max_interval", "96")];
const SERVICE_UUID: &str = "0000fff6-0000-1000-8000-00805f9b34fb";
const C1_UUID: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d11";
const C2_UUID: &str = "18ee2ef5-263d-4559-959f-4f9c429f9d12";

enum Event {
    Write { peer: BtAddr, mtu: Option<u16>, value: Vec<u8> },
    Notify { peer: Option<BtAddr>, mtu: Option<u16>, socket: Async<UnixDatagram> },
}

fn peer(path: &ObjectPath<'_>) -> zbus::fdo::Result<BtAddr> {
    let invalid = || zbus::fdo::Error::InvalidArgs("invalid BlueZ device address".into());
    let name = path.as_str().rsplit('/').next().unwrap_or("");
    let bytes: Vec<u8> = name
        .strip_prefix("dev_")
        .ok_or_else(invalid)?
        .split('_')
        .map(|byte| u8::from_str_radix(byte, 16).map_err(|_| invalid()))
        .collect::<Result<_, _>>()?;
    Ok(BtAddr(bytes.try_into().map_err(|_| invalid())?))
}

/// The peer and the ATT MTU, where BlueZ gives them: the Thermostat E's BlueZ
/// 5.47 gives a write's device without its MTU, and a subscription's MTU (as
/// "MTU") without its device.
fn options(values: &HashMap<&str, Variant<'_>>) -> zbus::fdo::Result<(Option<BtAddr>, Option<u16>)> {
    let bad = || zbus::fdo::Error::InvalidArgs("invalid device or MTU".into());
    let peer = values
        .get("device")
        .map(|path| ObjectPath::try_from(path).map_err(|_| bad()).and_then(|path| peer(&path)))
        .transpose()?;
    let mtu: Option<u16> =
        values.get("mtu").or_else(|| values.get("MTU")).map(|mtu| mtu.try_into().map_err(|_| bad())).transpose()?;
    if mtu.is_some_and(|mtu| !(23..=517).contains(&mtu)) {
        return Err(bad());
    }
    Ok((peer, mtu))
}

type Properties = BTreeMap<&'static str, Variant<'static>>;

/// The service and its characteristics, in the order BlueZ numbers their
/// attributes in: the same each time, as commissioners remember the numbers.
fn objects() -> BTreeMap<ObjectPath<'static>, BTreeMap<&'static str, Properties>> {
    let path = |path| ObjectPath::try_from(path).unwrap();
    let characteristic = |uuid: &'static str, flag: &'static str| {
        let service = Variant::from(path(SERVICE_PATH));
        BTreeMap::from([("UUID", uuid.into()), ("Service", service), ("Flags", vec![flag].into())])
    };
    let service = BTreeMap::from([("UUID", SERVICE_UUID.into()), ("Primary", true.into())]);
    let c1 = characteristic(C1_UUID, "write");
    let mut c2 = characteristic(C2_UUID, "indicate");
    // Its presence has BlueZ call AcquireNotify.
    c2.insert("NotifyAcquired", false.into());
    BTreeMap::from([
        (path(SERVICE_PATH), BTreeMap::from([("org.bluez.GattService1", service)])),
        (path(C1_PATH), BTreeMap::from([("org.bluez.GattCharacteristic1", c1)])),
        (path(C2_PATH), BTreeMap::from([("org.bluez.GattCharacteristic1", c2)])),
    ])
}

struct Objects;
#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Objects {
    fn get_managed_objects(&self) -> BTreeMap<ObjectPath<'static>, BTreeMap<&'static str, Properties>> {
        objects()
    }
}

struct C1(Sender<Event>);
#[zbus::interface(name = "org.bluez.GattCharacteristic1")]
impl C1 {
    async fn write_value(&self, value: Vec<u8>, args: HashMap<&str, Variant<'_>>) -> zbus::fdo::Result<()> {
        let (peer, mtu) = options(&args)?;
        let peer = peer.ok_or_else(|| zbus::fdo::Error::InvalidArgs("the write names no device".into()))?;
        self.0
            .send(Event::Write { peer, mtu, value })
            .await
            .map_err(|_| zbus::fdo::Error::Failed("Matter BLE stopped".into()))
    }
}

struct C2 {
    events: Sender<Event>,
    acquired: Arc<AtomicBool>,
}
#[zbus::interface(name = "org.bluez.GattCharacteristic1")]
impl C2 {
    fn confirm(&self) {}
    async fn acquire_notify(&self, args: HashMap<&str, Variant<'_>>) -> zbus::fdo::Result<(zbus::OwnedFd, u16)> {
        let (peer, mtu) = options(&args)?;
        if self.acquired.swap(true, Ordering::SeqCst) {
            return Err(zbus::fdo::Error::Failed("Matter BLE already has a subscriber".into()));
        }
        let result = async {
            let (socket, remote) = sockets().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            self.events
                .send(Event::Notify { peer, mtu, socket })
                .await
                .map_err(|_| zbus::fdo::Error::Failed("Matter BLE stopped".into()))?;
            Ok((remote.into(), mtu.unwrap_or(MIN_MTU)))
        }
        .await;
        if result.is_err() {
            self.acquired.store(false, Ordering::SeqCst);
        }
        result
    }
}

fn sockets() -> std::io::Result<(Async<UnixDatagram>, OwnedFd)> {
    let mut fds = [0; 2];
    // BlueZ requires SOCK_SEQPACKET so a closed subscriber is observable as EOF.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: socketpair returned two new descriptors, each owned exactly once.
    let local = unsafe { UnixDatagram::from_raw_fd(fds[0]) };
    let remote = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((Async::new(local)?, remote))
}

struct Advertisement {
    name: String,
    data: Vec<u8>,
}
#[zbus::interface(name = "org.bluez.LEAdvertisement1")]
impl Advertisement {
    #[zbus(property, name = "Type")]
    fn kind(&self) -> &str {
        "peripheral"
    }
    #[zbus(property)]
    fn local_name(&self) -> &str {
        &self.name
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        true
    }
    #[zbus(property, name = "ServiceUUIDs")]
    fn service_uuids(&self) -> Vec<&str> {
        vec![SERVICE_UUID]
    }
    #[zbus(property)]
    fn service_data(&self) -> HashMap<String, OwnedVariant> {
        HashMap::from([(SERVICE_UUID.into(), Variant::from(self.data.clone()).try_into().unwrap())])
    }
    fn release(&self) {}
}

async fn confirmation(socket: Option<&Async<UnixDatagram>>) -> std::io::Result<usize> {
    match socket {
        Some(socket) => socket.read_with(|socket| socket.recv(&mut [0; 1])).await,
        None => std::future::pending().await,
    }
}

/// What BlueZ serves for Matter. It stays from one run of the service to the
/// next: registered again, its attributes get other numbers.
struct Application {
    advertising_manager: zbus::Proxy<'static>,
    owners: zbus::proxy::OwnerChangedStream<'static>,
    events: Receiver<Event>,
    acquired: Arc<AtomicBool>,
    advertising: bool,
}

async fn register(matter: &Matter<'_>, comm: &BasicCommData, serial: &str) -> Result<Application, String> {
    let bus = zbus::Connection::system().await.map_err(|e| e.to_string())?;
    let om = zbus::fdo::ObjectManagerProxy::new(&bus, "org.bluez", "/").await.map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let adapter = loop {
        let objects = om.get_managed_objects().await.map_err(|e| e.to_string())?;
        if let Some((path, _)) = objects.into_iter().find(|(_, interfaces)| {
            ["org.bluez.Adapter1", "org.bluez.GattManager1", "org.bluez.LEAdvertisingManager1"]
                .iter()
                .all(|name| interfaces.contains_key(*name))
        }) {
            break path;
        }
        if Instant::now() >= deadline {
            return Err("no BlueZ adapter with GATT and advertising".into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let adapter_proxy =
        zbus::Proxy::new(&bus, "org.bluez", adapter.clone(), "org.bluez.Adapter1").await.map_err(|e| e.to_string())?;
    adapter_proxy.set_property("Powered", true).await.map_err(|e| e.to_string())?;
    let controller = adapter.as_str().trim_start_matches("/org/bluez/");
    for (interval, value) in ADVERTISING {
        if let Err(e) = std::fs::write(format!("/sys/kernel/debug/bluetooth/{controller}/{interval}"), value) {
            crate::logf!("matter BLE: {interval}: {e}");
        }
    }
    // A BlueZ that starts again does not know what this registers below.
    let owners = adapter_proxy.receive_owner_changed().await.map_err(|e| e.to_string())?;
    let (sender, events) = async_channel::bounded(8);
    let acquired = Arc::new(AtomicBool::new(false));
    let server = bus.object_server();
    server.at(APP, Objects).await.map_err(|e| e.to_string())?;
    server.at(C1_PATH, C1(sender.clone())).await.map_err(|e| e.to_string())?;
    server.at(C2_PATH, C2 { events: sender, acquired: acquired.clone() }).await.map_err(|e| e.to_string())?;
    let info = rs_matter::dm::clusters::basic_info::BasicInfoConfig {
        vid: matter.dev_det().vid,
        pid: matter.dev_det().pid,
        ..rs_matter::dm::clusters::basic_info::BasicInfoConfig::new()
    };
    let data = AdvData::new(&info, comm.discriminator).service_payload_iter().collect();
    server.at(AD_PATH, Advertisement { name: serial.into(), data }).await.map_err(|e| e.to_string())?;
    let manager = zbus::Proxy::new(&bus, "org.bluez", adapter.as_str(), "org.bluez.GattManager1")
        .await
        .map_err(|e| e.to_string())?;
    let advertising_manager = zbus::Proxy::new(&bus, "org.bluez", adapter.clone(), "org.bluez.LEAdvertisingManager1")
        .await
        .map_err(|e| e.to_string())?;
    manager
        .call::<_, _, ()>(
            "RegisterApplication",
            &(ObjectPath::try_from(APP).unwrap(), HashMap::<String, OwnedVariant>::new()),
        )
        .await
        .map_err(|e| e.to_string())?;
    crate::logf!("matter BLE: BlueZ peripheral ready");
    Ok(Application { advertising_manager, owners, events, acquired, advertising: false })
}

impl Application {
    async fn advertise(&mut self, on: bool) -> Result<(), String> {
        let path = ObjectPath::try_from(AD_PATH).unwrap();
        let manager = &self.advertising_manager;
        if on {
            let body = (path, HashMap::<String, OwnedVariant>::new());
            manager.call::<_, _, ()>("RegisterAdvertisement", &body).await.map_err(|e| e.to_string())?;
        } else {
            // It fails where BlueZ has dropped the advertisement itself.
            let _ = manager.call::<_, _, ()>("UnregisterAdvertisement", &(path,)).await;
        }
        self.advertising = on;
        Ok(())
    }
}

static APPLICATION: tokio::sync::Mutex<Option<Application>> = tokio::sync::Mutex::const_new(None);

pub async fn serve(matter: &Matter<'_>, comm: &BasicCommData, btp: &Btp, serial: &str) -> Result<(), String> {
    let mut application = APPLICATION.lock().await;
    if application.is_none() {
        *application = Some(register(matter, comm, serial).await?);
    }
    pair(application.as_mut().unwrap(), btp).await?;
    *application = None;
    Err("BlueZ stopped".into())
}

/// Ends the advertising of a pairing the service stopped in, whether it knew
/// that BlueZ had begun it or not.
pub async fn stop() {
    if let Some(application) = APPLICATION.lock().await.as_mut() {
        let _ = application.advertise(false).await;
    }
}

/// Serves pairings until BlueZ stops.
async fn pair(application: &mut Application, btp: &Btp) -> Result<(), String> {
    // What is left of a pairing the service's last run stopped in.
    while application.events.try_recv().is_ok() {}
    application.acquired.store(false, Ordering::SeqCst);
    let mut socket: Option<Async<UnixDatagram>> = None;
    let mut connected: Option<BtAddr> = None;
    // The peer whose handshake request BTP holds: commissioners write it
    // before they subscribe for the response.
    let mut writer: Option<BtAddr> = None;
    let mut closed_since: Option<Instant> = None;
    let mut mtu = MIN_MTU;
    // The subscriber has gone.
    let mut lost = false;
    loop {
        let open = super::wanted();
        if open {
            closed_since = None;
        } else if socket.is_some() {
            closed_since.get_or_insert_with(Instant::now);
        }
        if lost
            || socket.is_some()
                && (super::LEAVE.load(Ordering::SeqCst)
                    || btp.timeout()
                    || closed_since.is_some_and(|at: Instant| at.elapsed() >= Duration::from_secs(30)))
        {
            lost = false;
            socket = None;
            connected = None;
            writer = None;
            mtu = MIN_MTU;
            application.acquired.store(false, Ordering::SeqCst);
            super::CONNECTED.store(false, Ordering::SeqCst);
            btp.reset();
        }
        let advertise = open && connected.is_none();
        if advertise != application.advertising {
            application.advertise(advertise).await?;
        }
        if let Some(socket) = &socket {
            let mut packet = [0; 1024];
            let length = btp.process_outgoing(Some(mtu), &mut packet).map_err(|e| format!("BTP output: {e:?}"))?;
            if length > 0 && socket.send(&packet[..length]).await.is_err() {
                lost = true;
                continue;
            }
        }
        let tick = tokio::time::sleep(Duration::from_millis(20));
        let (event, stopped) = (application.events.recv(), application.owners.next());
        match select4(event, confirmation(socket.as_ref()), stopped, tick).await {
            Either4::First(Ok(Event::Write { peer, mtu: received_mtu, value })) => {
                if connected.is_none_or(|connected| connected == peer) {
                    if socket.is_some() {
                        // The subscriber BlueZ named no device for.
                        connected = Some(peer);
                    }
                    mtu = received_mtu.unwrap_or(mtu);
                    writer = Some(peer);
                    if let Err(e) = btp.process_incoming(Some(mtu), peer, &value) {
                        crate::logf!("matter BLE: rejected BTP write: {e:?}");
                    }
                }
            }
            Either4::First(Ok(Event::Notify { peer, mtu: received_mtu, socket: notifier })) => {
                // Without a device named, the subscriber is the peer that wrote,
                // or the next to write.
                let peer = peer.or(writer);
                if peer.is_none() || writer != peer {
                    btp.reset();
                }
                connected = peer;
                mtu = received_mtu.unwrap_or(mtu);
                socket = Some(notifier);
                super::CONNECTED.store(true, Ordering::SeqCst);
            }
            Either4::Second(Ok(0) | Err(_)) => lost = true,
            Either4::Third(_) => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluez_gets_the_attributes_in_the_same_order_each_time() {
        let paths: Vec<_> = objects().into_keys().collect();
        assert_eq!(paths, [SERVICE_PATH, C1_PATH, C2_PATH].map(|path| ObjectPath::try_from(path).unwrap()));
    }

    #[test]
    fn peer_options_accept_an_address_and_reject_invalid_mtu() {
        let path = ObjectPath::try_from("/org/bluez/hci0/dev_12_34_56_78_9A_BC").unwrap();
        let address = BtAddr([0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc]);
        let mut args = HashMap::from([("device", Variant::from(path)), ("link", Variant::from("LE"))]);
        assert_eq!(options(&args).unwrap(), (Some(address), None), "BlueZ 5.47's write");
        args.insert("mtu", Variant::from(247u16));
        assert_eq!(options(&args).unwrap(), (Some(address), Some(247)));
        args.insert("mtu", Variant::from(22u16));
        assert!(options(&args).is_err());
        let subscription = HashMap::from([("MTU", Variant::from(517u16))]);
        assert_eq!(options(&subscription).unwrap(), (None, Some(517)), "BlueZ 5.47's subscription");
        assert!(peer(&ObjectPath::try_from("/org/bluez/hci0/dev_12_34").unwrap()).is_err());
    }
}
