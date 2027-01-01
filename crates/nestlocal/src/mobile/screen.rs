//! Pairing requests originate only in the local settings UI. The QR and
//! its verifier live only for this screen, never in the persistent store.
use super::{digest, listen, pair, sha256_hex_of, Api, Bridge, Liveness, Status};
use crate::matter::timer::since_boot;
use crate::nlclient::{eventlog, settings_ui as ui};
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use rustls::pki_types::{pem::PemObject, CertificateDer};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};

// Version 10 has 57 modules. With the four-module border on each side,
// gen 3 fits four pixels per module and older displays fit two.
const PHONE_QR_SLOT: usize = 260;
const WINDOW: Duration = Duration::from_secs(300);
type Error = Box<dyn std::error::Error + Send + Sync>;

pub(super) fn secret() -> Result<String, Error> {
    let mut random = [0; 32];
    getrandom::fill(&mut random).map_err(|e| e.to_string())?;
    Ok(sha256_hex_of(random.as_slice())?)
}

pub(super) fn encode<T>(
    ip: Ipv4Addr,
    pin: &str,
    token: &str,
    render: impl FnOnce(&QrCode<'_>) -> T,
) -> Result<T, Error> {
    let payload = format!("unfr0zen://pair?host={ip}&device=nest&pin={pin}&token={token}");
    let mut output = [0; 4096];
    let qr = QrCode::encode_text(
        &payload,
        &mut [0; 4096],
        &mut output,
        QrCodeEcc::Medium,
        Version::new(10),
        Version::MAX,
        None,
        true,
    )
    .map_err(|_| "QR payload too large")?;
    Ok(render(&qr))
}

fn save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("partial");
    let mut f = fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(tmp, path)
}

/// The phone pins the certificate itself. Reuse it across address changes
/// and never silently issue a different one for an already paired phone.
fn identity(dir: &Path, ip: Ipv4Addr) -> Result<String, Error> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let cert = dir.join("cert.pem");
    if !cert.exists() {
        if dir.join("phone.sha256").exists() {
            return Err("missing paired certificate".into());
        }
        let keys = rcgen::generate_simple_self_signed(vec![ip.to_string()])?;
        save(&dir.join("key.pem"), keys.signing_key.serialize_pem().as_bytes())?;
        save(&cert, keys.cert.pem().as_bytes())?;
    }
    Ok(sha256_hex_of(CertificateDer::from_pem_file(cert)?.as_ref())?)
}

pub(super) struct Window {
    hash: String,
    // The five-minute window includes time the thermostat spends asleep.
    expires: Duration,
    replace: bool,
}

impl Api {
    fn open_window(&self, ip: Ipv4Addr, pin: &str, replace: bool, token: &str) -> Result<Vec<u8>, Error> {
        let png =
            encode(ip, pin, token, |qr| ui::qr_png(PHONE_QR_SLOT, qr.size() as u32, |x, y| qr.get_module(x, y)))??;
        let mut window = self.window.lock().unwrap();
        if !replace && self.dir.join("phone.sha256").exists() {
            return Err("already paired".into());
        }
        // Retire any terminal code before showing the on-device code.
        // Otherwise cancelling this window could make the old code valid again.
        let old = self.dir.join("pair.sha256");
        if old.exists() {
            fs::remove_file(old)?;
        }
        *window = Some(Window { hash: digest(token), expires: since_boot() + WINDOW, replace });
        Ok(png)
    }

    pub(super) fn redeem(&self, token: &str) -> Result<Value, Status> {
        let mut window = self.window.lock().unwrap();
        if let Some(active) = window.as_ref() {
            let path = self.dir.join("phone.sha256");
            if since_boot() >= active.expires
                || token.len() != 64
                || active.hash != digest(token)
                || (!active.replace && path.exists())
            {
                return Err(Status::UNAUTHORIZED);
            }
            // Replace the previous token only once the new phone has scanned.
            let phone = secret().map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
            save(&path, digest(&phone).as_bytes()).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
            *window = None;
            return Ok(json!({"token":phone}));
        }
        // Compatibility with terminal provisioning and the desktop simulator.
        if self.started.lock().unwrap().elapsed() < WINDOW {
            return pair(&self.dir, token);
        }
        Err(Status::UNAUTHORIZED)
    }

    async fn listener(self: &Arc<Self>, task: &mut Option<JoinHandle<()>>) -> Result<(), Error> {
        if task.as_ref().is_some_and(|t| !t.is_finished()) {
            return Ok(());
        }
        let tls = self.tls()?;
        let socket = TcpListener::bind("0.0.0.0:8443").await?;
        let api = self.clone();
        *task = Some(tokio::spawn(async move {
            if let Err(e) = listen(api, socket, tls).await {
                crate::logf!("mobile: {e}");
            }
        }));
        Ok(())
    }
}

fn address(iface: &str) -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs().ok()?.into_iter().find_map(|i| match i.addr {
        if_addrs::IfAddr::V4(v) if i.name == iface && v.ip.is_private() => Some(v.ip),
        _ => None,
    })
}

fn publish_pairing(api: &Api) {
    let yes = api.dir.join("phone.sha256").is_file();
    let _ = ui::publish("phone.paired", if yes { b"1" } else { b"0" });
}

fn clear(api: &Api, status: &str) {
    *api.window.lock().unwrap() = None;
    let _ = fs::remove_file(Path::new(ui::DIR).join("phone.png"));
    ui::status("phone", status);
}

async fn open(api: &Arc<Api>, listener: &mut Option<JoinHandle<()>>, ip: Ipv4Addr, replace: bool) -> Result<(), Error> {
    let pin = identity(&api.dir, ip)?;
    api.listener(listener).await?;
    let png = api.open_window(ip, &pin, replace, &secret()?)?;
    // nlclient loads the image as soon as it sees the "Scan " status.
    // Publish the complete PNG first, even when replacing an earlier code.
    ui::publish("phone.png", &png)?;
    ui::publish("phone.status", b"Scan with unfr0zen on your iPhone.")?;
    Ok(())
}

pub fn start(
    bridge: Arc<Bridge>,
    live: Arc<Liveness>,
    iface: String,
    matter: bool,
    mut boiler: Option<(PathBuf, PathBuf)>,
) {
    let api = Arc::new(Api::new(bridge, live, Path::new(super::DIR)));
    let (send, mut requests) = tokio::sync::mpsc::unbounded_channel();
    ui::follow("phone.request", Duration::from_secs(2), move |text| {
        if text.is_none() {
            return;
        }
        let dir = Path::new(ui::DIR);
        // Claim the request by name. A later Cancel can then occupy
        // phone.request without being deleted when we finish this one.
        let taken = dir.join("phone.taken");
        if fs::rename(dir.join("phone.request"), &taken).is_err() {
            return;
        }
        // A service restart can leave an old request in /var/run. Treat
        // stale or unreadable requests as cancellation, never as permission to pair.
        let command = fs::metadata(&taken)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .filter(|age| *age <= Duration::from_secs(10))
            .and_then(|_| fs::read_to_string(&taken).ok())
            .unwrap_or_default();
        let _ = fs::remove_file(taken);
        let _ = send.send(command);
    });
    tokio::spawn(async move {
        let iface = if iface.is_empty() { "wlan0" } else { &iface };
        let mut listener = None;
        let mut active = None;
        publish_pairing(&api);
        if super::configured() {
            if let Err(e) = api.listener(&mut listener).await {
                crate::logf!("mobile: {e}");
            }
            if let Err(e) = crate::matter::wake_patterns::write(super::WAKE) {
                crate::logf!("mobile wake: {e}");
            }
        }
        loop {
            // Redemption clears the window from an HTTPS task without
            // sending a UI request. Poll only while a code is on screen.
            let command = if active.is_some() {
                tokio::time::timeout(Duration::from_secs(1), requests.recv()).await.ok()
            } else {
                Some(requests.recv().await)
            };
            // Close the old window before acknowledging a cancellation or a new request.
            // A successful scan can race with the user pressing Back.
            if let Some((ip, _)) = &active {
                let mut window = api.window.lock().unwrap();
                let status = match window.as_ref() {
                    None => {
                        publish_pairing(&api);
                        if !matter {
                            if let Err(e) = crate::matter::wake_patterns::write(super::WAKE) {
                                crate::logf!("mobile wake: {e}");
                            }
                        }
                        if let Some((settings, log)) = boiler.take() {
                            api.bridge.opentherm.settings(settings);
                            eventlog::watch(vec![api.bridge.opentherm.clone()], log);
                        }
                        "iPhone paired"
                    }
                    Some(_) if command.is_some() => "Pairing cancelled.",
                    Some(w) if since_boot() >= w.expires => "Code expired. Open Pair iPhone again.",
                    _ if address(iface) != Some(*ip) => "Wi-Fi changed. Open Pair iPhone again.",
                    _ => continue,
                };
                *window = None;
                drop(window);
                clear(&api, status);
                active = None;
            }
            if let Some(Some(command)) = command {
                if matches!(command.as_str(), "P" | "R") {
                    publish_pairing(&api);
                    clear(&api, "Opening pairing...");
                    if let Some(ip) = address(iface) {
                        match open(&api, &mut listener, ip, command == "R").await {
                            Ok(()) => active = Some((ip, crate::system::wifi::need())),
                            Err(e) => {
                                crate::logf!("mobile: {e}");
                                clear(&api, "Pairing unavailable. Try again.");
                            }
                        }
                    } else {
                        clear(&api, "Connect to Wi-Fi first.");
                    }
                }
            } else if command.is_some() {
                return;
            }
            if active.is_none() && !super::configured() {
                if let Some(task) = listener.take() {
                    task.abort();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thermostat::bridge::tests::test_bridge;

    #[test]
    fn screen_code_pins_the_persistent_identity_and_replaces_only_after_redemption() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("mobile");
        let ip = Ipv4Addr::new(10, 0, 0, 1);
        let pin = identity(&dir, ip).unwrap();
        let api = Api::new(test_bridge(), Liveness::new(WINDOW), &dir);
        api.tls().unwrap();
        assert_eq!(pin, identity(&dir, Ipv4Addr::new(10, 0, 0, 3)).unwrap());
        assert_eq!(fs::metadata(dir.join("key.pem")).unwrap().permissions().mode() & 0o777, 0o600);
        let token = secret().unwrap();
        let image = api.open_window(ip, &pin, false, &token).unwrap();
        assert!(!dir.join("pair.sha256").exists());
        let reader = png::Decoder::new(io::Cursor::new(image)).read_info().unwrap();
        assert_eq!(reader.info().width, reader.info().height);
        assert_eq!(reader.info().width, 260);
        assert_eq!(api.redeem(&secret().unwrap()), Err(Status::UNAUTHORIZED));
        let result = api.redeem(&token).unwrap();
        assert_eq!(api.redeem(&token), Err(Status::UNAUTHORIZED));
        let old = result["token"].as_str().unwrap();
        let phone = dir.join("phone.sha256");
        assert!(super::super::matches_file(&phone, old));
        let code = secret().unwrap();
        assert!(api.open_window(ip, &pin, false, &code).is_err());
        api.open_window(ip, &pin, true, &code).unwrap();
        api.window.lock().unwrap().take();
        assert_eq!(api.redeem(&code), Err(Status::UNAUTHORIZED));
        api.open_window(ip, &pin, true, &code).unwrap();
        api.window.lock().unwrap().as_mut().unwrap().expires = Duration::ZERO;
        assert_eq!(api.redeem(&code), Err(Status::UNAUTHORIZED));
        assert!(super::super::matches_file(&phone, old));
        api.open_window(ip, &pin, true, &code).unwrap();
        let new = api.redeem(&code).unwrap();
        assert!(!super::super::matches_file(&phone, old));
        assert!(super::super::matches_file(&phone, new["token"].as_str().unwrap()));
    }

    #[test]
    fn phone_qr_fits_native_slot_at_maximum_private_address_length() {
        let png = encode(Ipv4Addr::new(192, 168, 100, 200), &"a".repeat(64), &"b".repeat(64), |qr| {
            ui::qr_png(PHONE_QR_SLOT, qr.size() as u32, |x, y| qr.get_module(x, y))
        })
        .unwrap()
        .unwrap();
        let reader = png::Decoder::new(io::Cursor::new(&png)).read_info().unwrap();
        assert_eq!(reader.info().width, 260);
        if let Some(path) = std::env::var_os("NEST_TEST_PHONE_PNG") {
            fs::write(path, png).unwrap();
        }
    }
}
