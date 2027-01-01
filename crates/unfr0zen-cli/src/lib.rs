//! unfr0zen: recover a Nest over USB, set up its selected root volume, and
//! verify the USB root shell; or back up, verify and restore its whole NAND.
//! The terminal front end over unfr0zen-host, which the unfr0zen executable
//! runs when it is given arguments on Linux and macOS.

mod sensors;
mod ui;

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory, Parser, Subcommand};
use unfr0zen_host::common::boot;
use unfr0zen_host::flow::default_data_dir;
use unfr0zen_host::j49::stock;
use unfr0zen_host::nand::{self, Job};
use unfr0zen_host::update;
use unfr0zen_host::{init_logging, log_path, mask_url, run, set_selection, CancelFlag, Config, Device, SetupInputs};

use ui::TerminalProgress;

fn help_styles() -> clap::builder::Styles {
    use clap::builder::styling::RgbColor;
    let heading = RgbColor(129, 206, 250).on_default().bold();
    let literal = RgbColor(225, 235, 239).on_default().bold();
    clap::builder::Styles::styled().header(heading).usage(heading).literal(literal)
}

#[derive(Parser, Debug)]
#[command(name = "unfr0zen", version = env!("UNFR0ZEN_BUILD_VERSION"), styles = help_styles(), about = "Root and free a Nest Learning Thermostat over USB.\n\n\
    Without a command: set up the root volume the unit boots (root0 or root1), then boot it. Nothing else on the NAND \
    is written, unless a gen 1 or gen 2 on outdated Nest software takes the update offered first.", args_conflicts_with_subcommands = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// seconds to wait after the front button prompt
    #[arg(long, alias = "wait-sdp", default_value_t = 120, global = true)]
    wait_usb: u64,
    /// seconds to wait for the app root shell
    #[arg(long, default_value_t = 180)]
    wait_shell: u64,
    /// run record directory (default: the runs folder in unfr0zen's data directory)
    #[arg(long)]
    work_dir: Option<PathBuf>,
    /// gen 1 and gen 2: set up FILE, a raw NAND image (2112-byte pages), in place instead of a unit
    #[arg(long, value_name = "FILE")]
    nand_image: Option<PathBuf>,
    /// the unit's generation (default: identified on USB, or from the NAND's U-Boot environment in USB download mode)
    #[arg(long, global = true, value_parser = parse_device, value_name = "diamond|j49|diamond3|onyx")]
    device: Option<Device>,
    /// sync time from HOST instead of time.nest.com (default pool.ntp.org)
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "HOST", help_heading = "Root filesystem options")]
    ntp_server: Option<String>,
    /// root's password for the USB shell and SSH (default: unfr0zen)
    #[arg(long, value_name = "PASSWORD", help_heading = "Root filesystem options")]
    root_password: Option<String>,
    /// run an SSH server on the unit, root logging in with its password (default: no SSH server)
    #[arg(long, help_heading = "Root filesystem options")]
    ssh: bool,
    /// authorize one OpenSSH public key for root (gen3's stock SSH may need ECDSA)
    #[arg(long, value_name = "FILE", requires = "ssh", help_heading = "Root filesystem options")]
    ssh_public_key: Option<PathBuf>,
    /// SSH takes keys only: root's password is refused (needs --ssh-public-key)
    #[arg(long, requires = "ssh_public_key", help_heading = "Root filesystem options")]
    ssh_key_only: bool,
    /// a root shell on the unit's USB serial port, which the run then confirms (default: no USB serial port)
    #[arg(long, help_heading = "Root filesystem options")]
    usb_shell: bool,
    /// relay to this MQTT broker (--mqtt, --matter, --zigbee and --doom each install nestlocal, with customizable home screen themes where the firmware supports them)
    #[arg(long, value_name = "URL", help_heading = "Root filesystem options")]
    mqtt: Option<String>,
    /// MQTT user name for --mqtt
    #[arg(long, help_heading = "Root filesystem options")]
    mqtt_user: Option<String>,
    /// MQTT password for --mqtt (needs --mqtt-user)
    #[arg(long, help_heading = "Root filesystem options")]
    mqtt_password: Option<String>,
    /// nestlocal connects to the broker over TLS
    #[arg(long, help_heading = "Root filesystem options")]
    mqtt_tls: bool,
    /// PEM CA certificate to verify the broker against (implies --mqtt-tls)
    #[arg(long, value_name = "FILE", help_heading = "Root filesystem options")]
    mqtt_ca: Option<PathBuf>,
    /// replaces nestlocal_<serial> in the entity IDs, e.g. nest_famrm gives climate.nest_famrm_thermostat, and <serial> stands for the unit's serial in lowercase; Home Assistant moves the entities to the new IDs with their history and settings, automations and dashboards need updating (default: the unit's)
    #[arg(long, value_name = "ROOT", help_heading = "Root filesystem options")]
    ha_entity_root: Option<String>,
    /// the thermostat's name in Home Assistant (--mqtt) and Matter controllers, e.g. "Nest FamRm", at most 32 characters; <serial> stands for the unit's serial (default: the unit's, at first "Nest Thermostat")
    #[arg(long, value_name = "NAME", help_heading = "Root filesystem options")]
    device_name: Option<String>,
    /// serve the unit over Matter, with or without --mqtt; gen 3 turns off its own Bluetooth for Matter, so real Nest Temperature Sensors stop working
    #[arg(long, help_heading = "Root filesystem options")]
    matter: bool,
    /// Matter pairing code to enter on the phone, 11 digits (implies --matter; default: 0347-100-5534)
    #[arg(long, value_name = "CODE", help_heading = "Root filesystem options")]
    matter_code: Option<String>,
    /// serve Matter over Thread too, through the unit's radio (needs --matter; replaces the wireless Heat Link, excludes --zigbee)
    #[arg(long, help_heading = "Root filesystem options")]
    matter_thread: bool,
    /// join a Zigbee network through the unit's radio, as a thermostat (replaces the wireless Heat Link); pair by permitting joins on the coordinator
    #[arg(long, help_heading = "Root filesystem options")]
    zigbee: bool,
    /// run without a Heat Link (gen 2, gen 3, Thermostat E): skip the Heat Link errors (H1, H71, H74), and on a gen 3 up to firmware 6.4-8 heat as for a Works With Nest boiler through W1
    #[arg(long, help_heading = "Root filesystem options")]
    wwn_boiler: bool,
    /// install Doom (shareware episode), launched from the DOOM settings entry; hold the button 3 s to quit
    #[arg(long, help_heading = "Root filesystem options")]
    doom: bool,
    /// install nestlocal for Wi-Fi control through Settings > unfr0zen > Pair iPhone
    #[arg(long, conflicts_with = "stock_nlclient", help_heading = "Root filesystem options")]
    iphone: bool,
    /// regulate from temperatures sent over MQTT, Zigbee or Matter, using one sensor named after the thermostat's room; gen 1 and gen 2 need an nlclient whose RCS input setup finds (5.9.1-6, 5.9.4-5); paired Nest sensors keep working alongside it on gen 3 and Thermostat E; needs --mqtt, --matter or --zigbee
    #[arg(long, help_heading = "Root filesystem options")]
    external_temperature: bool,
    /// a remote for another thermostat: run no heating, cooling or hot water, wired or through a Heat Link, on a base or on USB power without one, and show and set the thermostat picked in Home Assistant's unfr0zen integration, with its room temperature where the unit takes --external-temperature; needs --mqtt, --matter or --zigbee
    #[arg(long, conflicts_with = "backplate_sim", help_heading = "Root filesystem options")]
    remote: bool,
    /// gen 1 and gen 2: show the settings screens in the 3rd generation's dark colours, and the boot logo on black; requires compatible stock palette code
    #[arg(long, help_heading = "Root filesystem options")]
    dark_theme: bool,
    /// run nlclient's backplate simulator: 1H1C, simulated temperature
    #[arg(long, help_heading = "Root filesystem options")]
    backplate_sim: bool,
    /// leave nlclient the stock executable: no settings screen or other patch, and take back an earlier run's
    #[arg(long, conflicts_with_all = ["external_temperature", "dark_theme", "remote"], help_heading = "Root filesystem options")]
    stock_nlclient: bool,
    /// let the unit install updates the release key does not sign (a developer's own builds), and older versions
    #[arg(long, help_heading = "Root filesystem options")]
    allow_unsigned_updates: bool,
    /// resolve Nest's and Google's servers to nowhere in /etc/hosts, and check for the internet at Cloudflare (implies --ntp-server)
    #[arg(long, help_heading = "Root filesystem options")]
    block_cloud: bool,
    #[arg(long, hide = true, global = true)]
    skip_logo: bool,
    /// where nestlocal's key set for new units is kept
    #[arg(long, hide = true, global = true)]
    data_dir: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Patch a local stock nlclient or restore it using its undo journal; no USB or host tools
    Nlclient {
        binary: PathBuf,
        #[arg(long, required_unless_present = "discover")]
        out: Option<PathBuf>,
        /// Restore stock from this journal instead of building the custom screen
        #[arg(long, conflicts_with = "discover")]
        undo: Option<PathBuf>,
        /// Print what discovery finds in BINARY as JSON, and any objection to the build, and write nothing
        #[arg(long)]
        discover: bool,
    },
    /// diamond3 and onyx: load recovery U-Boot over USB and leave it at its prompt; prints its serial port
    Uboot,
    /// Boot the application firmware: diamond3 and onyx through recovery and the stock U-Boot when needed,
    /// diamond and j49 by restarting a flasher an interrupted run left on USB
    Boot,
    // A diamond3's whole 512 MiB NAND as an ECC-corrected image (2048-byte
    // pages, no OOB); the OMAP boards' as raw 2112-byte pages with OOB.
    /// Back up the whole NAND to OUT, with its SHA-256 beside it (`verify` reads it
    /// again to compare); nothing is written to NAND. Run it again with the same OUT to resume an interrupted backup
    Backup {
        /// default: nand-<date>-<time>.bin in the current directory
        out: Option<PathBuf>,
    },
    /// Recover paired Nest Temperature Sensors from a gen 3 or Thermostat E backup into a new private JSON file
    Sensors { image: PathBuf, out: PathBuf },
    /// Compare IMAGE, a NAND backup, with the NAND
    Verify { image: PathBuf },
    /// Write IMAGE, a backup verified against its .sha256, back to NAND (asks first)
    Restore { image: PathBuf },
    /// gen 1 and gen 2: install Nest's own software from Google's update package into both slots, over any version,
    /// after backing up the whole NAND; an update from 4.5 or later keeps the settings, anything else resets them
    NestSoftware {
        /// the version: a gen 1 takes the newest only, a gen 2 any from 4.0.1
        #[arg(long, default_value = stock::LATEST)]
        version: String,
        /// erase settings, schedule and logs; the serial number, keys and pairing data stay
        #[arg(long)]
        factory_reset: bool,
        /// where the NAND backup goes (default: nand-<date>-<time>.bin in the current directory)
        #[arg(long, value_name = "OUT")]
        backup: Option<PathBuf>,
        /// write FILE, a raw NAND image (2112-byte pages), in place instead of a unit; no backup
        #[arg(long, value_name = "FILE")]
        nand_image: Option<PathBuf>,
    },
    /// Replace this executable with the latest release from GitHub, if newer
    Update,
}

fn parse_device(value: &str) -> Result<Device, String> {
    match value {
        "diamond" => Ok(Device::Diamond),
        "j49" => Ok(Device::J49),
        "diamond3" => Ok(Device::Diamond3),
        "onyx" => Ok(Device::Onyx),
        _ => Err("expected diamond, j49, diamond3 or onyx".into()),
    }
}

/// Asks on the terminal whether to update a unit's Nest software, too old
/// for the setup, first; no stops the run.
fn ask_update(outdated: &stock::Outdated) -> bool {
    let installed = outdated.installed.as_deref().unwrap_or("unknown");
    let settings = if outdated.factory_reset { "resets" } else { "keeps" };
    ui::waiting(&format!(
        "Nest software too old: {installed} installed, {} or later needed; {} {settings} settings",
        stock::OLDEST_SUPPORTED,
        outdated.latest
    ));
    print!("⠿ Update to {}? No cancels the setup [y/N]: ", outdated.latest);
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim(), "y" | "Y" | "yes")
}

/// Asks on the terminal before a restore overwrites NAND.
fn confirm_restore(what: &str) -> bool {
    ui::waiting(what);
    print!("⠿ Type RESTORE to overwrite NAND: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok() && answer.trim() == "RESTORE"
}

impl Args {
    fn setup_inputs(&self) -> SetupInputs {
        SetupInputs {
            root_password: self.root_password.clone(),
            ntp_server: self.ntp_server.clone(),
            backplate_sim: self.backplate_sim,
            stock_nlclient: self.stock_nlclient,
            allow_unsigned_updates: self.allow_unsigned_updates,
            block_cloud: self.block_cloud,
            mqtt: self.mqtt.clone(),
            mqtt_user: self.mqtt_user.clone(),
            mqtt_password: self.mqtt_password.clone(),
            mqtt_tls: self.mqtt_tls,
            mqtt_ca: self.mqtt_ca.clone(),
            device_name: self.device_name.clone(),
            ha_entity_root: self.ha_entity_root.clone(),
            matter: self.matter,
            matter_thread: self.matter_thread,
            matter_code: self.matter_code.clone(),
            zigbee: self.zigbee,
            wwn_boiler: self.wwn_boiler,
            doom: self.doom,
            iphone: self.iphone,
            external_temperature: self.external_temperature,
            remote: self.remote,
            dark_theme: self.dark_theme,
            ssh: self.ssh,
            ssh_public_key: self.ssh_public_key.clone(),
            ssh_key_only: self.ssh_key_only,
            usb_shell: self.usb_shell,
        }
    }
}

/// The command line for the run log: secrets and the MQTT user masked, URLs
/// without credentials, paths cut to their file names.
fn logged_arguments(args: impl Iterator<Item = String>) -> String {
    /// How the value of a flag is shown; None for flags shown as given.
    fn shown(flag: &str, value: &str) -> Option<String> {
        match flag {
            "--root-password" | "--mqtt-password" | "--matter-code" | "--mqtt-user" => Some("***".into()),
            "--mqtt" => Some(mask_url(value)),
            "--mqtt-ca" | "--nand-image" | "--work-dir" | "--data-dir" | "--ssh-public-key" => {
                Some(std::path::Path::new(value).file_name().unwrap_or_default().to_string_lossy().into_owned())
            }
            _ => None,
        }
    }
    let (mut out, mut flag) = (Vec::new(), None::<String>);
    for arg in args {
        if let Some(name) = flag.take() {
            out.push(shown(&name, &arg).unwrap_or(arg));
        } else if let Some((name, value)) = arg.split_once('=').filter(|(name, _)| name.starts_with("--")) {
            out.push(format!("{name}={}", shown(name, value).unwrap_or_else(|| value.into())));
        } else {
            if shown(&arg, "").is_some() {
                flag = Some(arg.clone());
            }
            out.push(arg);
        }
    }
    format!("Arguments: {}", out.join(" "))
}

pub fn main() {
    init_logging(env!("UNFR0ZEN_BUILD_VERSION"));
    update::remove_previous();
    ui::enable_colors();
    set_selection(logged_arguments(std::env::args().skip(1)));
    let args = Args::try_parse().unwrap_or_else(|error| {
        if error.kind() == clap::error::ErrorKind::DisplayHelp {
            if !std::env::args_os().any(|arg| arg == "--skip-logo") {
                ui::logo();
            }
            ui::help(error);
        }
        error.exit();
    });
    if let Some(Command::Nlclient { binary, out, undo, discover }) = &args.command {
        if *discover {
            let found = std::fs::read(binary)
                .map_err(|e| e.to_string())
                .and_then(|source| unfr0zen_host::nlclient::discovery::survey(&source).map_err(|e| e.to_string()));
            match found {
                Ok((found, objection)) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({"discovery": found, "objection": objection}))
                            .unwrap()
                    );
                    if objection.is_some() {
                        std::process::exit(1);
                    }
                }
                Err(error) => {
                    eprintln!("unfr0zen: {}: {error}", binary.display());
                    std::process::exit(1);
                }
            }
            return;
        }
        let out = out.as_deref().expect("--out is required without --discover");
        match local_nlclient(binary, out, undo.as_deref()) {
            Ok(message) => println!("{message}"),
            Err(error) => {
                eprintln!("unfr0zen: {error}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Some(Command::Sensors { image, out }) = &args.command {
        finish(sensors::export(image, out).map_err(Into::into));
    }
    let fail =
        |message: String| -> ! { Args::command().error(clap::error::ErrorKind::ValueValidation, message).exit() };

    if args.device.is_some_and(|d| !matches!(d, Device::Diamond3 | Device::Onyx))
        && matches!(args.command.as_ref(), Some(Command::Uboot))
    {
        fail("uboot requires diamond3 or onyx".into());
    }
    if matches!(args.device, Some(Device::Diamond3 | Device::Onyx)) && args.nand_image.is_some() {
        fail("--nand-image is a gen 1 or gen 2 NAND image".into());
    }
    let options = args.setup_inputs().build().unwrap_or_else(|e| fail(e.to_string()));
    if !args.skip_logo {
        ui::logo();
    }
    if let Some(Command::Update) = args.command {
        finish(update());
    }
    let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
    let work_dir = args.work_dir.clone().unwrap_or_else(|| data_dir.join("runs"));

    let config = Config {
        options,
        omap: args.device,
        wait_usb: Duration::from_secs(args.wait_usb),
        wait_shell: Duration::from_secs(args.wait_shell),
        work_dir,
        data_dir,
    };
    let mut progress = TerminalProgress::default();
    let cancel: CancelFlag = Default::default();
    let result = match &args.command {
        None => match &args.nand_image {
            Some(image) => unfr0zen_host::j49::run_image(&config, image, &mut progress),
            None => run(&config, &mut progress, &cancel, &mut ask_update),
        },
        Some(Command::Sensors { .. } | Command::Nlclient { .. }) => unreachable!("handled before USB setup"),
        Some(Command::Uboot) => boot::uboot(config.wait_usb, config.omap, &mut progress),
        Some(Command::Boot) => unfr0zen_host::flow::boot(config.wait_usb, config.omap, &mut progress),
        Some(Command::Backup { out }) => {
            let job = Job::Backup(out.clone().unwrap_or_else(nand::default_backup));
            nand::run(&job, config.wait_usb, config.omap, &mut progress, &mut confirm_restore, &cancel)
        }
        Some(Command::Verify { image }) => nand::run(
            &Job::Verify(image.clone()),
            config.wait_usb,
            config.omap,
            &mut progress,
            &mut confirm_restore,
            &cancel,
        ),
        Some(Command::Restore { image }) => nand::run(
            &Job::Restore(image.clone()),
            config.wait_usb,
            config.omap,
            &mut progress,
            &mut confirm_restore,
            &cancel,
        ),
        Some(Command::NestSoftware { version, factory_reset, backup, nand_image }) => {
            let request = stock::Request {
                version: version.clone(),
                factory_reset: *factory_reset,
                backup: backup.clone().unwrap_or_else(nand::default_backup),
            };
            match nand_image {
                Some(image) => stock::run_image(&config, &request, image, &mut progress),
                None => stock::run(&config, &request, &mut progress, &cancel),
            }
        }
        Some(Command::Update) => update(),
    };
    finish(result);
}

fn finish(result: unfr0zen_host::Result<String>) -> ! {
    match result {
        Ok(message) => {
            ui::done(&message);
            std::process::exit(0);
        }
        Err(error) => {
            log::error!("{error}");
            let hint = if log_path().is_some() { " (details in the run log)" } else { "" };
            ui::error(&format!("unfr0zen: {error}{hint}"));
            std::process::exit(1);
        }
    }
}

/// The offline entry point uses exactly the same builder and object as recovery.
fn local_nlclient(
    binary: &std::path::Path,
    out: &std::path::Path,
    undo: Option<&std::path::Path>,
) -> unfr0zen_host::Result<String> {
    use unfr0zen_host::{assets, nlclient};
    let source = std::fs::read(binary)?;
    let (output, sidecars) = if let Some(journal) = undo {
        let patch = nlclient::Patch::parse(&std::fs::read(journal)?)?;
        (patch.apply(&source, true)?, None)
    } else {
        let (screen, sections) = if nlclient::legacy_abi(&source) {
            (assets::CUSTOM_SCREEN_LEGACY, &nlclient::menu::Section::LEGACY[..])
        } else {
            (assets::CUSTOM_SCREEN, &nlclient::menu::Section::ALL[..])
        };
        let built = nlclient::builder::build(&source, screen, sections)?;
        let manifest =
            serde_json::to_vec_pretty(&built.manifest).map_err(|e| unfr0zen_host::Error::Io(e.to_string()))?;
        (built.output, Some((built.journal, manifest)))
    };
    // Never overwrite the input or one of its output files by accident.
    let absolute = |p: &std::path::Path| -> std::io::Result<PathBuf> {
        if p.exists() {
            p.canonicalize()
        } else {
            Ok(p.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."))
                .canonicalize()?
                .join(p.file_name().ok_or_else(|| std::io::Error::other("output needs a file name"))?))
        }
    };
    let input = binary.canonicalize()?;
    let destinations = if sidecars.is_some() {
        vec![out.to_path_buf(), out.with_extension("json"), out.with_extension("undo.gz")]
    } else {
        vec![out.to_path_buf()]
    };
    let mut seen = std::collections::BTreeSet::new();
    for path in &destinations {
        let path = absolute(path)?;
        if path == input || undo.is_some_and(|u| u.canonicalize().ok().as_ref() == Some(&path)) || !seen.insert(path) {
            return Err(unfr0zen_host::Error::Device("nlclient input and output paths must be distinct".into()));
        }
    }
    std::fs::write(out, &output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o755))?;
    }
    if let Some((journal, manifest)) = sidecars {
        std::fs::write(out.with_extension("undo.gz"), journal)?;
        std::fs::write(out.with_extension("json"), manifest)?;
    }
    Ok(format!("Wrote {} ({} bytes)", out.display(), output.len()))
}

fn update() -> unfr0zen_host::Result<String> {
    let version = env!("UNFR0ZEN_BUILD_VERSION");
    if update::release_version(version).is_none() {
        return Ok(format!("unfr0zen {version} is a development build; release builds update themselves"));
    }
    ui::waiting("Checking GitHub for a newer release");
    let Some(release) = update::check(update::App::Cli, version)? else {
        return Ok(format!("unfr0zen {version} is the latest release"));
    };
    ui::waiting(&format!("Installing unfr0zen {}", release.tag));
    update::install(update::App::Cli, &release)?;
    Ok(format!("Updated unfr0zen {version} to {}: {}", release.tag, release.url))
}

#[cfg(test)]
mod logged_arguments_tests {
    use super::{logged_arguments, Args};
    use clap::Parser;

    #[test]
    fn iphone_can_be_the_only_integration_and_needs_the_settings_screen() {
        let options = Args::try_parse_from(["unfr0zen", "--iphone"]).unwrap().setup_inputs().build().unwrap();
        assert!(options.iphone && !options.ssh && !options.wake_filter.is_empty());
        assert!(Args::try_parse_from(["unfr0zen", "--iphone", "--stock-nlclient"]).is_err());
    }

    #[test]
    fn a_remote_thermostat_takes_no_backplate_simulator() {
        assert!(Args::try_parse_from(["unfr0zen", "--mqtt", "broker", "--remote"]).unwrap().remote);
        assert!(Args::try_parse_from(["unfr0zen", "--mqtt", "broker", "--remote", "--backplate-sim"]).is_err());
    }

    #[test]
    fn public_key_flag_requires_ssh_and_logs_only_its_filename() {
        assert!(Args::try_parse_from(["unfr0zen", "--ssh-public-key", "/home/bob/id_ed25519.pub"]).is_err());
        let args = Args::try_parse_from(["unfr0zen", "--ssh", "--ssh-public-key", "/home/bob/id_ed25519.pub"]).unwrap();
        assert_eq!(args.setup_inputs().ssh_public_key.unwrap(), std::path::Path::new("/home/bob/id_ed25519.pub"));
        for args in [
            vec!["--ssh", "--ssh-public-key", "/home/bob/id_ed25519.pub"],
            vec!["--ssh", "--ssh-public-key=/home/bob/id_ed25519.pub"],
        ] {
            let logged = logged_arguments(args.into_iter().map(str::to_string));
            assert!(logged.contains("id_ed25519.pub"));
            assert!(!logged.contains("/home/bob"));
        }
    }

    #[test]
    fn secrets_credentials_and_home_paths_stay_out_of_the_log() {
        let args = [
            "--zigbee",
            "--root-password",
            "hunter2",
            "--mqtt=mqtt://bob:pw@broker.lan:1883",
            "--mqtt-user",
            "bob",
            "--matter-code=20202021",
            "--mqtt-ca",
            "/Users/bob/ca.pem",
        ];
        assert_eq!(
            logged_arguments(args.iter().map(|a| a.to_string())),
            "Arguments: --zigbee --root-password *** --mqtt=mqtt://***@broker.lan:1883 \
                    --mqtt-user *** --matter-code=*** --mqtt-ca ca.pem"
        );
    }
}
