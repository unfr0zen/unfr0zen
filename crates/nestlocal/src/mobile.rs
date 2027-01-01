//! Optional phone API with a separate per-device certificate and a local pairing window.
use crate::cloud::{json::Fields, liveness::Liveness};
use crate::thermostat::bridge::Bridge;
use crate::update::sha256_hex_of;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, Method, Request, Response, StatusCode as Status};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    fs,
    io::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

mod screen;
pub use screen::start;

#[cfg(feature = "simulator")]
pub(crate) mod simulator;

const DIR: &str = "/media/data/nestlocal-mobile";

/// Whether to listen at startup. A cancelled first pairing can leave a
/// certificate behind without a phone or a provisioning code.
pub fn configured() -> bool {
    let dir = Path::new(DIR);
    dir.join("cert.pem").is_file() && (dir.join("phone.sha256").is_file() || dir.join("pair.sha256").is_file())
}

// Ethernet IPv4, TCP destination port 8443 (0x20fb), matching the SSH filter layout.
pub const WAKE: &str = "0 0030800030 00000000000000000000000008000000000000000000000600000000000000000000000020fb\n";
const WATER: &str = "opentherm_hot_water_target";

struct Api {
    bridge: Arc<Bridge>,
    live: Arc<Liveness>,
    dir: std::path::PathBuf,
    window: std::sync::Mutex<Option<screen::Window>>,
    started: std::sync::Mutex<Instant>,
    writing: tokio::sync::Mutex<()>,
}

fn digest(secret: &str) -> String {
    sha256_hex_of(secret.as_bytes()).expect("read byte slice")
}

fn matches_file(path: &Path, secret: &str) -> bool {
    secret.len() == 64 && fs::read_to_string(path).is_ok_and(|hash| hash.trim() == digest(secret))
}

// A create-only credential file also makes simultaneous redemption single-use.
fn pair(dir: &Path, secret: &str) -> Result<Value, Status> {
    if !matches_file(&dir.join("pair.sha256"), secret) {
        return Err(Status::UNAUTHORIZED);
    }
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    let token = sha256_hex_of(random.as_slice()).expect("read byte slice");
    let mut file = fs::File::create_new(dir.join("phone.sha256")).map_err(|_| Status::UNAUTHORIZED)?;
    file.write_all(digest(&token).as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    let _ = fs::remove_file(dir.join("pair.sha256"));
    Ok(json!({"token":token}))
}

/// Project the shared thermostat state onto the phone API. The phone has a
/// single dial, so in Eco it needs the active limit for the current mode.
/// Keep the regular target in the bridge for when the user leaves Eco.
fn snapshot(bridge: &Bridge) -> Result<Value, Status> {
    let buckets = bridge.buckets();
    let (Some(dev), Some(shared)) = (buckets.get("device"), buckets.get("shared")) else {
        return Err(Status::SERVICE_UNAVAILABLE);
    };
    let mut state = bridge.state(dev, shared);
    if let Some((heat, cool)) = crate::thermostat::bridge::eco_targets(&state) {
        match state["mode"].as_str() {
            Some("heat") => state["target"] = heat.into(),
            Some("cool") => state["target"] = cool.into(),
            _ => {}
        }
    }
    state.retain(|key, _| {
        matches!(
            key.as_str(),
            "mode"
                | "action"
                | "preset"
                | "target"
                | "current_temperature"
                | "current_humidity"
                | "temperature_scale"
                | "battery_level"
                | "current_version"
                | "local_ip"
                | "rssi"
                | WATER
        )
    });
    state.insert("name".into(), bridge.device_name().into());
    let boiler = bridge.opentherm.snapshot();
    // The presence of the target enables the water dial. A temperature
    // reading alone does not tell us which setpoints the boiler accepts.
    if let Some((low, high)) = boiler.hot_water_limits(dev) {
        state.insert("hot_water_min_setpoint".into(), low.into());
        state.insert("hot_water_max_setpoint".into(), high.into());
        if let Some(t) = boiler.values.get("hot_water_temperature") {
            state.insert("hot_water_temperature".into(), t.clone());
        }
    } else {
        state.remove(WATER);
    }
    Ok(Value::Object(state))
}

/// Validate one control and return the value to expect in a later snapshot.
/// The bridge takes strings, but the thermostat reports numeric setpoints.
fn command(state: &Value, body: &Fields) -> Result<Value, Status> {
    if body.len() != 1 {
        return Err(Status::BAD_REQUEST);
    }
    let (key, value) = body.iter().next().unwrap();
    let arg = value.as_str().ok_or(Status::BAD_REQUEST)?;
    match (key.as_str(), arg) {
        ("preset", "eco" | "none") | ("mode", "heat" | "cool" | "off") => Ok(value.clone()),
        ("target", _) if state["preset"] == "none" && matches!(state["mode"].as_str(), Some("heat" | "cool")) => {
            let t = crate::thermostat::commands::temperature(arg, (4.5, 35.), state["temperature_scale"] == "F")
                .map_err(|_| Status::BAD_REQUEST)?;
            Ok(json!(t))
        }
        (WATER, _) if state[WATER].is_number() => {
            arg.parse::<f64>().ok().filter(|v| v.fract() == 0.).map(Value::from).ok_or(Status::BAD_REQUEST)
        }
        _ => Err(Status::BAD_REQUEST),
    }
}

impl Api {
    fn new(bridge: Arc<Bridge>, live: Arc<Liveness>, dir: &Path) -> Self {
        Self {
            bridge,
            live,
            dir: dir.into(),
            window: std::sync::Mutex::new(None),
            started: std::sync::Mutex::new(Instant::now()),
            writing: tokio::sync::Mutex::new(()),
        }
    }

    fn tls(&self) -> Result<Arc<rustls::ServerConfig>, String> {
        crate::server_tls(&self.dir.join("cert.pem").to_string_lossy(), &self.dir.join("key.pem").to_string_lossy())
    }

    async fn handle(&self, req: Request<Incoming>, local: bool) -> Result<Value, Status> {
        let dir = &self.dir;
        let token = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or(Status::UNAUTHORIZED)?;
        // Only a private IPv4 peer can exchange a QR secret. Subsequent
        // requests use the phone credential even on the local network.
        if req.uri().path() == "/api/v1/pair" && req.method() == Method::POST && local {
            return self.redeem(token);
        }
        if !matches_file(&dir.join("phone.sha256"), token) {
            return Err(Status::UNAUTHORIZED);
        }
        if req.uri().path() != "/api/v1/state" {
            return Err(Status::NOT_FOUND);
        }
        if !self.live.alive() {
            return Err(Status::SERVICE_UNAVAILABLE);
        }
        if req.method() == Method::GET {
            return snapshot(&self.bridge);
        }
        if req.method() != Method::PUT {
            return Err(Status::METHOD_NOT_ALLOWED);
        }
        let bytes = Limited::new(req.into_body(), 1024).collect().await.map_err(|_| Status::BAD_REQUEST)?.to_bytes();
        let body: Fields = serde_json::from_slice(&bytes).map_err(|_| Status::BAD_REQUEST)?;
        // Applying a command queues work for nlclient. Hold the write slot
        // until we observe the requested value or time out, so another phone
        // write cannot replace the target while we wait for confirmation.
        let _guard = self.writing.try_lock().map_err(|_| Status::CONFLICT)?;
        let wanted = command(&snapshot(&self.bridge)?, &body)?;
        let (key, value) = body.iter().next().unwrap();
        self.bridge.apply("mobile", key, value.as_str().unwrap()).map_err(|_| Status::BAD_REQUEST)?;
        for _ in 0..28 {
            sleep(Duration::from_millis(250)).await;
            let state = snapshot(&self.bridge)?;
            let actual = &state[key];
            if actual == &wanted || actual.as_f64().zip(wanted.as_f64()).is_some_and(|(a, b)| (a - b).abs() < 0.01) {
                return Ok(state);
            }
        }
        Err(Status::CONFLICT)
    }
}

async fn listen(
    api: Arc<Api>,
    listener: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
) -> Result<(), String> {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    // Count connections from the start of the TLS handshake. A slow client
    // consumes memory on the thermostat even before it sends an HTTP request.
    let slots = Arc::new(tokio::sync::Semaphore::new(4));
    loop {
        let (tcp, addr) = listener.accept().await.map_err(|e| e.to_string())?;
        let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
        let acceptor = acceptor.clone();
        let api = api.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(Ok(stream)) = timeout(Duration::from_secs(5), acceptor.accept(tcp)).await else { return };
            let local = matches!(addr.ip(),std::net::IpAddr::V4(ip) if ip.is_private());
            let service = hyper::service::service_fn(move |req| {
                let api = api.clone();
                async move {
                    let (status, value) = match api.handle(req, local).await {
                        Ok(v) => (Status::OK, v),
                        Err(status) => (status, Value::Null),
                    };
                    let response = Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .header("cache-control", "no-store")
                        .body(Full::new(Bytes::from(value.to_string())))
                        .unwrap();
                    Ok::<_, Infallible>(response)
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .max_buf_size(16384)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            let _ = timeout(Duration::from_secs(12), conn).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_single_phone_can_redeem_the_code() {
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path();
        let secret = "a".repeat(64);
        fs::write(dir.join("pair.sha256"), digest(&secret)).unwrap();
        assert_eq!(pair(dir, "bad"), Err(Status::UNAUTHORIZED));
        let result = pair(dir, &secret).unwrap();
        assert!(matches_file(&dir.join("phone.sha256"), result["token"].as_str().unwrap()));
        assert_eq!(pair(dir, &secret), Err(Status::UNAUTHORIZED));
    }

    #[test]
    fn mobile_commands_are_restricted_to_visible_controls() {
        let state = json!({"mode":"heat","preset":"none"});
        let check = |body: Value| command(&state, body.as_object().unwrap());
        assert_eq!(check(json!({"target":"21.5"})), Ok(json!(21.5)));
        for body in [
            json!({"target":"36"}),
            json!({"temperature_lock":"off"}),
            json!({"preset":"eco","mode":"off"}),
            json!({"opentherm_hot_water_target":"50"}),
        ] {
            assert_eq!(check(body), Err(Status::BAD_REQUEST));
        }
    }

    #[test]
    fn reads_confirmed_thermostat_fields_only() {
        let bridge = crate::thermostat::bridge::tests::test_bridge();
        assert!(snapshot(&bridge).is_err());
        bridge.store.merge("device.S", &crate::fields! {"local_ip"=>"192.168.1.2","battery_level"=>3.9}, 0, 0, true);
        bridge.store.merge(
            "shared.S",
            &crate::fields! {"target_temperature_type"=>"heat","target_temperature"=>21.5,"current_temperature"=>19.0},
            0,
            0,
            true,
        );
        let data = snapshot(&bridge).unwrap();
        assert_eq!(data["target"].as_f64(), Some(21.5));
        assert_eq!(data["action"], "idle");
        bridge.store.merge("shared.S", &crate::fields! {"hvac_heater_state"=>true}, 0, 0, true);
        assert_eq!(snapshot(&bridge).unwrap()["action"], "heating");
        assert_eq!(data["local_ip"], "192.168.1.2");
        assert!(!data.as_object().unwrap().contains_key("schedule"));
    }
}
