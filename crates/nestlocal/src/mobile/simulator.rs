//! Desktop-only backplate and local controls for the same HTTPS API the phone uses.
use super::{command, digest, listen, snapshot, Api};
use crate::cloud::{liveness::Liveness, store::Store, weather::Outdoor};
use crate::thermostat::{bridge::Bridge, naming::Naming};
use crate::update::sha256_hex_of;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, Method, Request, Response, StatusCode};
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    fs,
    net::Ipv4Addr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::Mutex,
    task::JoinHandle,
    time::{sleep, timeout},
};

const CONSOLE: &str = "127.0.0.1:8075";
const DEVICE: &str = "device.SIM3";
const SHARED: &str = "shared.SIM3";
type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn run(args: &[String]) -> Result<(), Error> {
    let [address, dir] = args else { return Err("expected --simulate PRIVATE_IP DIRECTORY".into()) };
    let ip = address.parse::<Ipv4Addr>()?;
    if !ip.is_private() {
        return Err("use the computer's private LAN IPv4 address".into());
    }
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(start(ip, Path::new(dir)))
}

fn seed(dir: &Path, ip: Ipv4Addr, live: Arc<Liveness>) -> Arc<Bridge> {
    let store = Store::new(dir.join("buckets.json"));
    let names = Naming::load(&dir.join("name.json").to_string_lossy(), "SIM3", Some("Downstairs".into()), None);
    let b = Bridge::new(
        "nestlocal",
        "homeassistant",
        "SIM3",
        store.clone(),
        Arc::new(Outdoor::default()),
        Some(live),
        false,
        names,
    );
    if store.get(DEVICE).is_none() {
        store.merge(
            DEVICE,
            &crate::fields! {
                "temperature_scale"=>"C","current_humidity"=>52,"battery_level"=>3.89,"current_version"=>"6.5-14 (sim)",
                "rssi"=>-58,"away_temperature_low"=>16,"away_temperature_low_enabled"=>true,
                "away_temperature_high"=>26,"away_temperature_high_enabled"=>true,
                "has_hot_water_temperature"=>true,"hot_water_temperature"=>60
            },
            0,
            0,
            true,
        );
    }
    store.merge(DEVICE, &crate::fields! {"local_ip"=>ip.to_string()}, 0, 0, true);
    if store.get(SHARED).is_none() {
        store.merge(
            SHARED,
            &crate::fields! {"current_temperature"=>19,"target_temperature"=>20,
            "target_temperature_type"=>"heat","can_heat"=>true,"can_cool"=>true},
            0,
            0,
            true,
        );
    }
    b.opentherm.simulate_water(42.);
    confirm(&b);
    b
}

// nlclient normally acknowledges the new bucket revisions after applying a command.
fn confirm(b: &Bridge) {
    for key in [DEVICE, SHARED] {
        if let Some(obj) = b.store.get(key) {
            b.store.confirm(key, obj.revision);
        }
    }
    update_stages(b);
}

// The virtual plant responds to the confirmed setpoint, including Eco limits.
fn update_stages(b: &Bridge) {
    let Ok(state) = snapshot(b) else { return };
    let (Some(now), Some(target)) = (state["current_temperature"].as_f64(), state["target"].as_f64()) else { return };
    let heat = state["mode"] == "heat" && now < target;
    let cool = state["mode"] == "cool" && now > target;
    if heat != (state["action"] == "heating") || cool != (state["action"] == "cooling") {
        b.store.merge(SHARED, &crate::fields! {"hvac_heater_state"=>heat,"hvac_ac_state"=>cool}, 0, 0, true);
    }
}

fn approach(now: f64, target: f64, step: f64) -> f64 {
    now + (target - now).clamp(-step, step)
}

fn advance_room(b: &Bridge, state: &Value) {
    let now = state["current_temperature"].as_f64().unwrap_or(19.);
    let target = state["target"].as_f64().unwrap_or(now);
    let ambient = 18.;
    let goal = match state["mode"].as_str() {
        Some("heat") => target.max(ambient),
        Some("cool") => target.min(ambient),
        _ => ambient,
    };
    b.store.merge(SHARED, &crate::fields! {"current_temperature"=>approach(now,goal,0.5)}, 0, 0, true);
    update_stages(b);
}

async fn room(b: Arc<Bridge>) {
    loop {
        sleep(Duration::from_secs(8)).await;
        let Ok(state) = snapshot(&b) else { continue };
        advance_room(&b, &state);
        if let (Some(t), Some(set)) = (state["hot_water_temperature"].as_f64(), state[super::WATER].as_f64()) {
            b.opentherm.simulate_water(approach(t, set, 1.));
        }
    }
}

struct Console {
    api: Arc<Api>,
    ip: Ipv4Addr,
    pin: String,
    code: Vec<String>,
    listener: Option<JoinHandle<Result<(), String>>>,
}

impl Console {
    async fn connect(&mut self) -> Result<(), Error> {
        if self.listener.is_none() {
            let tls = self.api.tls()?;
            let listener = TcpListener::bind((self.ip, 8443)).await?;
            self.listener = Some(tokio::spawn(listen(self.api.clone(), listener, tls)));
        }
        Ok(())
    }

    fn renew(&mut self) -> Result<(), Error> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let token = sha256_hex_of(bytes.as_slice())?;
        let payload = format!("unfr0zen://pair?host={}&device=nest&pin={}&token={token}", self.ip, self.pin);
        let mut output = [0; 4096];
        let qr = QrCode::encode_text(
            &payload,
            &mut [0; 4096],
            &mut output,
            QrCodeEcc::Medium,
            Version::MIN,
            Version::MAX,
            None,
            true,
        )
        .map_err(|_| "QR payload too large")?;
        self.code = (0..qr.size())
            .map(|y| (0..qr.size()).map(|x| if qr.get_module(x, y) { '1' } else { '0' }).collect())
            .collect();
        fs::write(self.api.dir.join("pair.sha256"), digest(&token))?;
        *self.api.started.lock().unwrap() = Instant::now();
        Ok(())
    }

    async fn control(&mut self, input: Value) -> Result<Value, Error> {
        let phone = self.api.dir.join("phone.sha256");
        let b = &self.api.bridge;
        if !input.is_null() {
            let obj = input.as_object().filter(|v| v.len() == 1).ok_or("one command required")?;
            let (key, value) = obj.iter().next().unwrap();
            match key.as_str() {
                "online" if value == false => {
                    if let Some(task) = self.listener.take() {
                        task.abort();
                        let _ = task.await;
                    }
                }
                "online" if value == true => self.connect().await?,
                "forget" if value == true => {
                    if phone.exists() {
                        fs::remove_file(&phone)?;
                    }
                    self.renew()?;
                }
                "room" => {
                    let t = value.as_f64().filter(|t| (0.0..=45.0).contains(t)).ok_or("invalid room reading")?;
                    b.store.merge(SHARED, &crate::fields! {"current_temperature"=>t}, 0, 0, true);
                    update_stages(b);
                }
                _ => {
                    let _write = self.api.writing.try_lock()?;
                    command(&snapshot(b).map_err(|s| s.to_string())?, obj).map_err(|s| s.to_string())?;
                    b.apply("simulator", key, value.as_str().ok_or("invalid value")?)?;
                    confirm(b);
                }
            }
        }
        let paired = phone.exists();
        if paired {
            self.code.clear();
        } else if self.code.is_empty() || self.api.started.lock().unwrap().elapsed() >= Duration::from_secs(295) {
            self.renew()?;
        }
        Ok(json!({
            "reading": snapshot(&self.api.bridge).map_err(|s| s.to_string())?,
            "paired": paired,
            "online": self.listener.as_ref().is_some_and(|t| !t.is_finished()),
            "qr": self.code,
        }))
    }
}

async fn page(req: Request<Incoming>, console: Arc<Mutex<Console>>) -> Result<Response<Full<Bytes>>, Infallible> {
    let mut response =
        Response::builder().header("Cache-Control", "no-store").header("X-Frame-Options", "DENY").header(
            "Content-Security-Policy",
            "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none'",
        );
    let body = if req.headers().get("host").is_none_or(|v| v != CONSOLE) {
        response = response.status(StatusCode::FORBIDDEN);
        Bytes::new()
    } else if req.method() == Method::GET && req.uri().path() == "/" {
        response = response.header("content-type", "text/html; charset=utf-8");
        Bytes::from_static(include_bytes!("simulator.html"))
    } else if req.method() == Method::POST
        && req.uri().path() == "/control"
        && req.headers().get("x-simulator").is_some_and(|x| x == "1")
    {
        response = response.header("content-type", "application/json");
        let data = Limited::new(req.into_body(), 1024)
            .collect()
            .await
            .ok()
            .and_then(|b| serde_json::from_slice(&b.to_bytes()).ok());
        let result = match data {
            Some(v) => console.lock().await.control(v).await,
            None => Err("invalid request".into()),
        };
        match result {
            Ok(v) => Bytes::from(v.to_string()),
            Err(e) => {
                response = response.status(StatusCode::BAD_REQUEST);
                Bytes::from(json!({"error":e.to_string()}).to_string())
            }
        }
    } else {
        response = response.status(StatusCode::NOT_FOUND);
        Bytes::new()
    };
    Ok(response.body(Full::new(body)).unwrap())
}

async fn start(ip: Ipv4Addr, dir: &Path) -> Result<(), Error> {
    let web = TcpListener::bind(CONSOLE).await?;
    let live = Liveness::new(Duration::from_secs(300));
    let _active = live.request();
    let b = seed(dir, ip, live.clone());
    let cert = CertificateDer::from_pem_file(dir.join("cert.pem"))?;
    let mut console = Console {
        api: Arc::new(Api::new(b.clone(), live, dir)),
        ip,
        pin: sha256_hex_of(cert.as_ref())?,
        code: vec![],
        listener: None,
    };
    console.connect().await?;
    let console = Arc::new(Mutex::new(console));
    tokio::spawn(b.store.clone().save_changes());
    tokio::spawn(room(b.clone()));
    let (mut changes, subscription) = b.store.subscribe();
    tokio::spawn(async move {
        let _subscription = subscription;
        while let Some(objects) = changes.recv().await {
            for object in objects {
                b.store.confirm(&object.key, object.revision);
            }
            update_stages(&b);
        }
    });
    println!("Virtual Nest 3 at http://{CONSOLE} · phone API on {ip}:8443");
    loop {
        let (tcp, _) = web.accept().await?;
        let console = console.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| page(req, console.clone()));
            let conn =
                hyper::server::conn::http1::Builder::new().serve_connection(hyper_util::rt::TokioIo::new(tcp), service);
            let _ = timeout(Duration::from_secs(30), conn).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn both_sides_see_eco_limits_and_the_preserved_home_target() {
        let dir = tempfile::tempdir().unwrap();
        let live = Liveness::new(Duration::from_secs(300));
        let bridge = seed(dir.path(), Ipv4Addr::new(192, 168, 1, 42), live.clone());
        let mut console = Console {
            api: Arc::new(Api::new(bridge.clone(), live, dir.path())),
            ip: Ipv4Addr::new(192, 168, 1, 42),
            pin: "a".repeat(64),
            code: vec![],
            listener: None,
        };
        bridge.apply("mobile", "target", "23.5").unwrap();
        assert_eq!(snapshot(&bridge).unwrap()["target"].as_f64(), Some(20.0));
        confirm(&bridge);
        let display = console.control(Value::Null).await.unwrap();
        assert_eq!(display["reading"]["target"], 23.5);
        assert_eq!(display["reading"]["action"], "heating");
        let below = console.control(json!({"room":23.0})).await.unwrap();
        assert_eq!(below["reading"]["action"], "heating");
        advance_room(&bridge, &below["reading"]);
        let at_target = console.control(Value::Null).await.unwrap();
        assert_eq!(at_target["reading"]["action"], "idle");
        assert!(display["qr"].as_array().unwrap().len() > 40);
        console.control(json!({"preset":"eco"})).await.unwrap();
        assert_eq!(snapshot(&bridge).unwrap()["target"].as_f64(), Some(16.0));
        assert!(console.control(json!({"target":"25"})).await.is_err());
        console.control(json!({"mode":"cool"})).await.unwrap();
        assert_eq!(snapshot(&bridge).unwrap()["target"].as_f64(), Some(26.0));
        console.control(json!({"preset":"none"})).await.unwrap();
        assert_eq!(snapshot(&bridge).unwrap()["target"], 23.5);
        console.control(json!({"opentherm_hot_water_target":"55"})).await.unwrap();
        assert_eq!(snapshot(&bridge).unwrap()[super::super::WATER].as_f64(), Some(55.0));
    }
}
