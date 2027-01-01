//! Small local file protocol with the injected native settings screen.
//! /var/run is ephemeral: requests and pairing credentials never survive boot.
use std::path::Path;

pub const DIR: &str = "/var/run/unfr0zen";

pub fn publish(name: &str, data: &[u8]) -> std::io::Result<()> {
    let path = Path::new(DIR).join(name);
    let temporary = Path::new(DIR).join(format!("{name}.partial"));
    // nlclient renders this on the physical display; pairing credentials
    // and commands remain accessible only to root.
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&temporary)?;
    file.write_all(data)?;
    drop(file);
    std::fs::rename(temporary, path)
}

pub fn status(protocol: &str, text: &str) {
    if let Err(e) = publish(&format!("{protocol}.status"), text.as_bytes()) {
        crate::logf!("settings UI: {e}");
    }
}

/// Seconds a display wake request stays current (custom_screen.c's
/// WAKE_EXPIRY): a later bucket commit does not light the display for it.
const WAKE_EXPIRY: u32 = 10;

/// Asks nlclient to light the display, as for a command from Home
/// Assistant: it takes the request at its next bucket commit.
pub fn request_wake() -> std::io::Result<()> {
    let expires = chrono::Utc::now().timestamp() as u32 + WAKE_EXPIRY;
    publish("display.request", &expires.to_le_bytes())
}

pub fn take_request(protocol: &str) -> bool {
    take_request_age(protocol).is_some()
}

pub fn take_request_age(protocol: &str) -> Option<std::time::Duration> {
    let path = Path::new(DIR).join(format!("{protocol}.request"));
    let age = std::fs::metadata(&path).ok()?.modified().ok().and_then(|time| time.elapsed().ok()).unwrap_or_default();
    std::fs::remove_file(path).ok()?;
    Some(age)
}

/// Claims one complete, current command from the physical screen. Renaming
/// before reading prevents a later request from being removed with this one.
pub fn take_schedule_request() -> Option<(String, String)> {
    take_schedule_request_in(Path::new(DIR))
}

fn take_schedule_request_in(dir: &Path) -> Option<(String, String)> {
    let taken = dir.join("schedule.taken");
    std::fs::rename(dir.join("schedule.request"), &taken).ok()?;
    let request = (|| {
        let age = std::fs::metadata(&taken).ok()?.modified().ok()?.elapsed().ok()?;
        if age > std::time::Duration::from_secs(10) {
            return None;
        }
        let text = std::fs::read_to_string(&taken).ok()?;
        parse_schedule_request(&text)
    })();
    let _ = std::fs::remove_file(taken);
    request
}

fn parse_schedule_request(text: &str) -> Option<(String, String)> {
    let (name, value) = text.trim().split_once(' ')?;
    let valid = match name {
        "schedule_enabled" | "hold" => matches!(value, "ON" | "OFF"),
        "hold_duration" => value.parse::<u16>().is_ok_and(|minutes| (1..=1440).contains(&minutes)),
        _ => false,
    };
    valid.then(|| (name.to_owned(), value.to_owned()))
}

pub fn init(matter: bool, zigbee: bool, doom: bool, theme: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(DIR)?;
    std::fs::set_permissions(DIR, std::fs::Permissions::from_mode(0o700))?;
    // Publish configured features independently of service/radio readiness.
    let features = (matter as u8) | ((zigbee as u8) << 1) | ((doom as u8) << 2) | ((theme as u8) << 3);
    publish("features", format!("{features:x}").as_bytes())?;
    publish_activity_icons()?;
    for name in [
        "phone.request",
        "phone.taken",
        "phone.png",
        "phone.png.partial",
        "phone.status",
        "phone.paired",
        "display.request",
        "display.taken",
        "matter.request",
        "matter-reset.request",
        "matter-cancel.request",
        "zigbee.request",
        "doom.request",
        "theme.request",
        "schedule.request",
        "schedule.request.tmp",
        "schedule.taken",
        "schedule.status",
        "schedule.status.partial",
        "matter.code",
        "matter.png",
        "matter.paired",
    ] {
        let _ = std::fs::remove_file(Path::new(DIR).join(name));
    }
    status("matter", if matter { "Starting Matter..." } else { "Matter not enabled" });
    status("zigbee", if zigbee { "Starting Zigbee..." } else { "Zigbee not enabled" });
    status("doom", if doom { "Ready" } else { "Unavailable" });
    Ok(())
}

pub fn matter_codes(
    comm: &rs_matter::BasicCommData,
    product: u16,
    capabilities: rs_matter::pairing::DiscoveryCapabilities,
) -> Result<(), String> {
    let (png_bytes, code) = encode_matter_codes(comm, product, capabilities)?;
    publish("matter.png", &png_bytes).map_err(|e| e.to_string())?;
    publish("matter.code", code.as_bytes()).map_err(|e| e.to_string())
}

/// A length of the gen 3's 480-pixel settings screen, on this unit's display.
fn scaled(length: usize) -> usize {
    length * crate::device::current().display / 480
}

// Eight small frames rendered through nlclient's native PNG API. Keeping the
// animation in the view avoids coupling UI refresh to radio/commissioning waits.
fn publish_activity_icons() -> std::io::Result<()> {
    let size = scaled(56);
    let (centre, orbit, dot_radius) = (size as f64 / 2.0, size as f64 * 20.0 / 56.0, size as f64 * 4.0 / 56.0);
    for frame in 0..8 {
        let mut rgba = vec![0u8; size * size * 4];
        for dot in 0..8 {
            let angle = dot as f64 * std::f64::consts::TAU / 8.0;
            let cx = centre + angle.sin() * orbit;
            let cy = centre - angle.cos() * orbit;
            let alpha = 64 + ((dot + 8 - frame) % 8) * 27;
            for y in 0..size {
                for x in 0..size {
                    if (x as f64 - cx).powi(2) + (y as f64 - cy).powi(2) <= dot_radius.powi(2) {
                        rgba[(y * size + x) * 4..(y * size + x) * 4 + 4].copy_from_slice(&[0, 174, 239, alpha as u8]);
                    }
                }
            }
        }
        let mut data = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut data, size as u32, size as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header()?;
            writer.write_image_data(&rgba)?;
        }
        publish(&format!("activity-{frame}.png"), &data)?;
    }
    Ok(())
}

fn encode_matter_codes(
    comm: &rs_matter::BasicCommData,
    product: u16,
    capabilities: rs_matter::pairing::DiscoveryCapabilities,
) -> Result<(Vec<u8>, String), String> {
    use rs_matter::pairing::qr::{no_optional_data, CommFlowType, Qr, QrPayload};
    // User intent: the unit advertises only once its settings menu opens pairing.
    let payload = QrPayload::new(
        capabilities,
        CommFlowType::UserIntent,
        comm.clone(),
        crate::update::package::VENDOR,
        product,
        "",
        no_optional_data,
    );
    let mut text_buf = [0u8; 256];
    let (text, _) = payload.as_str(&mut text_buf).map_err(|e| e.to_string())?;
    let mut temporary = [0u8; 4096];
    let mut encoded = [0u8; 4096];
    let qr = Qr::compute(text, &mut temporary, &mut encoded).map_err(|e| e.to_string())?;
    Ok((qr_png(192, qr.size(), |x, y| qr.get_module(x, y))?, comm.compute_pretty_pairing_code().to_string()))
}

pub fn qr_png(slot: usize, width: u32, dark: impl Fn(i32, i32) -> bool) -> Result<Vec<u8>, String> {
    // Four modules of quiet zone, integral scaling. Slots use gen 3 pixels.
    let modules = width + 8;
    let scale = scaled(slot) as u32 / modules;
    if scale == 0 {
        return Err("QR exceeds display slot".into());
    }
    let size = modules * scale;
    let pixels: Vec<u8> = (0..size)
        .flat_map(|y| {
            let dark = &dark;
            (0..size).map(move |x| {
                let mx = (x / scale) as i32 - 4;
                let my = (y / scale) as i32 - 4;
                if mx >= 0 && my >= 0 && mx < width as i32 && my < width as i32 && dark(mx, my) {
                    0
                } else {
                    255
                }
            })
        })
        .collect();
    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, size, size);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&pixels).map_err(|e| e.to_string())?;
    }
    Ok(png_bytes)
}

/// Calls `f` with the text of the file `name` nlclient writes in DIR (none
/// while there is none): at once, whenever a file there is written or
/// renamed into place, and at least every `poll`, on a thread of its own.
pub fn follow(name: &str, poll: std::time::Duration, f: impl FnMut(Option<&str>) + Send + 'static) {
    follow_in(Path::new(DIR), name, poll, f);
}

fn follow_in(dir: &Path, name: &str, poll: std::time::Duration, mut f: impl FnMut(Option<&str>) + Send + 'static) {
    let (dir, path) = (dir.to_path_buf(), dir.join(name));
    std::thread::spawn(move || {
        let mut writes = Writes::new();
        loop {
            // Watched before it is read: a write in between ends the wait.
            writes.watch(&dir);
            f(std::fs::read_to_string(&path).ok().as_deref());
            writes.wait(poll);
        }
    });
}

/// The files written in a directory, through inotify: a wait ends at the
/// next one. Without inotify, or while the directory is missing, a wait is
/// the whole poll.
#[cfg(target_os = "linux")]
struct Writes {
    inotify: Option<std::os::fd::OwnedFd>,
    watching: bool,
}

#[cfg(target_os = "linux")]
impl Writes {
    fn new() -> Self {
        use std::os::fd::FromRawFd;
        // SAFETY: inotify_init1 takes only flags.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        // SAFETY: a descriptor inotify_init1 made, owned from here on.
        Writes { inotify: (fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }), watching: false }
    }

    /// Watches `dir`, unless it does already or cannot.
    fn watch(&mut self, dir: &Path) {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let (Some(inotify), false) = (&self.inotify, self.watching) else {
            return;
        };
        let Ok(dir) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: inotify's descriptor, and dir a valid C string.
        self.watching = unsafe {
            libc::inotify_add_watch(inotify.as_raw_fd(), dir.as_ptr(), libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO)
        } >= 0;
    }

    /// Until the next write while watching; at most `poll`.
    fn wait(&self, poll: std::time::Duration) {
        use std::os::fd::AsRawFd;
        let fd = match &self.inotify {
            Some(inotify) if self.watching => inotify.as_raw_fd(),
            _ => return std::thread::sleep(poll),
        };
        let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: ready is one pollfd, valid for the call.
        unsafe { libc::poll(&mut ready, 1, poll.as_millis().min(i32::MAX as u128) as i32) };
        let mut events = [0u8; 4096];
        // SAFETY: events is writable for its length; fd does not block.
        while unsafe { libc::read(fd, events.as_mut_ptr().cast(), events.len()) } > 0 {}
    }
}

#[cfg(not(target_os = "linux"))]
struct Writes;

#[cfg(not(target_os = "linux"))]
impl Writes {
    fn new() -> Self {
        Writes
    }

    fn watch(&mut self, _dir: &Path) {}

    fn wait(&self, poll: std::time::Duration) {
        std::thread::sleep(poll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rs_matter::{
        sc::pase::{Spake2pVerifierPassword, Spake2pVerifierPasswordRef},
        BasicCommData,
    };

    #[test]
    fn schedule_requests_are_explicit_and_duration_is_bounded() {
        for text in [
            "schedule_enabled ON",
            "schedule_enabled OFF",
            "hold ON",
            "hold OFF",
            "hold_duration 1",
            "hold_duration 1440",
        ] {
            assert!(parse_schedule_request(text).is_some(), "{text}");
        }
        for text in [
            "schedule_enabled toggle",
            "hold",
            "hold ON OFF",
            "hold_duration 0",
            "hold_duration 1441",
            "hold_duration -1",
            "hold_duration 65536",
            "unknown ON",
        ] {
            assert!(parse_schedule_request(text).is_none(), "{text}");
        }
    }

    #[test]
    fn schedule_request_is_consumed_once_and_stale_requests_are_discarded() {
        let dir = std::env::temp_dir().join(format!("nestlocal-schedule-request-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("schedule.request");
        std::fs::write(&path, "hold ON").unwrap();
        assert_eq!(take_schedule_request_in(&dir), Some(("hold".into(), "ON".into())));
        assert!(take_schedule_request_in(&dir).is_none());
        std::fs::write(&path, "hold OFF").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(11);
        file.set_times(std::fs::FileTimes::new().set_modified(stale)).unwrap();
        assert!(take_schedule_request_in(&dir).is_none());
        assert!(!path.exists());
        assert!(!dir.join("schedule.taken").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn qr_png_and_manual_code_follow_configured_credentials() {
        for (pin, discriminator) in [(20202021u32, 0u16), (34567890, 3840)] {
            let comm = BasicCommData {
                password: Spake2pVerifierPassword::new_from_ref(Spake2pVerifierPasswordRef::new(&pin.to_le_bytes())),
                discriminator,
            };
            let (png, code) =
                encode_matter_codes(&comm, 0x8001, rs_matter::pairing::DiscoveryCapabilities::IP).unwrap();
            assert_eq!(code, comm.compute_pretty_pairing_code().as_str());
            let mut reader = png::Decoder::new(std::io::Cursor::new(png.as_slice())).read_info().unwrap();
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut pixels).unwrap();
            assert_eq!(info.width, info.height);
            assert!(info.width <= 192);
            assert_eq!(info.color_type, png::ColorType::Grayscale);
            assert!(pixels.contains(&0));
            assert!(pixels[..info.width as usize * 4].iter().all(|p| *p == 255));
            // Finder patterns seven modules wide in three corners, inside a
            // quiet zone of four modules on every side.
            let width = info.width as usize;
            let dark = |x: usize, y: usize| pixels[y * width + x] == 0;
            let top = (0..width).find(|&y| (0..width).any(|x| dark(x, y))).unwrap();
            let bottom = (0..width).rev().find(|&y| (0..width).any(|x| dark(x, y))).unwrap();
            let left = (0..width).find(|&x| dark(x, top)).unwrap();
            let right = (0..width).rev().find(|&x| dark(x, top)).unwrap();
            let finder = (left..width).take_while(|&x| dark(x, top)).count();
            assert_eq!(top, left);
            assert_eq!(finder * 4, left * 7, "finder {finder} px, quiet zone {left} px");
            assert_eq!((width - 1 - right, width - 1 - bottom), (left, left));
            assert_eq!(width % (left / 4), 0);
            if let Ok(dir) = std::env::var("NLCLIENT_TEST_ARTIFACTS") {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(Path::new(&dir).join("matter.png"), &png).unwrap();
                std::fs::write(Path::new(&dir).join("matter.code"), &code).unwrap();
            }
        }
    }

    /// The string literals in each `settings_ui::status(...)` call after the
    /// protocol, and in `Outcome::status`, skipping format strings.
    fn status_texts(source: &str) -> Vec<String> {
        let mut texts = Vec::new();
        for start in source
            .match_indices("settings_ui::status(")
            .map(|(at, _)| at)
            .chain(source.match_indices("pub fn status(self) -> &'static str {").map(|(at, _)| at))
        {
            let (mut depth, mut literal, mut text, mut index, mut escaped) = (0, false, String::new(), 0, false);
            for c in source[start..].chars() {
                if literal {
                    if escaped {
                        text.push(c);
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        literal = false;
                        if index > 0 && !text.contains('{') {
                            texts.push(std::mem::take(&mut text));
                        }
                        text.clear();
                        index += 1;
                    } else {
                        text.push(c);
                    }
                    continue;
                }
                match c {
                    '"' => literal = true,
                    '(' | '{' => depth += 1,
                    ')' | '}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        texts
    }

    #[test]
    fn every_menu_status_has_a_translation_catalog_entry() {
        // custom_screen.c translates a status by its exact English text.
        let catalog = include_str!("../../../../platform/common/nlclient/src/locales/en.inc");
        let mut checked = 0;
        for source in
            [include_str!("../matter/mod.rs"), include_str!("../matter/attempt.rs"), include_str!("../zigbee/mod.rs")]
        {
            for text in status_texts(source) {
                assert!(catalog.contains(&format!("\"{text}\")")), "{text:?} is not in en.inc");
                checked += 1;
            }
        }
        assert!(checked >= 15, "found only {checked} statuses");
        for error in [
            "set the unit's clock before starting a timed hold",
            "a timed hold needs a saved schedule to resume",
            "timed holds require a supported wake alarm",
        ] {
            assert!(include_str!("../thermostat/schedule_control.rs").contains(&format!("\"{error}\"")));
            assert!(catalog.contains(&format!("\"{error}\"")), "{error:?} is not in en.inc");
        }
        assert!(catalog.contains("\"Pairing... %us remaining\""));
        assert!(include_str!("../zigbee/mod.rs").contains("\"Pairing... {seconds}s remaining\""));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_followed_file_is_read_as_soon_as_it_is_written_or_renamed_into_place() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        follow_in(dir.path(), "screen.state", Duration::from_secs(60), move |text| {
            let _ = tx.send(text.map(str::to_owned));
        });
        let next = || rx.recv_timeout(Duration::from_secs(2)).expect("read within 2 s, not at the 60 s poll");
        assert_eq!(next(), None, "no file yet");
        std::fs::write(dir.path().join("screen.state"), "auto").unwrap();
        assert_eq!(next().as_deref(), Some("auto"), "written in place");
        std::fs::write(dir.path().join("screen.state.new"), "38").unwrap();
        assert_eq!(next().as_deref(), Some("auto"), "another file written there");
        std::fs::rename(dir.path().join("screen.state.new"), dir.path().join("screen.state")).unwrap();
        assert_eq!(next().as_deref(), Some("38"), "renamed into place");
    }
}
