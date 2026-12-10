//! Whether the unit can look names up. It resolves them through connman's
//! DNS proxy (127.0.0.1 in /etc/resolv.conf), which has no server to ask
//! until one of connman's services is ready with DNS servers, the WiFi once
//! it has joined and has its DHCP lease: until then every lookup fails.
//! nestlocal starts while the WiFi is still joining, and a unit can wake
//! with its link down, so lookups wait for such a service rather than fail.
//! connman's own State does not tell: the radio's PAN (lowpan) is ready
//! long before the WiFi, with no DNS servers.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::logf;

const CONNMAN: &str = "net.connman";
const MANAGER: &str = "net.connman.Manager";
const SERVICE: &str = "net.connman.Service";
/// connman answers at once; one that does not must not hold up the start.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

static UP: OnceLock<watch::Receiver<bool>> = OnceLock::new();
/// The WiFi network the unit is on, its SSID and signal (0-100).
static WIFI: Mutex<Option<(String, u8)>> = Mutex::new(None);

/// What matters of one of connman's services.
#[derive(Debug, PartialEq)]
struct Service {
    kind: String,
    state: String,
    nameservers: usize,
    name: String,
    strength: u8,
}

impl Service {
    fn from_properties(properties: &HashMap<String, OwnedVariant>) -> Service {
        let text = |key| properties.get(key).and_then(|v| String::try_from(v.clone()).ok()).unwrap_or_default();
        let nameservers = match properties.get("Nameservers").map(|v| &**v) {
            Some(Variant::Array(servers)) => servers.len(),
            _ => 0,
        };
        let strength = properties.get("Strength").and_then(|v| u8::try_from(v.clone()).ok()).unwrap_or(0);
        Service { kind: text("Type"), state: text("State"), nameservers, name: text("Name"), strength }
    }
}

/// The service lookups go through: ready ("online" once connman's check of
/// the internet passed) and with DNS servers.
fn serving(services: &[Service]) -> Option<&Service> {
    services.iter().find(|s| matches!(s.state.as_str(), "ready" | "online") && s.nameservers > 0)
}

async fn services(bus: &zbus::Connection) -> Result<Vec<Service>, String> {
    let reply = bus.call_method(Some(CONNMAN), "/", Some(MANAGER), "GetServices", &());
    let reply = tokio::time::timeout(CALL_TIMEOUT, reply)
        .await
        .map_err(|_| "connman did not answer".to_string())?
        .map_err(|e| format!("connman: {e}"))?;
    let list: Vec<(OwnedObjectPath, HashMap<String, OwnedVariant>)> =
        reply.body().deserialize().map_err(|e| format!("connman: {e}"))?;
    Ok(list.iter().map(|(_, properties)| Service::from_properties(properties)).collect())
}

/// Keeps the WiFi the unit is on, for wifi() to tell.
fn note(services: &[Service]) {
    let wifi = services
        .iter()
        .find(|s| s.kind == "wifi" && matches!(s.state.as_str(), "ready" | "online"))
        .map(|s| (s.name.clone(), s.strength));
    *WIFI.lock().unwrap() = wifi;
}

/// The WiFi network the unit is online on: its SSID and signal (0-100).
pub fn wifi() -> Option<(String, u8)> {
    WIFI.lock().unwrap().clone()
}

fn describe(services: &[Service]) -> String {
    match serving(services) {
        Some(s) => format!("up ({}, {})", s.kind, s.state),
        None => "down: no connman service is ready with DNS servers".into(),
    }
}

/// connman's signals about its manager or its services.
async fn signals(bus: &zbus::Connection, interface: &'static str) -> Option<zbus::MessageStream> {
    let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(interface).build().ok()?;
    zbus::MessageStream::for_match_rule(rule, bus, None).await.ok()
}

/// Whether an interface ignores router advertisements: with IPv6 forwarding
/// on (Nest's, for its border router) and accept_ra 1, it has no routable
/// address, and controllers reach it at addresses it no longer has.
fn ignores_router_advertisements(forwarding: &str, accept_ra: &str) -> bool {
    forwarding.trim() == "1" && accept_ra.trim() == "1"
}

/// Has `iface` take router advertisements despite forwarding.
fn take_router_advertisements(iface: &str) {
    if iface.is_empty() {
        return;
    }
    let conf = |file: &str| format!("/proc/sys/net/ipv6/conf/{iface}/{file}");
    let read = |file: &str| std::fs::read_to_string(conf(file)).unwrap_or_default();
    if ignores_router_advertisements(&read("forwarding"), &read("accept_ra")) {
        match std::fs::write(conf("accept_ra"), "2") {
            Ok(()) => logf!("network: {iface} takes router advertisements despite IPv6 forwarding"),
            Err(e) => logf!("network: {iface}: accept_ra: {e}"),
        }
    }
}

/// Follows connman's services from now on. Without connman on the system
/// bus, lookups do not wait. `iface`, the Wi-Fi's, takes router
/// advertisements each time the network comes up.
pub async fn start(iface: String) {
    take_router_advertisements(&iface);
    let Ok(bus) = zbus::Connection::system().await else {
        return;
    };
    // Before asking, so that no change between the answer and the
    // subscription is missed.
    let (Some(mut manager), Some(mut service)) = (signals(&bus, MANAGER).await, signals(&bus, SERVICE).await) else {
        return;
    };
    let first = match services(&bus).await {
        Ok(first) => first,
        Err(e) => return logf!("network: {e}"),
    };
    logf!("network: {}", describe(&first));
    note(&first);
    let (tx, rx) = watch::channel(serving(&first).is_some());
    let _ = UP.set(rx);
    tokio::spawn(async move {
        use futures_lite::StreamExt;
        loop {
            tokio::select! {
                Some(_) = manager.next() => {}
                Some(_) = service.next() => {}
                else => return,
            }
            let Ok(now) = services(&bus).await else {
                continue;
            };
            note(&now);
            let up = serving(&now).is_some();
            if up != *tx.borrow() {
                logf!("network: {}", describe(&now));
                tx.send_replace(up);
                if up {
                    take_router_advertisements(&iface);
                }
            }
        }
    });
}

/// Returns once a lookup can be answered.
pub async fn up() {
    if let Some(rx) = UP.get() {
        let _ = rx.clone().wait_for(|up| *up).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(kind: &str, state: &str, nameservers: usize) -> Service {
        Service { kind: kind.into(), state: state.into(), nameservers, name: String::new(), strength: 0 }
    }

    #[test]
    fn an_interface_takes_router_advertisements_only_where_forwarding_stops_it() {
        assert!(ignores_router_advertisements("1\n", "1\n"));
        assert!(!ignores_router_advertisements("1\n", "2\n"));
        assert!(!ignores_router_advertisements("0\n", "1\n"));
        assert!(!ignores_router_advertisements("", ""));
    }

    #[test]
    fn lookups_go_through_a_ready_service_with_dns_servers() {
        // At start: the radio's PAN is ready, the WiFi still joining.
        let starting = [service("lowpan", "ready", 0), service("wifi", "association", 0)];
        assert_eq!(serving(&starting), None);
        // Joined, before its lease.
        assert_eq!(serving(&[service("lowpan", "ready", 0), service("wifi", "configuration", 0)]), None);
        for state in ["ready", "online"] {
            let joined = [service("lowpan", "ready", 0), service("wifi", state, 1)];
            assert_eq!(serving(&joined), Some(&joined[1]), "{state}");
        }
        assert_eq!(serving(&[service("wifi", "idle", 1), service("wifi", "failure", 2)]), None);
    }

    #[test]
    fn a_service_reads_from_connmans_properties() {
        let mut properties = HashMap::new();
        properties.insert("Type".to_string(), OwnedVariant::try_from(Variant::from("wifi")).unwrap());
        properties.insert("State".to_string(), OwnedVariant::try_from(Variant::from("online")).unwrap());
        properties.insert(
            "Nameservers".to_string(),
            OwnedVariant::try_from(Variant::from(vec!["10.0.0.1".to_string(), "10.0.0.2".to_string()])).unwrap(),
        );
        assert_eq!(Service::from_properties(&properties), service("wifi", "online", 2));
        properties.insert("Name".to_string(), OwnedVariant::try_from(Variant::from("Home")).unwrap());
        properties.insert("Strength".to_string(), OwnedVariant::try_from(Variant::from(57u8)).unwrap());
        let named = Service::from_properties(&properties);
        assert_eq!((named.name.as_str(), named.strength), ("Home", 57));
        note(&[service("lowpan", "ready", 1), named]);
        assert_eq!(wifi(), Some(("Home".to_string(), 57)));
        note(&[service("wifi", "association", 0)]);
        assert_eq!(wifi(), None);
        properties.remove("Name");
        properties.remove("Strength");
        properties
            .insert("Nameservers".to_string(), OwnedVariant::try_from(Variant::from(Vec::<String>::new())).unwrap());
        properties.remove("State");
        assert_eq!(Service::from_properties(&properties), service("wifi", "", 0));
    }

    #[tokio::test]
    async fn without_connman_lookups_do_not_wait() {
        tokio::time::timeout(Duration::from_secs(1), up()).await.expect("up() waited with no connman");
    }
}
