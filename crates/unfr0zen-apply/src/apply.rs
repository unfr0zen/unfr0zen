use std::cell::RefCell;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use serde_json::json;
use unfr0zen_core::bundle::{self, Bundle, Settings};
use unfr0zen_core::common::scratch;
use unfr0zen_core::local::LocalVolume;
use unfr0zen_core::{nestlocal, nlclient, setup, Device, Error, Result};

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }
    /// Each line with the seconds since the run started: a host that loses
    /// the unit midway still has a timeline of what arrived.
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let at = STARTED.get_or_init(std::time::Instant::now).elapsed().as_secs_f32();
            eprintln!("{} [{at:.1}s]: {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

static LOGGER: Logger = Logger;
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn main() {
    STARTED.get_or_init(std::time::Instant::now);
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(log::LevelFilter::Info));
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = dispatch(&args) {
        eprintln!("unfr0zen-apply: {error}");
        std::process::exit(1);
    }
}

fn dispatch(args: &[String]) -> Result<()> {
    if args.first().is_some_and(|arg| arg == "check-nlclient") {
        let [_, objects, stock] = args else {
            eprintln!("usage: unfr0zen-apply check-nlclient OBJECT_DIR STOCK");
            std::process::exit(2);
        };
        return check_nlclient(Path::new(objects), Path::new(stock)).map_err(|e| failure(format!("{stock}: {e}")));
    }
    let flag = |name: &str| args.iter().any(|a| a == name);
    let (dry_run, live, remove_bundle) = (flag("--dry-run"), flag("--live"), flag("--remove-bundle"));
    let paths: Vec<&str> = args.iter().map(String::as_str).filter(|a| !a.starts_with("--")).collect();
    if let Some(path) = args.iter().find_map(|a| a.strip_prefix("--entropy=")) {
        credit_entropy(Path::new(path)).map_err(|e| failure(format!("{path}: {e}")))?;
    }
    match paths[..] {
        ["update", bundle] => update(Path::new(bundle)),
        [bundle, options, root, out] => {
            let generation = args.iter().find_map(|a| a.strip_prefix("--device="));
            let paths = (Path::new(bundle), Path::new(options), Path::new(root), Path::new(out));
            run(paths, dry_run, live, remove_bundle, generation)
        }
        _ => {
            eprintln!(
                "usage: unfr0zen-apply BUNDLE OPTIONS ROOT OUT [--dry-run] [--live] [--remove-bundle] [--device=NAME] \
                       [--entropy=FILE] | update BUNDLE | check-nlclient OBJECT_DIR STOCK"
            );
            std::process::exit(2);
        }
    }
}

/// Credits the kernel's pool with the host's random bytes in `path`. An
/// initramfs on the gen 1 and gen 2 (Linux 2.6.37, without getrandom(2))
/// gathers too little entropy for /dev/random to be ready, which the setup's
/// random seed and salts wait for.
#[cfg(target_os = "linux")]
fn credit_entropy(path: &Path) -> Result<()> {
    /// _IOW('R', 0x03, int[2]), from linux/random.h.
    const RNDADDENTROPY: libc::c_int = 0x4008_5203;
    let bytes = fs::read(path)?;
    let mut info = Vec::with_capacity(8 + bytes.len());
    info.extend_from_slice(&((bytes.len() * 8) as i32).to_ne_bytes());
    info.extend_from_slice(&(bytes.len() as i32).to_ne_bytes());
    info.extend_from_slice(&bytes);
    let random = fs::OpenOptions::new().write(true).open("/dev/random")?;
    // SAFETY: info is a struct rand_pool_info: entropy bits, buffer size, then the buffer.
    if unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&random), RNDADDENTROPY as _, info.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn credit_entropy(_: &Path) -> Result<()> {
    Err(failure("crediting entropy needs Linux"))
}

fn failure(message: impl Into<String>) -> Error {
    Error::Device(message.into())
}

fn device(name: &str) -> Result<Device> {
    match name {
        "diamond3" => Ok(Device::Diamond3),
        "onyx" => Ok(Device::Onyx),
        "j49" => Ok(Device::J49),
        "diamond" => Ok(Device::Diamond),
        other => Err(failure(format!("the bundle is for a {other}, which unfr0zen-apply does not set up"))),
    }
}

fn link_screen(
    source: &[u8],
    modern: &[u8],
    compact: Option<&[u8]>,
    sections: &[nlclient::menu::Section],
    remote: bool,
) -> Result<nlclient::builder::Built> {
    let object = if nlclient::legacy_abi(source) {
        compact.ok_or_else(|| failure(format!("bundle: no {}", bundle::SCREEN_LEGACY)))?
    } else {
        modern
    };
    let build = if remote { nlclient::builder::build_remote } else { nlclient::builder::build };
    build(source, object, sections)
}

/// Exercise the device builder and journal on a single stock executable.
fn check_nlclient(objects: &Path, stock: &Path) -> Result<()> {
    use nlclient::menu::Section;
    let source = fs::read(stock)?;
    let compact = nlclient::legacy_abi(&source);
    let modern = fs::read(objects.join("custom-screen.o"))?;
    let legacy = compact.then(|| fs::read(objects.join("custom-screen-legacy.o"))).transpose()?;
    let mut checked = 0;
    for mask in 0..1 << Section::ALL.len() {
        let sections: Vec<_> =
            Section::ALL.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, s)| *s).collect();
        if compact && (sections.contains(&Section::Themes) || sections.len() > Section::LEGACY.len()) {
            continue;
        }
        let built = link_screen(&source, &modern, legacy.as_deref(), &sections, false)
            .map_err(|e| failure(format!("{sections:?}: {e}")))?;
        let patch = nlclient::Patch::parse(&built.journal)?;
        if built.output == source
            || patch.apply(&source, false)? != built.output
            || patch.apply_owned(built.output, true)? != source
        {
            return Err(failure(format!("{sections:?}: patch or undo differs")));
        }
        checked += 1;
    }
    // The Heat Link check silenced, as for a radio nestlocal holds and as for a remote, over each one's screen.
    for remote in [false, true] {
        let built = link_screen(&source, &modern, legacy.as_deref(), &[], remote)?;
        let mut output = built.output.clone();
        nlclient::heat_link::patch(&source, &mut output, remote)
            .map_err(|e| failure(format!("Heat Link check: {e}")))?;
        let patch = nlclient::Patch::parse(&nlclient::Patch::journal(&source, &output)?)?;
        if output == built.output
            || patch.apply(&source, false)? != output
            || patch.apply_owned(output, true)? != source
        {
            return Err(failure("Heat Link check: patch or undo differs"));
        }
    }
    println!("{}: {checked} settings configurations and the Heat Link check passed", stock.display());
    Ok(())
}

/// Runs one of the bundle's scripts from OUT, with the run's details in its environment.
fn script(bundle: &Bundle, name: &str, out: &Path, env: &[(&str, String)]) -> Result<()> {
    script_data(bundle.file(name)?, name, out, env)
}

fn script_data(data: &[u8], name: &str, out: &Path, env: &[(&str, String)]) -> Result<()> {
    let path = out.join(Path::new(name).file_name().unwrap());
    fs::write(&path, data)?;
    log::info!("Running {name}");
    let status = Command::new("sh").arg(&path).envs(env.iter().map(|(k, v)| (*k, v))).status()?;
    if !status.success() {
        return Err(failure(format!("{name} failed ({status})")));
    }
    Ok(())
}

/// The unit's settings, as the last run kept them.
fn read_settings(path: &Path) -> Result<Settings> {
    serde_json::from_slice(&fs::read(path).map_err(|e| failure(format!("{}: {e}", path.display())))?)
        .map_err(|e| failure(format!("{}: {e}", path.display())))
}

/// Checks a new bundle and runs its own engine on the running unit.
fn update(path: &Path) -> Result<()> {
    // A gen 1 or gen 2 gives the update nlclient's memory before either
    // engine reads the bundle: the setup reads, patches and writes nlclient
    // too, and with nlclient's own memory in use the kernel panics on running
    // out (Nest's kernel sets panic_on_oom).
    let target = device(&Bundle::read_manifest(fs::File::open(path)?)?.device)?;
    let nlclient = matches!(target, Device::J49 | Device::Diamond).then(NlclientStopped::stop).transpose()?;
    // This engine keeps only the update's engine, which reads the bundle again.
    let mut bundle = Bundle::read_some(fs::File::open(path)?, |name| name == bundle::APPLY)?;
    device(&bundle.manifest.device)?;
    log::info!("Update to {} for the {}", bundle.manifest.version, bundle.manifest.device);
    let options = Path::new("/").join(setup::RECORD);
    let settings = read_settings(&options)?;
    match bundle.verify(&bundle::verifying_key(bundle::RELEASE_KEY)?) {
        Ok(()) => log::info!("Signed with the release key"),
        Err(error) if settings.unsigned_updates => {
            log::warn!("{error}: installed anyway, as unsigned updates are allowed")
        }
        Err(error) => return Err(failure(format!("{error}: only updates the release key signs install on this unit"))),
    }
    // Going back is refused: an older release, signed as it is, could
    // bring back what a later one fixed. A developer's unit allows it.
    let (installed, new) = (settings.version.as_str(), bundle.manifest.version.as_str());
    match (bundle::is_downgrade(installed, new), bundle::is_downgrade(installed, installed)) {
        (Some(false), _) => {}
        (_, _) if settings.unsigned_updates => {
            log::warn!("{new} over {installed}: installed anyway, as this unit allows it")
        }
        (Some(true), _) => return Err(failure(format!("{new} is older than {installed}, which this unit runs"))),
        // Nothing to compare with: the installed version is not one we order.
        (None, None) => {}
        (None, Some(_)) => return Err(failure(format!("{new} is not a version to compare with {installed}"))),
    }
    let engine =
        bundle.take(bundle::APPLY).map_or_else(|| Err(failure(format!("bundle: no {}", bundle::APPLY))), Ok)?;
    drop(bundle);
    // The run's output, on scratch as tmpfs is the unit's memory: a failed
    // run's stays for its diagnosis until the next update.
    let out = Path::new("/").join(scratch::DIR).join("update-run");
    match fs::remove_dir_all(&out) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let status = run_from_memory(engine, |engine| {
        Command::new(engine).arg(path).arg(&options).arg("/").arg(&out).arg("--live").status()
    })?;
    if !status.success() {
        return Err(failure(format!("the update's engine failed ({status})")));
    }
    let _ = fs::remove_dir_all(&out);
    // The caller restarts the unit into the new setup.
    if let Some(nlclient) = nlclient {
        nlclient.leave_stopped();
    }
    Ok(())
}

/// nlclient stopped while a 64 MB unit (the gen 1 and gen 2) updates itself
/// as it runs. Started again when this is dropped, as the update failed,
/// unless left stopped for the restart into the new setup.
struct NlclientStopped;

impl NlclientStopped {
    /// Fails, nlclient started again, when it does not stop: the update would
    /// run out of memory beside it.
    fn stop() -> Result<NlclientStopped> {
        let stopped = NlclientStopped;
        unmonitor_nlclient()?;
        log::info!("Stopping nlclient with the firmware's shutdown handler");
        let status = Command::new("/etc/init.d/nestlabs").arg("monit_stop").status()?;
        if !status.success() {
            return Err(failure(format!("nlclient's stop handler failed ({status})")));
        }
        // The handler can finish while the kernel is still releasing nlclient.
        for _ in 0..60 {
            let pid = Command::new("pidof").arg("nlclient").output()?;
            match pid.status.code() {
                Some(1) => {
                    log::info!("nlclient stopped for the update");
                    return Ok(stopped);
                }
                Some(0) => std::thread::sleep(std::time::Duration::from_millis(500)),
                _ => return Err(failure(format!("could not check whether nlclient stopped ({})", pid.status))),
            }
        }
        Err(failure("nlclient still runs 30 s after its shutdown handler finished"))
    }

    fn leave_stopped(self) {
        std::mem::forget(self);
    }
}

/// Monit queues actions. Wait for it to release nlclient before running the
/// firmware's stop handler, whose TERM grace period exceeds Monit's timeout.
fn unmonitor_nlclient() -> Result<()> {
    let status = Command::new("monit").args(["unmonitor", "nlclient"]).status()?;
    if !status.success() {
        return Err(failure(format!("monit could not unmonitor nlclient ({status})")));
    }
    for _ in 0..60 {
        let summary = Command::new("monit").arg("summary").output()?;
        if !summary.status.success() {
            return Err(failure(format!("monit could not report its services ({})", summary.status)));
        }
        if nlclient_unmonitored(&String::from_utf8_lossy(&summary.stdout)) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(failure("monit did not release nlclient within 30 s"))
}

fn nlclient_unmonitored(summary: &str) -> bool {
    summary
        .lines()
        .any(|line| line.strip_prefix("Process 'nlclient'").is_some_and(|state| state.trim() == "Not monitored"))
}

impl Drop for NlclientStopped {
    fn drop(&mut self) {
        // monit refuses an action while it is still processing the previous one
        // ("Other action already in progress"): asked again until it takes it.
        for _ in 0..60 {
            if Command::new("monit").args(["start", "nlclient"]).status().is_ok_and(|s| s.success()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        log::error!("monit would not start nlclient again: restart the unit");
    }
}

/// Runs an executable held in memory: /tmp and the unit's other writable
/// places are noexec. run gets the path to execute it by. A kernel without
/// memfd_create (the gen 1's and gen 2's 2.6.37) runs it from beside this
/// engine instead, on their scratch volume, which allows executables. The
/// copy in this process's memory is freed before it runs.
#[cfg(target_os = "linux")]
fn run_from_memory<T>(executable: Vec<u8>, run: impl FnOnce(&str) -> std::io::Result<T>) -> Result<T> {
    use std::io::Write;
    use std::os::fd::FromRawFd;
    // SAFETY: the name is NUL-terminated; a failed call returns -1, checked.
    let fd = unsafe { libc::memfd_create(c"unfr0zen-apply".as_ptr(), 0) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOSYS) {
            return Err(error.into());
        }
        let path = std::env::current_exe()?.with_file_name("unfr0zen-apply.update");
        fs::write(&path, &executable)?;
        drop(executable);
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let ran = run(&path.display().to_string());
        let _ = fs::remove_file(&path);
        return Ok(ran?);
    }
    // SAFETY: fd was just created and nothing else owns it.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    file.write_all(&executable)?;
    drop(executable);
    Ok(run(&format!("/proc/self/fd/{fd}"))?)
}

#[cfg(not(target_os = "linux"))]
fn run_from_memory<T>(_: Vec<u8>, _: impl FnOnce(&str) -> std::io::Result<T>) -> Result<T> {
    Err(failure("updates install on the unit"))
}

/// Where nestlocal.init binds a remote thermostat's generated config over the
/// unit's own, which is the one a live update edits; bound again as the unit
/// restarts into the new setup.
const REMOTE_CONFIG: &str = "/etc/nestlabs/client.config";

/// The generated config taken off the unit's own by a live update; bound
/// again when this is dropped, as the update failed.
struct Unbound;

impl Drop for Unbound {
    fn drop(&mut self) {
        let bound =
            Command::new("mount").args(["-o", "bind", "/var/run/unfr0zen/client.config", REMOTE_CONFIG]).status();
        if !bound.is_ok_and(|status| status.success()) {
            log::error!("could not bind the remote thermostat's {REMOTE_CONFIG} again: restart the unit");
        }
    }
}

/// The 64 MB units and the Thermostat E, whose kernel reserves 32 of its 128 MB,
/// prepare nlclient before loading the installation payload: both at once can
/// run them out of memory.
fn run(
    (bundle_path, options, root, out): (&Path, &Path, &Path, &Path),
    dry_run: bool,
    live: bool,
    remove_bundle: bool,
    generation: Option<&str>,
) -> Result<()> {
    fs::create_dir_all(out)?;
    let mut settings = read_settings(options)?;
    let split = !remove_bundle
        && matches!(
            device(&Bundle::read_manifest(fs::File::open(bundle_path)?)?.device)?,
            Device::J49 | Device::Diamond | Device::Onyx
        );
    let mut bundle = Bundle::read_some(fs::File::open(bundle_path)?, |name| {
        if split {
            matches!(name, bundle::SCREEN | bundle::SCREEN_LEGACY | bundle::RCS_SCREEN | bundle::PRE_SETUP)
        } else {
            settings.wants(name)
        }
    })?;
    if remove_bundle {
        fs::remove_file(bundle_path)?;
    }
    let target = match (device(&bundle.manifest.device)?, generation.map(device).transpose()?) {
        (Device::J49 | Device::Diamond, Some(unit @ (Device::J49 | Device::Diamond))) => unit,
        (bundled, None) => bundled,
        (bundled, Some(unit)) => {
            return Err(failure(format!("the bundle is for a {}, not a {}", bundled.name(), unit.name())))
        }
    };
    log::info!("Bundle {} for the {}", bundle.manifest.version, bundle.manifest.device);
    if live {
        // The unit's settings are the last run's: this run installs this bundle.
        settings.version = bundle.manifest.version.clone();
    }
    // A remote is set up without it where nlclient takes none (setup::prepare_screen).
    let external_temperature =
        settings.external_temperature && !settings.remote && matches!(target, Device::J49 | Device::Diamond);
    let heat_link = setup::silences_heat_link(target, &settings);
    let pki = settings.pki()?;
    let env = [
        ("UNFR0ZEN_ROOT", root.display().to_string()),
        ("UNFR0ZEN_VERSION", bundle.manifest.version.clone()),
        ("UNFR0ZEN_DRY_RUN", if dry_run { "1" } else { "0" }.to_string()),
        ("UNFR0ZEN_LIVE", if live { "1" } else { "0" }.to_string()),
    ];
    script(&bundle, bundle::PRE_SETUP, out, &env)?;

    let mut unbound = None;
    if live && fs::read_to_string("/proc/mounts")?.contains(&format!(" {REMOTE_CONFIG} ")) {
        let status = Command::new("umount").arg(REMOTE_CONFIG).status()?;
        if !status.success() {
            return Err(failure(format!("could not unmount {REMOTE_CONFIG} ({status})")));
        }
        unbound = Some(Unbound);
    }
    let mut volume = if live { LocalVolume::live(root) } else { LocalVolume::new(root) };
    let phoenix = setup::keeps_off_phoenix(target, &mut volume, &settings)?;
    let screen = bundle.take(bundle::SCREEN).ok_or_else(|| failure(format!("bundle: no {}", bundle::SCREEN)))?;
    let screen_legacy = bundle.take(bundle::SCREEN_LEGACY);
    let manifest = RefCell::new(serde_json::Value::Null);
    let build_screen = |source: &[u8], sections: &[nlclient::menu::Section]| -> Result<Vec<u8>> {
        let stock = out.join("nlclient.stock");
        let build = || {
            if external_temperature {
                log::info!("Checking nlclient for the external temperature");
                nlclient::external_temperature::check_stock(source)?;
            }
            // The Heat Link check is patched after the screen: a build it
            // refuses fails here, where its stock executable is saved.
            if heat_link {
                nlclient::heat_link::site(source, settings.remote)?;
            }
            // So are the Display-5 switch to Phoenix and its Heat Link off it.
            if phoenix {
                nlclient::phoenix::site(source)?;
                if !heat_link {
                    nlclient::weave::sites(source)?;
                }
            }
            log::info!("Discovering nlclient ABI and linking unfr0zen's settings screens");
            link_screen(source, &screen, screen_legacy.as_deref(), sections, settings.remote)
        };
        match build() {
            Ok(built) => {
                log::info!("nlclient: {}", built.manifest["status"].as_str().unwrap_or_default());
                *manifest.borrow_mut() = built.manifest;
                Ok(built.journal)
            }
            Err(error) => {
                fs::write(&stock, source)
                    .map_err(|e| failure(format!("{error}; could not save {}: {e}", stock.display())))?;
                Err(error)
            }
        }
    };
    let prepared = if split {
        log::info!("Preparing nlclient before loading installation files");
        let temperature = bundle.take(bundle::RCS_SCREEN).unwrap_or_default();
        let prepared = setup::prepare_screen(&mut volume, target, &settings, true, &temperature, &build_screen)?;
        let install = Bundle::read_some(fs::File::open(bundle_path)?, |name| settings.wants(name))?;
        if install.manifest != bundle.manifest {
            return Err(failure("the bundle changed during screen preparation"));
        }
        bundle = install;
        Some(prepared)
    } else {
        None
    };
    let options = settings.take_options(&mut bundle)?;
    // Setup decides whether nestlocal is written: a run with no integration
    // still rewrites an installed one. Moved out of the bundle, it costs no
    // more memory than a run with an integration.
    let nestlocal_binary = bundle
        .files
        .remove(bundle::NESTLOCAL)
        .map(|(_, data)| data)
        .ok_or_else(|| failure(format!("bundle: no {}", bundle::NESTLOCAL)))?;
    let post_setup = bundle.file(bundle::POST_SETUP)?.to_vec();
    drop(bundle);
    let mut new_pki = || match &pki {
        Some(pki) => Ok(pki.clone()),
        None => nestlocal::generate_pki(),
    };
    let changes = setup::set_up_with_screen(
        &mut volume,
        target,
        options,
        nestlocal_binary,
        &mut new_pki,
        dry_run,
        |volume, options| match prepared {
            Some(screen) => Ok(screen),
            None => setup::prepare_screen(
                volume,
                target,
                &settings,
                options.theme.is_some(),
                &options.external_temperature_screen,
                &build_screen,
            ),
        },
    )?;
    let result = json!({
        "changes": changes.iter().map(|c| json!({"name": c.name, "action": c.action, "old": c.old, "new": c.new}))
            .collect::<Vec<_>>(),
        "nlclient": manifest.into_inner(),
    });
    fs::write(out.join("result.json"), format!("{result:#}\n"))?;
    log::info!(
        "{} changes{}",
        changes.len(),
        if dry_run { " (dry run: nothing written)" } else { ", verified on flash" }
    );
    if !dry_run {
        // A firmware update replaces the renderer, not the user's themes.
        // The restart that follows is no crash: reset the renderer's guard.
        match fs::remove_file(root.join(scratch::THEME_GUARD)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut env = env.to_vec();
        env.push(("UNFR0ZEN_CHANGES", changes.len().to_string()));
        script_data(&post_setup, bundle::POST_SETUP, out, &env)?;
        // The caller restarts the unit into the new setup.
        std::mem::forget(unbound);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::nlclient_unmonitored;

    #[test]
    fn waits_for_monit_to_release_nlclient() {
        assert!(!nlclient_unmonitored(
            "Process 'nestlocal'   Not monitored\nProcess 'nlclient'    Running - unmonitor pending"
        ));
        assert!(nlclient_unmonitored("Process 'nestlocal'    Running\nProcess 'nlclient'    Not monitored\n"));
    }
}
