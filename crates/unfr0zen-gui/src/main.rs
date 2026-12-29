//! unfr0zen desktop: a workbench over the same recovery flow the terminal
//! runs (unfr0zen-host). The sidebar picks a page: the setup form, the NAND
//! backups folder, the unit on USB, the run's log, and the advanced
//! commands. One task runs at a time, on a background thread; the status
//! bar follows it from any page.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod backdrop;
mod backups;
mod bus;
mod form;
mod locale;
mod logs;
#[cfg(target_os = "macos")]
mod macos_about;
mod nandmap;
mod run;
mod setup;
use setup::Look;
pub(crate) use setup::{
    boxed_select, card, checked_field, code_line, field, group, inset, muted_line, option_card, switch, switch_row,
    toggle_card,
};
#[cfg(test)]
mod snapshot;

/// A frame of a test's context, its texture updates dropped: egui asserts
/// that a frame's are applied, and the tests have no renderer for them.
#[cfg(test)]
pub(crate) trait TestFrame {
    fn run_frame(&self, input: egui::RawInput, ui: impl FnMut(&mut egui::Ui)) -> egui::FullOutput;
}

#[cfg(test)]
impl TestFrame for egui::Context {
    fn run_frame(&self, input: egui::RawInput, ui: impl FnMut(&mut egui::Ui)) -> egui::FullOutput {
        let mut output = self.run_ui(input, ui);
        output.textures_delta.clear();
        output
    }
}
mod terminal;
mod when;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use eframe::egui;
use unfr0zen_host::common::boot;
use unfr0zen_host::flow::default_data_dir;
use unfr0zen_host::j49::stock;
use unfr0zen_host::nand::Job;
use unfr0zen_host::update;
use unfr0zen_host::Device;
use unfr0zen_host::WAIT_USB_BOOT_STAGE;

use backups::Library;
use bus::{Bus, Watcher};
use form::Form;
use run::{Event, Run};
use terminal::Terminal;

const BUILD_VERSION: &str = env!("UNFR0ZEN_BUILD_VERSION");

fn main() -> eframe::Result<()> {
    // On Linux and macOS any argument runs the command-line tool instead of the
    // window. A -psn_ argument is the one old macOS versions pass from the Finder.
    #[cfg(unix)]
    if std::env::args_os().skip(1).any(|arg| !arg.to_string_lossy().starts_with("-psn_")) {
        unfr0zen_cli::main();
        return Ok(());
    }
    if std::env::args().skip(1).any(|arg| arg == "--version" || arg == "-V") {
        println!("unfr0zen {BUILD_VERSION}");
        return Ok(());
    }
    unfr0zen_host::init_logging(BUILD_VERSION);
    update::remove_previous();
    // One window at a time: a recovery run drives a single USB device, and two
    // would fight over it. Held for the whole process. On macOS the name is
    // the lock file's path: in the temporary directory, not wherever the app
    // was started from (the current directory, or / from the Finder).
    let name = if cfg!(target_os = "macos") {
        std::env::temp_dir().join("dev.unfr0zen.gui.lock").to_string_lossy().into_owned()
    } else {
        "dev.unfr0zen.gui".to_string()
    };
    let instance = single_instance::SingleInstance::new(&name).ok();
    if instance.as_ref().is_some_and(|i| !i.is_single()) {
        eprintln!("unfr0zen is already running.");
        return Ok(());
    }
    if let Err(error) = unfr0zen_host::common::usb::init_hid() {
        log::warn!("Could not start hidapi: {error}");
    }
    let mut viewport = egui::ViewportBuilder::default()
        // Fixed: every page is laid out for this size.
        .with_inner_size([WINDOW[0], WINDOW[1]])
        .with_resizable(false)
        // eframe also names the macOS app menu after the title, so there it
        // stays the app's name; the sidebar shows the version on every platform.
        .with_title(if cfg!(target_os = "macos") { "unfr0zen" } else { BUILD_VERSION })
        // The Wayland app_id / X11 WM class: how the compositor maps the window
        // to the installed .desktop entry for its taskbar/dock icon.
        .with_app_id("dev.unfr0zen.gui")
        // No title bar band, the dark window fills to the top: on macOS the
        // traffic lights float over the title bar the window draws; elsewhere
        // that bar has its own buttons and moves the window.
        .with_decorations(cfg!(target_os = "macos"))
        .with_fullsize_content_view(true)
        .with_title_shown(false)
        .with_titlebar_shown(false)
        .with_titlebar_buttons_shown(true);
    // eframe sets this as the macOS application icon too, over the bundle's
    // .icns, so macOS gets the same rounded-square icon the .icns holds.
    #[cfg(target_os = "macos")]
    let png = include_bytes!(concat!(env!("UNFR0ZEN_ROOT"), "/assets/icon/unfr0zen-macos.png"));
    #[cfg(not(target_os = "macos"))]
    let png = include_bytes!(concat!(env!("UNFR0ZEN_ROOT"), "/assets/icon/unfr0zen.png"));
    if let Ok(icon) = eframe::icon_data::from_png_bytes(png) {
        viewport = viewport.with_icon(icon);
    }
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions { viewport, ..Default::default() };
    #[cfg(windows)]
    prefer_dx12(&mut options);
    let restart = Arc::new(AtomicBool::new(false));
    let result = eframe::run_native(
        "unfr0zen",
        options,
        Box::new({
            let restart = restart.clone();
            move |cc| {
                // Dark whatever the system uses: egui's widgets, and the parts the
                // OS draws (title bar, window appearance, Wayland decorations).
                cc.egui_ctx.set_theme(egui::Theme::Dark);
                cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
                install_fonts(&cc.egui_ctx);
                no_zoom_keys(&cc.egui_ctx);
                install_style(&cc.egui_ctx);
                #[cfg(target_os = "macos")]
                macos_about::install();
                #[cfg(windows)]
                round_corners(cc);
                let mut app = App::new(&cc.egui_ctx, restart);
                app.backdrop = backdrop::Backdrop::new(cc.wgpu_render_state.as_ref());
                Ok(Box::new(app))
            }
        }),
    );
    drop(instance);
    // The new version starts once this one has let go of the instance lock.
    if restart.load(Ordering::Relaxed) {
        if let Err(e) = update::relaunch(update::App::Gui) {
            log::error!("{e}");
        }
    }
    result
}

/// The window's look: its surfaces, the accent, rounded widgets, and the
/// text sizes the pages use.
fn install_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.visuals.panel_fill = BG;
        // No grid fitting: hinting thins and narrows the glyphs at 1x,
        // where the system's own text is unhinted.
        style.visuals.text_options.font_hinting = false;
        // Rounded as the set-up flow's cards: fields and drop-downs 9 px,
        // menus 12, windows 16.
        for widget in [
            &mut style.visuals.widgets.noninteractive,
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
        ] {
            widget.corner_radius = egui::CornerRadius::same(9);
        }
        style.visuals.window_corner_radius = egui::CornerRadius::same(16);
        style.visuals.menu_corner_radius = egui::CornerRadius::same(12);
        // Text as the design has it: near white, not egui's grey.
        style.visuals.widgets.noninteractive.fg_stroke.color = TEXT;
        style.visuals.widgets.inactive.fg_stroke.color = TEXT;
        style.visuals.widgets.hovered.fg_stroke.color = egui::Color32::WHITE;
        style.visuals.widgets.active.fg_stroke.color = egui::Color32::WHITE;
        // Buttons, drop-downs and fields as the set-up flow's fields: an
        // inset box with an edge that shows, lit on hover.
        let widgets = &mut style.visuals.widgets;
        widgets.inactive.bg_fill = INSET;
        widgets.inactive.weak_bg_fill = INSET;
        widgets.inactive.bg_stroke = egui::Stroke::new(1.0, setup::FIELD_EDGE);
        widgets.hovered.bg_fill = NAV_HOVER;
        widgets.hovered.weak_bg_fill = NAV_HOVER;
        widgets.hovered.bg_stroke = egui::Stroke::new(1.0, MUTED);
        widgets.active.bg_fill = NAV_SELECTED;
        widgets.active.weak_bg_fill = NAV_SELECTED;
        widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        widgets.open.bg_fill = NAV_SELECTED;
        widgets.open.weak_bg_fill = NAV_SELECTED;
        widgets.open.bg_stroke = egui::Stroke::new(1.0, ACCENT);
        style.visuals.extreme_bg_color = INSET;
        style.interaction.selectable_labels = false;
        // Every popup frame (menus, tooltips) sits on a card's colour, as
        // the dialogs do, and pads its content by this much.
        style.visuals.window_fill = CARD;
        style.visuals.window_stroke = egui::Stroke::new(1.0, LINE);
        style.spacing.menu_margin = egui::Margin::same(12);
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        use egui::TextStyle::*;
        style.text_styles.insert(Small, egui::FontId::proportional(11.0));
        style.text_styles.insert(Body, egui::FontId::proportional(14.0));
        style.text_styles.insert(Button, egui::FontId::proportional(14.0));
        style.text_styles.insert(Monospace, egui::FontId::monospace(12.5));
        style.text_styles.insert(Heading, medium(20.0));
    });
}

/// A drop-down whose rows keep one height, its chosen row on the accent.
/// egui takes the inactive border's width out of a row's padding but draws no
/// frame on an inactive row, so with the theme's border a row grows under the
/// pointer and overflows the list.
pub(crate) fn dropdown(id: &str, width: f32) -> egui::ComboBox<'_> {
    egui::ComboBox::from_id_salt(id).width(width).popup_style(egui::style::StyleModifier::new(|style| {
        style.visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        style.visuals.selection.bg_fill = ACCENT;
        style.visuals.selection.stroke = egui::Stroke::new(1.0, ON_ACCENT);
    }))
}

/// Leaves egui's zoom shortcuts unanswered: every page is laid out for the
/// window's one size.
fn no_zoom_keys(ctx: &egui::Context) {
    ctx.options_mut(|options| options.zoom_with_keyboard = false);
}

/// The window's type: DM Sans, one variable font giving the text's regular
/// cut and the medium one for headings and names; Outfit Light for titles
/// and big numbers; JetBrains Mono for logs and the terminal. egui's own fonts stay
/// last for the glyphs they lack.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    const DM_SANS: &[u8] = include_bytes!(concat!(env!("UNFR0ZEN_ROOT"), "/assets/fonts/DMSans-Variable.ttf"));
    // A cut of DM Sans: its optical size and weight.
    let cut = |size: f32, weight: f32| {
        Arc::new(egui::FontData::from_static(DM_SANS).tweak(egui::FontTweak {
            coords: egui::epaint::text::VariationCoords::new([(b"opsz", size), (b"wght", weight)]),
            ..egui::FontTweak::default()
        }))
    };
    fonts.font_data.insert("DMSans".into(), cut(14.0, 400.0));
    fonts.font_data.insert("DMSans-Medium".into(), cut(14.0, 500.0));
    fonts.font_data.insert(
        "Outfit".into(),
        Arc::new(egui::FontData::from_static(include_bytes!(concat!(
            env!("UNFR0ZEN_ROOT"),
            "/assets/fonts/Outfit-Light.ttf"
        )))),
    );
    fonts.font_data.insert(
        "JetBrainsMono".into(),
        Arc::new(egui::FontData::from_static(include_bytes!(concat!(
            env!("UNFR0ZEN_ROOT"),
            "/assets/fonts/JetBrainsMono-Regular.ttf"
        )))),
    );
    fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "DMSans".into());
    fonts.families.entry(egui::FontFamily::Monospace).or_default().insert(0, "JetBrainsMono".into());
    let fallback = fonts.families[&egui::FontFamily::Proportional].clone();
    let family = |first: &str| std::iter::once(first.to_string()).chain(fallback.iter().cloned()).collect::<Vec<_>>();
    fonts.families.insert(egui::FontFamily::Name(MEDIUM.into()), family("DMSans-Medium"));
    fonts.families.insert(egui::FontFamily::Name(DISPLAY.into()), family("Outfit"));
    ctx.set_fonts(fonts);
}

/// The family name of the medium cut.
const MEDIUM: &str = "medium";

/// DM Sans Medium at `size`: headings, names, the selected page.
pub(crate) fn medium(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(MEDIUM.into()))
}

/// The family name of the display cut.
const DISPLAY: &str = "display";

/// Outfit Light at `size`: the pages' titles and the big numbers.
pub(crate) fn display(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name(DISPLAY.into()))
}

/// Runs a file dialog to its answer on its own thread and sends the chosen
/// path. The dialog must not run inside the frame: its modal panel pumps
/// its own event loop, which macOS delivers re-entrantly into winit's
/// event handler and aborts the process.
fn spawn_dialog(dialog: Box<dyn Future<Output = Option<rfd::FileHandle>> + Send>, sender: Sender<Option<PathBuf>>) {
    std::thread::spawn(move || {
        let mut dialog = Box::into_pin(dialog);
        loop {
            let mut context = Context::from_waker(Waker::noop());
            match dialog.as_mut().poll(&mut context) {
                Poll::Ready(Some(handle)) => {
                    let _ = sender.send(Some(handle.path().to_path_buf()));
                    return;
                }
                Poll::Ready(None) => {
                    let _ = sender.send(None);
                    return;
                }
                Poll::Pending => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
}

/// Where an update from GitHub's releases stands.
#[derive(Clone, Default)]
enum UpdateState {
    #[default]
    Checking,
    None,
    Available(update::Available),
    Installing(String),
    Installed(String),
    Failed(String, update::Available),
}

/// The update check made at start, and the install it can lead to; both on
/// background threads, so the window never waits on the network.
#[derive(Default)]
struct Updates {
    state: Arc<Mutex<UpdateState>>,
    restart: Arc<AtomicBool>,
    /// The background check sets this to open the dialog automatically.
    auto_open: Arc<AtomicBool>,
    /// The update dialog is open.
    dialog_open: bool,
}

impl Updates {
    fn check(ctx: &egui::Context, restart: Arc<AtomicBool>) -> Updates {
        let updates = Updates { restart, ..Updates::default() };
        let (state, ctx) = (updates.state.clone(), ctx.clone());
        let auto_open = updates.auto_open.clone();
        std::thread::spawn(move || {
            let next = match update::check(update::App::Gui, BUILD_VERSION) {
                Ok(Some(release)) => UpdateState::Available(release),
                Ok(None) => UpdateState::None,
                Err(e) => {
                    log::warn!("{e}");
                    UpdateState::None
                }
            };
            if matches!(next, UpdateState::Available(_)) {
                auto_open.store(true, Ordering::Relaxed);
            }
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
        updates
    }

    fn install(&self, ctx: &egui::Context, release: update::Available) {
        *self.state.lock().unwrap() = UpdateState::Installing(release.tag.clone());
        let (state, ctx) = (self.state.clone(), ctx.clone());
        std::thread::spawn(move || {
            let next = match update::install(update::App::Gui, &release) {
                Ok(()) => UpdateState::Installed(release.tag),
                Err(e) => {
                    log::error!("{e}");
                    UpdateState::Failed(e.to_string(), release)
                }
            };
            *state.lock().unwrap() = next;
            ctx.request_repaint();
        });
    }

    /// The line under the version in the sidebar, once there is news.
    fn notice(&self) -> Option<String> {
        let state = self.state.lock().unwrap().clone();
        match state {
            UpdateState::Checking | UpdateState::None => None,
            UpdateState::Available(ref r) => Some(tr!("update.notice_available", version = r.tag)),
            UpdateState::Installing(ref tag) => Some(tr!("update.notice_installing", version = tag)),
            UpdateState::Installed(ref tag) => Some(tr!("update.notice_installed", version = tag)),
            UpdateState::Failed(..) => Some(tr!("update.notice_failed").into()),
        }
    }

    /// Whether there's something to show a dialog about.
    fn has_dialog(&self) -> bool {
        let state = self.state.lock().unwrap().clone();
        matches!(state, UpdateState::Available(_) | UpdateState::Installed(_) | UpdateState::Failed(..))
    }

    /// The update dialog, shown as a modal.
    /// `running`: a run writes to the unit, so a restart has to wait.
    fn dialog(&mut self, ctx: &egui::Context, running: bool) {
        if self.auto_open.swap(false, Ordering::Relaxed) {
            self.dialog_open = true;
        }
        if !self.dialog_open {
            return;
        }
        let state = self.state.lock().unwrap().clone();
        let response = backdrop::modal(ctx, "update").show(ctx, |ui| match state {
            UpdateState::Available(ref release) => {
                ui.set_width(400.0);
                dialog_title(ui, &tr!("update.available_heading", version = release.tag));
                ui.label(tr!("update.current_version", version = BUILD_VERSION));
                ui.add_space(8.0);
                if let Some(body) = &release.body {
                    let notes = body.trim();
                    if !notes.is_empty() {
                        ui.strong(tr!("update.release_notes"));
                        egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                            ui.label(notes);
                        });
                        ui.add_space(8.0);
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if setup::page_button(ui, tr!("update.install"), Look::Primary, true).clicked() {
                        self.install(ui.ctx(), release.clone());
                    }
                    if setup::page_button(ui, tr!("update.not_now"), Look::Secondary, true).clicked() {
                        self.dialog_open = false;
                    }
                    ui.hyperlink_to(tr!("update.github"), &release.url);
                });
                false
            }
            UpdateState::Installing(ref tag) => {
                dialog_title(ui, &tr!("update.installing_heading", version = tag));
                ui.spinner();
                false
            }
            UpdateState::Installed(ref tag) => {
                dialog_title(ui, &tr!("update.installed_heading", version = tag));
                ui.label(tr!("update.restart_description"));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let restart = setup::page_button(ui, tr!("update.restart"), Look::Primary, !running);
                    if restart.on_disabled_hover_text(tr!("update.restart_after_run")).clicked() {
                        self.restart.store(true, Ordering::Relaxed);
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    setup::page_button(ui, tr!("update.later"), Look::Secondary, true).clicked()
                })
                .inner
            }
            UpdateState::Failed(ref error, ref release) => {
                ui.label(egui::RichText::new(tr!("update.failed")).font(display(22.0)).color(WARN));
                ui.add(egui::Label::new(error.as_str()).selectable(true));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if setup::page_button(ui, tr!("update.retry"), Look::Primary, true).clicked() {
                        self.install(ui.ctx(), release.clone());
                    }
                    setup::page_button(ui, tr!("common.close"), Look::Secondary, true).clicked()
                })
                .inner
            }
            _ => {
                self.dialog_open = false;
                false
            }
        });
        if response.inner {
            self.dialog_open = false;
        }
    }
}

/// How long a run waits for the unit to appear in USB download mode.
const WAIT_USB: Duration = Duration::from_secs(120);

/// The window, fixed: every page is laid out for it.
const WINDOW: [f32; 2] = [1080.0, 800.0];

/// The sidebar's pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Page {
    #[default]
    SetUp,
    Backups,
    Logs,
    About,
    Uboot,
    Boot,
    Terminal,
}

impl Page {
    const MAIN: [Page; 4] = [Page::SetUp, Page::Backups, Page::Logs, Page::About];
    const ADVANCED: [Page; 2] = [Page::Boot, Page::Terminal];

    fn title(self) -> &'static str {
        match self {
            Page::SetUp => tr!("page.setup"),
            Page::Backups => tr!("page.backups"),
            Page::Logs => tr!("page.logs"),
            Page::About => tr!("page.about"),
            Page::Uboot => tr!("page.uboot"),
            Page::Boot => tr!("page.boot"),
            Page::Terminal => tr!("page.terminal"),
        }
    }
}

/// What a run does.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Task {
    SetUp,
    /// The whole NAND backed up to the file, then the setup, with the unit
    /// in recovery once for both.
    BackupSetUp(PathBuf),
    Backup(PathBuf),
    Restore(PathBuf),
    Uboot,
    Boot,
    /// Nest's own software onto a gen 1 or gen 2, the whole NAND backed up to the
    /// file first.
    NestSoftware {
        backup: PathBuf,
        factory_reset: bool,
    },
}

impl Task {
    fn title(&self) -> &'static str {
        match self {
            Task::SetUp => tr!("task.setup"),
            Task::BackupSetUp(_) => tr!("task.backup_setup"),
            Task::Backup(_) => tr!("task.backup"),
            Task::Restore(_) => tr!("task.restore"),
            Task::Uboot => tr!("task.uboot"),
            Task::Boot => tr!("task.boot"),
            Task::NestSoftware { .. } => tr!("task.nest_software"),
        }
    }

    fn log_title(&self) -> &'static str {
        match self {
            Task::SetUp => "Set up",
            Task::BackupSetUp(_) => "Back up NAND and set up",
            Task::Backup(_) => "Back up NAND",
            Task::Restore(_) => "Restore NAND",
            Task::Uboot => "Load recovery U-Boot",
            Task::Boot => "Rescue",
            Task::NestSoftware { .. } => "Install Nest software",
        }
    }

    /// What the task is doing, for the run's card.
    fn doing(&self) -> &'static str {
        match self {
            Task::SetUp | Task::BackupSetUp(_) => tr!("task.setting_up"),
            Task::Backup(_) => tr!("task.backing_up"),
            Task::Restore(_) => tr!("task.restoring"),
            Task::Uboot => tr!("task.loading_uboot"),
            Task::Boot => tr!("task.booting"),
            Task::NestSoftware { .. } => tr!("task.installing_nest_software"),
        }
    }

    /// The page the task was started from, where its summary shows.
    fn page(&self) -> Page {
        match self {
            Task::SetUp | Task::BackupSetUp(_) => Page::SetUp,
            Task::Backup(_) | Task::Restore(_) => Page::Backups,
            Task::Uboot => Page::Uboot,
            Task::Boot | Task::NestSoftware { .. } => Page::Boot,
        }
    }

    /// The task writes a backup into the folder, or reads one from it.
    fn is_nand(&self) -> bool {
        matches!(self, Task::Backup(_) | Task::BackupSetUp(_) | Task::Restore(_) | Task::NestSoftware { .. })
    }

    /// The backup the task writes.
    fn backup(&self) -> Option<&PathBuf> {
        match self {
            Task::Backup(out) | Task::BackupSetUp(out) | Task::NestSoftware { backup: out, .. } => Some(out),
            _ => None,
        }
    }
}

/// The running NAND stage's bytes, when they were last reported, and the
/// point its rate is measured from.
struct Transfer {
    done: u64,
    next: u64,
    total: u64,
    at: Instant,
    since: Instant,
    since_done: u64,
}

impl Transfer {
    /// Bytes per second from the stage's first report to its latest, once
    /// bytes have moved.
    fn rate(&self) -> Option<f64> {
        let secs = (self.at - self.since).as_secs_f64();
        (self.done > self.since_done && secs > 0.0).then(|| (self.done - self.since_done) as f64 / secs)
    }

    /// Where the bar stands: the bytes done, plus the piece under way advanced
    /// at the measured rate but never past its end, which only a report
    /// confirms.
    fn shown(&self) -> u64 {
        let moving = self.rate().map_or(0, |rate| (self.at.elapsed().as_secs_f64() * rate) as u64);
        self.done + moving.min(self.next)
    }

    /// The speed to show: the stage's average, lowered once the piece under
    /// way outlasts it, so that a stall shows before its report comes.
    fn speed(&self) -> Option<f64> {
        let rate = self.rate()?;
        if self.next == 0 {
            return Some(rate);
        }
        let reachable = (self.done + self.next - self.since_done) as f64 / self.since.elapsed().as_secs_f64();
        Some(rate.min(reachable))
    }
}

struct App {
    page: Page,
    form: Form,
    library: Library,
    bus: Watcher,
    run: Option<Run>,
    /// The task under way, or the last one: the log belongs to it.
    task: Option<Task>,
    logs: LogContext,
    /// The question a restore waits on before it writes, and where the answer goes.
    confirm: Option<(String, Sender<bool>)>,
    /// The setup asks whether to update the unit's outdated Nest software first.
    offer: Option<(stock::Outdated, Sender<bool>)>,
    /// The backup a click asked to delete, until the question is answered.
    delete: Option<PathBuf>,
    /// The restore-from-file dialog a click opened, and the channel its
    /// choice arrives on over the following frames.
    pending_image: Option<Receiver<Option<PathBuf>>>,
    /// When the wait for USB download mode began: it shows as a popup, not a step.
    sdp_wait: Option<Instant>,
    /// The review step's developer options are out.
    developer_open: bool,
    /// The setup flow's step, while no run of its own shows.
    step: setup::Step,
    /// The task under way, or the last one, was started by the setup flow:
    /// its progress and outcome show in the flow, not in the run's card.
    flow_run: bool,
    /// The backup the flow took before its setup, once whole.
    flow_backup: Option<PathBuf>,
    /// Counts the flow's runs ending and restarts: its pages' scroll areas
    /// are new each time, so they open at the top.
    flow_epoch: u32,
    /// The set-up steps go on with no unit on USB: in debug builds, to
    /// work on them without one.
    steps_without_unit: bool,
    /// The version at the sidebar's foot; none when empty.
    version: &'static str,
    /// The Serial console page's terminal, on the application's shells.
    shell: Terminal,
    /// The U-Boot page's terminal, on the recovery console.
    uboot: Terminal,
    maps: nandmap::Maps,
    /// The runs in the logs folder, newest first, and the one shown on the
    /// Logs page: None for the live run while there is a task.
    history: Vec<logs::Run>,
    history_selected: Option<String>,
    /// The shown run's log text, read once.
    log_text: Option<(String, String)>,
    log_filter: String,
    /// The delete-old-logs question is open.
    delete_logs: bool,
    /// When the task ended, for the HUD's short stay after a success.
    finished_at: Option<Instant>,
    /// The run's card was closed for this task.
    popup_dismissed: bool,
    /// What the modals sit on.
    backdrop: backdrop::Backdrop,
    /// The card's content height last frame, which sizes its region.
    card_height: f32,
    /// The wait for USB download mode was called off: the run's failure
    /// is the person's choice, not an error.
    cancelled: bool,
    /// The finished run kept a log. One that acted on nothing has none, and
    /// the Logs page does not list it.
    logged: bool,
    updates: Updates,
    /// A close arrived while a run writes to the unit: ask before quitting.
    quit_asked: bool,
    /// The person chose to quit mid-run; the next close goes through.
    quit_anyway: bool,
    /// Rescue's Nest software erases the user's data too.
    factory_reset: bool,
}

impl Default for App {
    fn default() -> Self {
        App {
            page: Page::default(),
            form: Form::new(),
            library: Library::new(default_data_dir().join("backups")),
            bus: Watcher::default(),
            run: None,
            task: None,
            logs: LogContext::default(),
            confirm: None,
            offer: None,
            delete: None,
            pending_image: None,
            sdp_wait: None,
            developer_open: false,
            step: setup::Step::default(),
            flow_run: false,
            flow_backup: None,
            flow_epoch: 0,
            steps_without_unit: cfg!(debug_assertions),
            version: BUILD_VERSION,
            shell: Terminal::new(terminal::SHELLS),
            uboot: Terminal::new(terminal::RECOVERY),
            maps: nandmap::Maps::default(),
            history: Vec::new(),
            history_selected: None,
            log_text: None,
            log_filter: String::new(),
            delete_logs: false,
            finished_at: None,
            popup_dismissed: false,
            backdrop: Default::default(),
            card_height: 0.0,
            cancelled: false,
            logged: false,
            updates: Updates::default(),
            quit_asked: false,
            quit_anyway: false,
            factory_reset: false,
        }
    }
}

#[derive(Default)]
struct LogContext {
    /// The stages so far, newest last; the last may still be running.
    rows: Vec<Row>,
    /// Status lines since the last step began or ended; the next one clears them.
    notes: Vec<String>,
    /// The prompt the run is waiting on, until the step it belongs to ends.
    waiting: Option<String>,
    transfer: Option<Transfer>,
    outcome: Option<Result<String, String>>,
    /// The unit the run found: device and silicon, once read.
    device: Option<String>,
    /// A setup run's phases so far, newest last; the last may still be open.
    phases: Vec<PhaseRow>,
}

/// A phase of a setup run: when it began, and how long it took and whether
/// it went through, once it is over.
struct PhaseRow {
    phase: unfr0zen_host::Phase,
    started: Instant,
    done: Option<(Duration, bool)>,
}

impl LogContext {
    /// The step under way.
    fn current(&self) -> Option<&str> {
        self.rows.iter().rev().find(|r| r.done.is_none()).map(|r| r.label.as_str())
    }
}

struct Row {
    label: String,
    started: Instant,
    done: Option<(Duration, bool)>,
}

impl App {
    fn new(ctx: &egui::Context, restart: Arc<AtomicBool>) -> App {
        let form = Form::recalled(&form::remembered_path());
        let mut app = App {
            updates: Updates::check(ctx, restart),
            bus: Watcher::start(ctx.clone()),
            developer_open: form.developer_options_on(),
            form,
            ..App::default()
        };
        app.library.refresh();
        app
    }

    fn running(&self) -> bool {
        self.run.is_some()
    }

    /// The sidebar takes no clicks while a setup, backup, restore or rescue
    /// runs: its page holds the run's progress.
    fn nav_locked(&self) -> bool {
        self.running() && !matches!(self.task, Some(Task::Uboot))
    }

    /// The Logs page lists the current run: while it runs, and after if it
    /// kept a log.
    fn live_listed(&self) -> bool {
        self.task.is_some() && (self.running() || self.logged)
    }

    /// A task can start: nothing runs, the terminal holds no port a run
    /// would need, and no dialog is still on its way with a choice the task
    /// would miss.
    fn idle(&self) -> bool {
        !self.running()
            && !self.shell.connected()
            && !self.uboot.connected()
            && self.pending_image.is_none()
            && !self.form.dialog_pending()
    }

    fn show(&mut self, page: Page) {
        match page {
            Page::Backups => self.library.refresh(),
            Page::Logs => self.refresh_history(),
            _ => {}
        }
        self.page = page;
    }

    fn logs_dir() -> PathBuf {
        default_data_dir().join("logs")
    }

    /// Reads the logs folder again; a selection that vanished goes.
    fn refresh_history(&mut self) {
        self.history = logs::scan(&Self::logs_dir(), &self.history);
        self.preselect_latest_run();
    }

    /// With nothing validly selected, show the most recent log, so the pane is
    /// never empty when there are runs. A live run heads the list on its own,
    /// so leave it selected then.
    fn preselect_latest_run(&mut self) {
        let valid = self.history_selected.as_ref().is_some_and(|s| self.history.iter().any(|r| &r.stamp == s));
        if !valid {
            self.history_selected =
                (!self.live_listed()).then(|| self.history.first().map(|r| r.stamp.clone())).flatten();
        }
    }

    fn start(&mut self, task: Task) {
        if !self.idle() {
            return;
        }
        // A task started elsewhere is not the flow's: Set up leaves its run.
        // start_flow marks its own once started.
        self.flow_run = false;
        unfr0zen_host::end_log();
        unfr0zen_host::set_selection(match &task {
            Task::SetUp | Task::BackupSetUp(_) => {
                format!("Selected: {}, {}", task.log_title(), self.form.inputs().describe())
            }
            task => format!("Selected: {}", task.log_title()),
        });
        let run = match &task {
            Task::SetUp => self.form.config().map(|config| Run::start(config, None)),
            Task::BackupSetUp(out) => {
                self.form.config().and_then(|config| backup_folder(out).map(|_| Run::start(config, Some(out.clone()))))
            }
            Task::Backup(out) => backup_folder(out).map(|_| Run::nand(Job::Backup(out.clone()), WAIT_USB)),
            Task::Restore(image) => Ok(Run::nand(Job::Restore(image.clone()), WAIT_USB)),
            Task::Uboot => Ok(Run::task(move |progress| boot::uboot(WAIT_USB, None, progress))),
            Task::Boot => Ok(Run::task(move |progress| unfr0zen_host::flow::boot(WAIT_USB, None, progress))),
            Task::NestSoftware { backup, factory_reset } => backup_folder(backup).map(|_| {
                let data_dir = default_data_dir();
                let config = unfr0zen_host::Config {
                    options: Default::default(),
                    omap: None,
                    wait_usb: WAIT_USB,
                    wait_shell: Duration::ZERO,
                    work_dir: data_dir.join("runs"),
                    data_dir,
                };
                let request = stock::Request {
                    version: stock::LATEST.into(),
                    factory_reset: *factory_reset,
                    backup: backup.clone(),
                };
                Run::nest_software(config, request)
            }),
        };
        self.logs = LogContext::default();
        self.task = Some(task);
        self.finished_at = None;
        self.popup_dismissed = false;
        self.card_height = 0.0;
        self.cancelled = false;
        self.logged = false;
        self.history_selected = None;
        self.log_text = None;
        match run {
            Ok(run) => {
                // What a setup started with is filled in at the next launch.
                if self.task.as_ref().is_some_and(|t| matches!(t, Task::SetUp | Task::BackupSetUp(_))) {
                    if let Err(e) = self.form.remember(&form::remembered_path()) {
                        log::warn!("{}: {e}", form::remembered_path().display());
                    }
                }
                self.run = Some(run);
            }
            Err(message) => self.logs.outcome = Some(Err(message)),
        }
    }

    /// Opens the picker for an image to restore from outside the folder.
    fn choose_restore_image(&mut self) {
        if self.pending_image.is_some() {
            return;
        }
        let dialog = rfd::AsyncFileDialog::new().add_filter(tr!("backup.image_filter"), &["bin"]);
        let (sender, receiver) = std::sync::mpsc::channel();
        spawn_dialog(Box::new(dialog.pick_file()), sender);
        self.pending_image = Some(receiver);
    }

    /// Takes the restore dialog's answer when it arrives and starts the restore.
    fn drain_image_dialog(&mut self) {
        if let Some(receiver) = self.pending_image.take() {
            match receiver.try_recv() {
                Ok(Some(path)) => self.start(Task::Restore(path)),
                Ok(None) => {}
                Err(_) => self.pending_image = Some(receiver),
            }
        }
    }

    /// A new report restarts the rate when a new stage begins: fewer bytes
    /// done than before, or a different total.
    fn on_transfer(&mut self, done: u64, next: u64, total: u64) {
        let now = Instant::now();
        match &mut self.logs.transfer {
            Some(t) if done >= t.done && total == t.total => (t.done, t.next, t.at) = (done, next, now),
            _ => self.logs.transfer = Some(Transfer { done, next, total, at: now, since: now, since_done: done }),
        }
    }

    /// Ends the phase under way, if one is.
    fn close_phase(&mut self, ok: bool) {
        if let Some(row) = self.logs.phases.last_mut().filter(|row| row.done.is_none()) {
            row.done = Some((row.started.elapsed(), ok));
        }
    }

    fn drain(&mut self) {
        let Some(run) = &self.run else { return };
        for event in run.events() {
            self.on_event(event);
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            // Only the steps stay: a status line lasts until the next
            // step begins or ends, a prompt until its step ends. The flow
            // sends a prompt just before the step that waits on it begins.
            Event::Begin(label) => {
                self.logs.notes.clear();
                if label == WAIT_USB_BOOT_STAGE {
                    self.sdp_wait = Some(Instant::now());
                } else {
                    self.logs.rows.push(Row { label, started: Instant::now(), done: None });
                }
            }
            Event::End { label, elapsed, ok } => {
                if label == WAIT_USB_BOOT_STAGE {
                    // The popup closes; only a failed wait joins the steps.
                    self.sdp_wait = None;
                    if !ok {
                        self.logs.rows.push(Row { label, started: Instant::now(), done: Some((elapsed, ok)) });
                    }
                } else if let Some(row) = self.logs.rows.iter_mut().rev().find(|r| r.label == label && r.done.is_none())
                {
                    row.done = Some((elapsed, ok));
                }
                self.logs.notes.clear();
                self.logs.waiting = None;
            }
            Event::Status(message) => self.logs.notes.push(message),
            Event::Device(description) => self.logs.device = Some(description),
            Event::Waiting(message) => self.logs.waiting = Some(message),
            Event::Transfer { done, next, total } => self.on_transfer(done, next, total),
            Event::Confirm(question, reply) => self.confirm = Some((question, reply)),
            Event::OfferUpdate(outdated, reply) => self.offer = Some((outdated, reply)),
            Event::Phase(phase) => {
                self.close_phase(true);
                self.logs.phases.push(PhaseRow { phase, started: Instant::now(), done: None });
            }
            Event::Done(result) => {
                self.close_phase(result.is_ok());
                self.flow_epoch += 1;
                self.sdp_wait = None;
                // A run called off at the download prompt leaves no log.
                if self.cancelled {
                    if let Some(folder) = unfr0zen_host::log_path().and_then(|p| p.parent().map(Path::to_path_buf)) {
                        unfr0zen_host::end_log();
                        let _ = std::fs::remove_dir_all(folder);
                    }
                }
                self.logged = unfr0zen_host::log_path().is_some();
                // U-Boot at its prompt: the page's terminal opens its console.
                if self.task == Some(Task::Uboot) && result.is_ok() {
                    self.uboot.auto_connect = true;
                }
                self.logs.outcome = Some(result);
                self.run = None;
                self.finished_at = Some(Instant::now());
                if self.page == Page::Logs {
                    self.refresh_history();
                }
                // A backup landed, or a restore read the folder's image.
                if let Some(out) = self.task.as_ref().and_then(Task::backup) {
                    self.maps.forget(out);
                }
                if self.task.as_ref().is_some_and(Task::is_nand) {
                    self.library.refresh();
                }
                // The flow's backup is whole once its checksum is written,
                // whether or not the setup after it went through; the page
                // does not count on a damaged one.
                if let Some(Task::BackupSetUp(out)) = &self.task {
                    if unfr0zen_host::nand::checksum_path(out).exists() && !unfr0zen_host::nand::is_damaged(out) {
                        self.flow_backup = Some(out.clone());
                    }
                }
            }
        }
    }
}

/// Makes the folder a backup goes in.
fn backup_folder(out: &Path) -> Result<(), String> {
    let dir = out.parent().filter(|dir| !dir.as_os_str().is_empty());
    dir.map_or(Ok(()), |dir| std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display())))
}

// The diamond3 boot logo's icy blue: the accent of every primary button.
const LOGO_BLUE: egui::Color32 = egui::Color32::from_rgb(0x81, 0xce, 0xfa);
pub(crate) const ACCENT: egui::Color32 = LOGO_BLUE;
/// Text on the accent fill.
pub(crate) const ON_ACCENT: egui::Color32 = egui::Color32::from_rgb(0x0b, 0x12, 0x1e);
pub(crate) const OK: egui::Color32 = egui::Color32::from_rgb(0x2e, 0xa0, 0x43);
pub(crate) const BAD: egui::Color32 = egui::Color32::from_rgb(0xd0, 0x33, 0x2e);
pub(crate) const WARN: egui::Color32 = egui::Color32::from_rgb(0xf2, 0x6a, 0x12);
// The shell's surfaces: the page, the sidebar, the title bar, the status bar.
const BG: egui::Color32 = egui::Color32::from_rgb(0x18, 0x1b, 0x21);
pub(crate) const SIDE: egui::Color32 = egui::Color32::from_rgb(0x14, 0x17, 0x1c);
const BAR: egui::Color32 = egui::Color32::from_rgb(0x1e, 0x22, 0x29);
pub(crate) const STATUS: egui::Color32 = egui::Color32::from_rgb(0x0e, 0x10, 0x14);
pub(crate) const INSET: egui::Color32 = egui::Color32::from_rgb(0x12, 0x15, 0x1a);
/// A card on the page: one shade lifted.
pub(crate) const CARD: egui::Color32 = egui::Color32::from_rgb(0x21, 0x25, 0x2d);
pub(crate) const LINE: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x2f, 0x39);
const NAV_SELECTED: egui::Color32 = egui::Color32::from_rgb(0x26, 0x2b, 0x35);
const NAV_HOVER: egui::Color32 = egui::Color32::from_rgb(0x1e, 0x22, 0x29);
pub(crate) const TEXT: egui::Color32 = egui::Color32::from_rgb(0xe6, 0xe8, 0xec);
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(0x9a, 0xa3, 0xb2);
const MAP_ROOT0: egui::Color32 = egui::Color32::from_rgb(0x3f, 0x7f, 0xc4);
const MAP_ROOT1: egui::Color32 = egui::Color32::from_rgb(0x3f, 0xb5, 0x9f);
const MAP_SYSTEM_CONFIG: egui::Color32 = egui::Color32::from_rgb(0xb5, 0x8c, 0xf0);
/// U-Boot in Fledge's orange, as its NAND map draws it.
const MAP_UBOOT: egui::Color32 = egui::Color32::from_rgb(0xf2, 0x6a, 0x12);
const MAP_ENV: egui::Color32 = egui::Color32::from_rgb(0xf3, 0xc5, 0x65);
const MAP_OTHER: egui::Color32 = egui::Color32::from_rgb(0x6b, 0x74, 0x86);
const MAP_ERASED: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x36, 0x45);
pub(crate) const DIM: egui::Color32 = egui::Color32::from_rgb(0x5c, 0x65, 0x75);

const TITLE_HEIGHT: f32 = 36.0;
const STATUS_HEIGHT: f32 = 24.0;
const SIDEBAR_WIDTH: f32 = 176.0;
const NAV_HEIGHT: f32 = 26.0;
/// The width macOS's traffic lights take at the title bar's left.
const TRAFFIC_LIGHTS: f32 = 66.0;
/// Each caption button's width at the title bar's right, outside macOS.
const CAPTION_BUTTON: f32 = 46.0;
const CLOSE_HOVER: egui::Color32 = egui::Color32::from_rgb(0xc4, 0x2b, 0x1c);
/// The backup detail pane's margin on each side of the map.
pub(crate) const DETAIL_MARGIN: f32 = 12.0;
/// The run's card: its width, the most of it the steps take, and how long
/// it stays after a success.
const POPUP_WIDTH: f32 = 420.0;
/// The close glyph's square.
const CLOSE_SIZE: f32 = 18.0;
const POPUP_MAX_HEIGHT: f32 = 600.0;
const POPUP_LINGER: Duration = Duration::from_millis(1500);
/// The Logs page's list: its text size, the gap between columns and the
/// padding at a row's left.
const HISTORY_FONT: f32 = 11.5;
/// The list's column titles.
const HISTORY_HEADER_FONT: f32 = 10.0;
/// The text of the steps in the Logs page's run pane.
const RUN_STEP_FONT: f32 = 12.0;
/// The share of the run pane's height its title and steps take at most.
const RUN_TOP_SHARE: f32 = 3.0 / 8.0;
const HISTORY_GAP: f32 = 10.0;
const HISTORY_PAD: f32 = 8.0;

/// A row of the Logs page's list: the folder's stamp (None for the live
/// run), when, the task, the result and its colour.
type HistoryRow = (Option<String>, String, String, &'static str, egui::Color32);

/// The list's column widths, fixed whatever runs it holds: a run's time
/// and duration, its task, its result's tag. Wider text is cut to fit.
const HISTORY_COLUMNS: [f32; 3] = [131.0, 118.0, 48.0];
/// Delete old logs removes runs older than this.
const LOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame_ui(ui);
    }
}

impl App {
    /// One frame: the shell around the page shown, then the dialogs.
    fn frame_ui(&mut self, ui: &mut egui::Ui) {
        self.drain();
        self.hold_close(ui.ctx());
        self.drain_image_dialog();
        self.form.track_device(&self.bus.current());
        if self.running() || self.pending_image.is_some() || self.form.dialog_pending() {
            // Often enough for the progress bar to glide through a piece under
            // way, and for a pending file dialog's answer to land the frame it
            // arrives in.
            let moving = self.logs.transfer.as_ref().is_some_and(|t| t.next > 0);
            ui.ctx().request_repaint_after(Duration::from_millis(if moving { 33 } else { 120 }));
        }

        self.title_bar(ui);
        self.status_bar(ui);
        self.sidebar(ui);
        let frame = egui::Frame::new().fill(BG).inner_margin(egui::Margin { left: 28, right: 28, top: 16, bottom: 4 });
        egui::CentralPanel::default().frame(frame).show(ui, |ui| match self.page {
            Page::SetUp => self.setup_page(ui),
            Page::Backups => self.backups_page(ui),
            Page::Logs => self.logs_page(ui),
            Page::Uboot => self.uboot_page(ui),
            Page::Boot => self.boot_page(ui),
            Page::Terminal => self.terminal_page(ui),
            Page::About => about::page(ui),
        });

        // One popup at a time: what needs an answer before the run's card,
        // and the update offer once the others have gone.
        let ctx = ui.ctx();
        if self.quit_asked {
            self.quit_ui(ctx);
        } else if self.confirm.is_some() {
            self.confirm_ui(ctx);
        } else if self.offer.is_some() {
            self.offer_ui(ctx);
        } else if self.sdp_wait.is_some() {
            self.sdp_ui(ctx);
        } else if self.delete.is_some() {
            self.delete_ui(ctx);
        } else if self.delete_logs {
            self.delete_logs_ui(ctx);
        } else if !self.run_popup(ctx) {
            let running = self.running();
            self.updates.dialog(ctx, running);
        }
        let window = ui.ctx().content_rect();
        let between_bars = egui::Rect::from_min_max(
            window.min + egui::vec2(0.0, TITLE_HEIGHT),
            window.max - egui::vec2(0.0, STATUS_HEIGHT),
        );
        self.backdrop.show(ui.ctx(), between_bars);
    }

    /// The breadcrumb.
    fn title_bar(&mut self, ui: &mut egui::Ui) {
        // Outside macOS the caption buttons sit flush with the window's right edge.
        let right = if cfg!(target_os = "macos") { 14 } else { 0 };
        let frame = egui::Frame::new().fill(BAR).inner_margin(egui::Margin { left: 14, right, top: 0, bottom: 0 });
        egui::Panel::top("title").exact_size(TITLE_HEIGHT).show_separator_line(false).frame(frame).show(ui, |ui| {
            // Undecorated outside macOS: the bar moves the window. Sensed
            // first, so the buttons drawn on it take their clicks.
            if !cfg!(target_os = "macos") {
                let bar = ui.interact(ui.max_rect(), ui.scope_id().with("drag"), egui::Sense::drag());
                if bar.drag_started_by(egui::PointerButton::Primary) {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
            }
            ui.horizontal_centered(|ui| {
                if cfg!(target_os = "macos") {
                    ui.add_space(TRAFFIC_LIGHTS);
                }
                // The name, with the zero in the accent and a glint now and then.
                let font = display(16.0);
                let time = ui.input(|input| input.time);
                // One section per letter whatever the colours: sections are
                // shaped apart, so merging equal neighbours, as append does,
                // would move the letters and the title bar as a glint passes.
                let mut name = egui::text::LayoutJob::single_section(NAME.into(), egui::TextFormat::default());
                name.sections = (0..NAME.len())
                    .map(|index| egui::text::LayoutSection {
                        leading_space: 0.0,
                        wrap_indent: 0.0,
                        byte_range: egui::text::ByteIndex(index)..egui::text::ByteIndex(index + 1),
                        format: egui::TextFormat::simple(font.clone(), name_color(index, time)),
                    })
                    .collect();
                slashed_zero_label(ui, name, NAME_ZERO, font.size, name_color(NAME_ZERO, time));
                ui.ctx().request_repaint_after(glint_wait(time));
                ui.label(egui::RichText::new("›").color(DIM));
                ui.label(egui::RichText::new(self.page.title()).font(medium(13.5)));
                if !cfg!(target_os = "macos") {
                    caption_buttons(ui);
                }
            });
        });
    }

    /// The pages, and the version at the foot.
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let frame =
            egui::Frame::new().fill(SIDE).inner_margin(egui::Margin { left: 10, right: 10, top: 12, bottom: 8 });
        egui::Panel::left("sidebar")
            .exact_size(SIDEBAR_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ui, |ui| {
                for page in Page::MAIN {
                    self.nav_item(ui, page);
                }
                section(ui, tr!("common.advanced"));
                for page in Page::ADVANCED {
                    self.nav_item(ui, page);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.add_space(2.0);
                    if !self.version.is_empty() {
                        ui.horizontal(|ui| {
                            ui.add_space(6.0);
                            let label = egui::Label::new(egui::RichText::new(self.version).size(11.0).color(DIM));
                            if !self.nav_locked()
                                && ui
                                    .add(label.sense(egui::Sense::click()))
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(tr!("nav.about_hint"))
                                    .clicked()
                            {
                                self.show(Page::About);
                            }
                        });
                    }
                    if let Some(notice) = self.updates.notice() {
                        ui.horizontal(|ui| {
                            ui.add_space(6.0);
                            let text = egui::RichText::new(notice).size(11.0).color(ACCENT);
                            let label = egui::Label::new(text).sense(egui::Sense::click());
                            if ui.add(label).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                                && self.updates.has_dialog()
                            {
                                self.updates.dialog_open = true;
                            }
                        });
                    }
                });
            });
    }

    /// One row of the sidebar: the page's name, lit when shown, dimmed while
    /// the sidebar is locked, with the backup count at its right end.
    fn nav_item(&mut self, ui: &mut egui::Ui, page: Page) {
        let locked = self.nav_locked();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), NAV_HEIGHT), egui::Sense::hover());
        let sense = if locked { egui::Sense::hover() } else { egui::Sense::click() };
        let response = ui.interact(rect, nav_id(page), sense);
        let selected = self.page == page;
        let fill = if selected {
            NAV_SELECTED
        } else if response.hovered() && !locked {
            NAV_HOVER
        } else {
            egui::Color32::TRANSPARENT
        };
        let painter = ui.painter();
        painter.rect_filled(rect, 6.0, fill);
        let color = if selected {
            ui.visuals().strong_text_color()
        } else if locked {
            DIM
        } else {
            MUTED
        };
        let font = if selected { medium(13.5) } else { egui::FontId::proportional(13.5) };
        nav_icon(painter, page, rect.left_center() + egui::vec2(16.0, 0.0), color);
        painter.text(rect.left_center() + egui::vec2(30.0, 0.0), egui::Align2::LEFT_CENTER, page.title(), font, color);
        let end = rect.right_center() - egui::vec2(10.0, 0.0);
        if page == Page::Backups && !self.library.entries.is_empty() {
            let text = self.library.entries.len().to_string();
            let galley = painter.layout_no_wrap(text, egui::FontId::proportional(10.5), MUTED);
            let badge = egui::Rect::from_center_size(
                end - egui::vec2(galley.size().x * 0.5 + 6.0, 0.0),
                galley.size() + egui::vec2(12.0, 4.0),
            );
            painter.rect_filled(badge, 8.0, LINE);
            painter.galley(badge.center() - galley.size() * 0.5, galley, MUTED);
        }
        let hint = match page {
            Page::SetUp => tr!("nav.setup_hint"),
            Page::Backups => tr!("nav.backups_hint"),
            Page::Logs => tr!("nav.logs_hint"),
            Page::About => tr!("nav.about_page_hint"),
            Page::Uboot => tr!("nav.uboot_hint"),
            Page::Boot => tr!("nav.boot_hint"),
            Page::Terminal => tr!("nav.terminal_hint"),
        };
        if !locked && response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(hint).clicked() {
            self.show(page);
        }
        ui.add_space(2.0);
    }

    /// The unit on USB, and whether a console is open.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::new().fill(STATUS).inner_margin(egui::Margin::symmetric(12, 0));
        egui::Panel::bottom("status").exact_size(STATUS_HEIGHT).show_separator_line(false).frame(frame).show(
            ui,
            |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let bus = self.bus.current();
                    dot(ui, bus_color(&bus));
                    ui.label(egui::RichText::new(bus.summary()).size(11.5).color(MUTED));
                    if self.shell.port_name().or(self.uboot.port_name()).is_some() {
                        ui.separator();
                        ui.label(egui::RichText::new(tr!("status.console_open")).size(11.5).color(ACCENT));
                    }
                });
            },
        );
    }

    /// The spinner and step of the task started from `page` while it runs,
    /// or how it ended.
    fn task_summary(&self, ui: &mut egui::Ui, page: Page) {
        if self.task.as_ref().map(Task::page) != Some(page) {
            return;
        }
        if self.running() {
            ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
            ui.label(egui::RichText::new(self.logs.current().unwrap_or(tr!("status.starting"))).color(MUTED));
        } else if let Some(outcome) = &self.logs.outcome {
            let (ok, text) = match outcome {
                Ok(t) => (true, t.as_str()),
                Err(t) => (false, t.as_str()),
            };
            outcome_mark(ui, ok, 14.0);
            let text = egui::RichText::new(text).color(if ok { OK } else { BAD });
            ui.add(egui::Label::new(text).truncate()).on_hover_text(text_of(outcome));
        }
    }

    fn backups_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr!("backup.title")).font(display(34.0)));
            ui.add_space(4.0);
            let dir = self.library.dir.clone();
            let short = short_path(&dir);
            if pill(ui, &short, ACCENT, INSET, true).on_hover_text(dir.display().to_string()).clicked() {
                let _ = std::fs::create_dir_all(&dir).and_then(|_| open_path(&dir));
            }
        });
        ui.add_space(2.0);
        ui.label(egui::RichText::new(tr!("backup.description")).color(MUTED));
        ui.add_space(10.0);
        // The actions as the set-up flow's: under a line, between even gaps.
        egui::Panel::bottom("backup_actions").show_separator_line(false).frame(egui::Frame::new()).show(ui, |ui| {
            setup::separator(ui);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // Wide enough for the longer label, so the two match.
                let size = egui::vec2(BACKUPS_BUTTON, BUTTON_HEIGHT);
                if accent_button_sized(ui, tr!("backup.create"), self.idle(), size)
                    .on_hover_text(tr!("backup.create_hint"))
                    .clicked()
                {
                    let out = self.library.fresh_path();
                    self.start(Task::Backup(out));
                }
                if setup::rounded_button(ui, tr!("backup.restore_file"), Look::Secondary, self.idle(), size)
                    .on_hover_text(tr!("backup.restore_file_hint"))
                    .clicked()
                {
                    self.choose_restore_image();
                }
            });
            ui.add_space(12.0);
        });
        // The pane holds the map exactly, whatever the display's pixel ratio.
        let detail_width = nandmap::width(ui.pixels_per_point()) + 2.0 * DETAIL_MARGIN;
        let frame =
            egui::Frame::new().fill(CARD).corner_radius(14).inner_margin(egui::Margin::same(DETAIL_MARGIN as i8));
        // Clear of the actions' line, as the set-up flow's cards are.
        let frame = frame.outer_margin(egui::Margin { bottom: 12, ..egui::Margin::ZERO });
        egui::Panel::right("backup_detail")
            .exact_size(detail_width)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ui, |ui| self.backup_detail(ui));
        egui::ScrollArea::vertical().id_salt("backups").auto_shrink([false, false]).show(ui, |ui| {
            ui.set_width(ui.available_width() - 16.0);
            self.backup_table(ui);
        });
    }

    /// The folder's images, one row each, the selected one lit.
    fn backup_table(&mut self, ui: &mut egui::Ui) {
        if self.library.entries.is_empty() {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(tr!("backup.empty")).font(medium(14.0)));
            ui.label(egui::RichText::new(tr!("backup.empty_hint")).color(MUTED));
            return;
        }
        // The name takes what the fixed columns leave.
        // Each column as wide as its widest value, its title at least; the
        // name takes what they leave.
        const GAP: f32 = 8.0;
        const ROW: f32 = 38.0;
        const CELL: f32 = 12.5;
        const RIGHT_MARGIN: f32 = 4.0;
        let header_font = egui::FontId::proportional(10.5);
        let measure = |text: &str, font: &egui::FontId| {
            ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font.clone(), DIM).size().x)
        };
        let column = |title: &'static str, values: &mut dyn Iterator<Item = String>| -> (&'static str, f32) {
            let widest = values.map(|v| measure(&v, &egui::FontId::proportional(CELL))).fold(0.0, f32::max);
            (title, widest.max(measure(&title.to_uppercase(), &header_font)).ceil())
        };
        let fixed: [(&str, f32); 6] = [
            column(tr!("common.device"), &mut self.library.entries.iter().map(|e| e.device_label().to_string())),
            column(tr!("backup.taken"), &mut self.library.entries.iter().map(|e| e.taken_label())),
            column(tr!("backup.size_column"), &mut self.library.entries.iter().map(|e| backups::size_label(e.size))),
            (
                "SHA-256",
                measure(tr!("backup.verified"), &egui::FontId::proportional(11.0))
                    .max(measure("SHA-256", &header_font))
                    + 14.0,
            ),
            ("", 16.0),
            ("", 16.0),
        ];
        let width = ui.available_width();
        let name_width = (width - RIGHT_MARGIN - fixed.iter().map(|(_, w)| w + GAP).sum::<f32>()).max(80.0);
        let columns: Vec<(&str, f32)> =
            std::iter::once((tr!("backup.image_column"), name_width)).chain(fixed).collect();
        // The header.
        let (header, _) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::hover());
        let mut x = header.left() + 8.0;
        for (title, w) in &columns {
            ui.painter().text(
                egui::pos2(x, header.center().y),
                egui::Align2::LEFT_CENTER,
                title.to_uppercase(),
                egui::FontId::proportional(10.5),
                setup::LABEL,
            );
            x += w + GAP;
        }
        ui.painter().hline(header.x_range(), header.bottom(), egui::Stroke::new(1.0, LINE));
        let idle = self.idle();
        let mut clicked = None;
        let mut delete = None;
        for (i, entry) in self.library.entries.iter().enumerate() {
            let (rect, response) = ui.allocate_exact_size(egui::vec2(width, ROW), egui::Sense::click());
            // The icons, on top of the row so their clicks do not select it.
            let icon_at = |column: usize| {
                egui::pos2(
                    rect.left() + name_width + GAP + fixed[..column].iter().map(|(_, w)| w + GAP).sum::<f32>() + 8.0,
                    rect.center().y,
                )
            };
            let icon_rect = |at: egui::Pos2| egui::Rect::from_center_size(at, egui::vec2(24.0, 24.0));
            let (reveal_at, trash_at) = (icon_at(4), icon_at(5));
            let reveal = ui.interact(icon_rect(reveal_at), reveal_id(&entry.path), egui::Sense::click());
            let sense = if idle { egui::Sense::click() } else { egui::Sense::hover() };
            let trash = ui.interact(icon_rect(trash_at), delete_id(&entry.path), sense);
            let selected = Some(&entry.path) == self.library.selected.as_ref();
            let fill = if selected {
                NAV_SELECTED
            } else if response.hovered() || reveal.hovered() || trash.hovered() {
                NAV_HOVER
            } else {
                egui::Color32::TRANSPARENT
            };
            ui.painter().rect_filled(rect, 10.0, fill);
            let text_color = ui.visuals().text_color();
            let cells = [entry.device_label().to_string(), entry.taken_label(), backups::size_label(entry.size)];
            let mut x = rect.left() + 8.0;
            let name = truncated(ui, entry.name(), medium(13.0), ui.visuals().strong_text_color(), name_width - 8.0);
            ui.painter().galley(egui::pos2(x, rect.center().y - name.size().y * 0.5), name, text_color);
            x += name_width + GAP - 8.0;
            for (text, (_, w)) in cells.iter().zip(&fixed) {
                let galley = truncated(ui, text.clone(), egui::FontId::proportional(CELL), text_color, *w);
                ui.painter().galley(egui::pos2(x, rect.center().y - galley.size().y * 0.5), galley, text_color);
                x += w + GAP;
            }
            let (text, fg, bg) = match &entry.checksum {
                _ if entry.damaged => (tr!("backup.damaged"), BAD, BAD.gamma_multiply(0.18)),
                Some(_) => (tr!("backup.verified"), OK, OK.gamma_multiply(0.18)),
                None => (tr!("backup.no_checksum"), WARN, WARN.gamma_multiply(0.18)),
            };
            paint_pill(ui, egui::pos2(x, rect.center().y), text, fg, bg);
            folder_icon(ui.painter(), reveal_at, ACCENT);
            trash_icon(ui.painter(), trash_at, if idle { BAD } else { BAD.gamma_multiply(0.45) });
            if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                clicked = Some(i);
            }
            if reveal.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tr!("backup.reveal_hint")).clicked()
            {
                let _ = entry.path.parent().map(open_path);
            }
            if idle
                && trash
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tr!("backup.delete_hint"))
                    .clicked()
            {
                delete = Some(i);
            }
        }
        if let Some(i) = clicked {
            self.library.selected = Some(self.library.entries[i].path.clone());
        }
        if let Some(i) = delete {
            self.delete = Some(self.library.entries[i].path.clone());
        }
    }

    /// The selected backup: what is known of it, and what can be done with it.
    fn backup_detail(&mut self, ui: &mut egui::Ui) {
        let Some(entry) = self.library.selected().cloned() else {
            ui.label(egui::RichText::new(tr!("backup.select")).color(MUTED));
            return;
        };
        ui.spacing_mut().item_spacing.y = 8.0;
        // Cut rather than wrapped: a name has no break in it, and one wider
        // than the pane would widen everything under it.
        ui.add(egui::Label::new(egui::RichText::new(entry.name()).font(medium(12.5))).truncate())
            .on_hover_text(entry.name());
        match entry.device.and_then(|device| self.maps.get(&entry.path, device, ui.ctx())) {
            Some(map) => {
                let colors = nandmap::Colors {
                    uboot: MAP_UBOOT,
                    env: MAP_ENV,
                    system_config: MAP_SYSTEM_CONFIG,
                    root0: MAP_ROOT0,
                    root1: MAP_ROOT1,
                    other: MAP_OTHER,
                    erased: MAP_ERASED,
                    bad: BAD,
                };
                nandmap::draw(ui, &map, colors);
                nandmap::legend(ui, &map, colors);
                ui.label(egui::RichText::new(map.summary()).size(12.0).color(MUTED));
            }
            None => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(12.0).color(ACCENT));
                    ui.label(egui::RichText::new(tr!("backup.reading")).size(12.0).color(MUTED));
                });
            }
        }
        ui.add_space(2.0);
        ui.label(egui::RichText::new("SHA-256").size(11.0).color(DIM));
        match &entry.checksum {
            Some(sum) => {
                ui.add(egui::Label::new(egui::RichText::new(sum).monospace().size(11.5).color(MUTED)).wrap());
            }
            None => {
                ui.label(egui::RichText::new(tr!("backup.checksum_required")).size(12.0).color(WARN));
            }
        }
        ui.add(egui::Label::new(egui::RichText::new(short_path(&entry.path)).size(11.5).color(DIM)).wrap());
        let idle = self.idle();
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            // As wide as the page's other actions, within the pane's margin;
            // laid out in a row, as theirs are, so its label is centred.
            let size = egui::vec2(BACKUPS_BUTTON, BUTTON_HEIGHT);
            let restore = ui
                .allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    accent_button_sized(ui, tr!("backup.restore"), idle && entry.checksum.is_some(), size)
                })
                .inner;
            if restore
                .on_hover_text(tr!("backup.restore_hint"))
                .on_disabled_hover_text(if entry.checksum.is_none() {
                    tr!("backup.restore_disabled_checksum")
                } else {
                    tr!("run.disabled_busy")
                })
                .clicked()
            {
                self.start(Task::Restore(entry.path.clone()));
            }
        });
    }

    /// The running NAND stage and its transfer.
    fn nand_progress(&self, ui: &mut egui::Ui) {
        let running = self.running();
        let stage = self.logs.current().unwrap_or(if running { tr!("run.starting") } else { tr!("run.done") });
        ui.label(egui::RichText::new(stage).font(medium(14.0)));
        // The bar and the line under it together: reports can be 64 MiB apart.
        // A run that ended stands at what it reported.
        let position = |t: &Transfer| if running { t.shown() } else { t.done };
        let fraction = self.logs.transfer.as_ref().map_or(0.0, |t| position(t) as f32 / t.total.max(1) as f32);
        // A rounded track, lit in the accent to the share done; none before
        // there is any.
        let width = ui.available_width();
        let (bar, _) = ui.allocate_exact_size(egui::vec2(width, 20.0), egui::Sense::hover());
        ui.painter().rect_filled(bar, 10.0, setup::TRACK);
        if fraction > 0.0 {
            let lit = egui::Rect::from_min_size(
                bar.min,
                egui::vec2((bar.width() * fraction.min(1.0)).max(bar.height()), bar.height()),
            );
            ui.painter().rect_filled(lit, 10.0, ACCENT.gamma_multiply(0.8));
        }
        ui.painter().text(
            bar.center(),
            egui::Align2::CENTER_CENTER,
            tr!("transfer.percent", percent = format!("{:.0}", fraction * 100.0)),
            medium(12.0),
            ui.visuals().strong_text_color(),
        );
        if let Some(t) = &self.logs.transfer {
            let (size, speed, left) = transfer_texts(position(t), t.next, t.total, t.speed());
            let font = egui::FontId::proportional(11.5);
            let (row, _) = ui.allocate_exact_size(egui::vec2(width, font.size + 4.0), egui::Sense::hover());
            let painter = ui.painter();
            painter.text(row.left_center(), egui::Align2::LEFT_CENTER, size, font.clone(), MUTED);
            painter.text(row.center(), egui::Align2::CENTER_CENTER, speed, font.clone(), MUTED);
            painter.text(row.right_center(), egui::Align2::RIGHT_CENTER, left, font, MUTED);
        }
    }

    /// The runs: the live one and every log folder, with the shown run's
    /// steps and log beside them.
    fn logs_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(tr!("page.logs")).font(display(34.0)));
            ui.add_space(4.0);
            let dir = Self::logs_dir();
            if pill(ui, &short_path(&dir), ACCENT, INSET, true).on_hover_text(dir.display().to_string()).clicked() {
                let _ = std::fs::create_dir_all(&dir).and_then(|_| open_path(&dir));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if setup::small_button(ui, tr!("logs.delete_old"), Look::Secondary, !self.history.is_empty())
                    .on_hover_text(tr!("logs.delete_old_hint"))
                    .clicked()
                {
                    self.delete_logs = true;
                }
            });
        });
        ui.add_space(2.0);
        ui.label(egui::RichText::new(tr!("logs.description")).color(MUTED));
        ui.add_space(10.0);
        // The list keeps one width; the run pane takes the rest.
        let rows = self.history_rows();
        let columns = HISTORY_COLUMNS;
        // Only enough past the last column for the scrollbar, then a small gap
        // to the pane, so the pane keeps as much width as it can.
        let list_width = columns.iter().sum::<f32>() + HISTORY_GAP * 2.0 + 8.0;
        let pane_width = (ui.available_width() - list_width - 6.0).max(200.0);
        let frame = egui::Frame::new().fill(CARD).corner_radius(14).inner_margin(egui::Margin::same(16));
        egui::Panel::right("run_pane")
            .exact_size(pane_width)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ui, |ui| self.run_pane(ui));
        egui::ScrollArea::vertical().id_salt("history").auto_shrink([false, false]).show(ui, |ui| {
            ui.set_width(ui.available_width() - 6.0);
            self.history_table(ui, rows, columns);
        });
    }

    /// The list's rows: the live run first, then the folder's; the live
    /// run's own folder is listed under it once it has one, so it is left
    /// out. Each: the folder's stamp (None for the live run), when, the
    /// task, the result and its colour.
    fn history_rows(&self) -> Vec<HistoryRow> {
        let live_stamp =
            unfr0zen_host::log_path().and_then(|p| p.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()));
        let live = self.task.as_ref().filter(|_| self.live_listed()).map(|task| {
            let (result, color) = match (&self.logs.outcome, self.running()) {
                (_, true) => (tr!("logs.running"), ACCENT),
                (Some(Ok(_)), _) => (tr!("logs.ok"), OK),
                (Some(Err(_)), _) => (tr!("logs.failed"), BAD),
                (None, false) => ("—", MUTED),
            };
            (None::<String>, tr!("logs.now").to_string(), task.title().to_string(), result, color)
        });
        live.into_iter()
            .chain(self.history.iter().filter(|r| self.task.is_none() || Some(&r.stamp) != live_stamp.as_ref()).map(
                |run| {
                    let (result, color) = if run.ok() { (tr!("logs.ok"), OK) } else { (tr!("logs.failed"), BAD) };
                    let when = tr!("logs.run_when", when = run.when, seconds = format!("{:.0}", run.elapsed()));
                    (Some(run.stamp.clone()), when, run.title().to_string(), result, color)
                },
            ))
            .collect()
    }

    /// One row per run, the live one first, the shown one lit, in columns
    /// of the given widths.
    fn history_table(&mut self, ui: &mut egui::Ui, rows: Vec<HistoryRow>, columns: [f32; 3]) {
        const ROW: f32 = 28.0;
        let [when_width, task_width, result_width] = columns;
        let width = ui.available_width();
        let (header, _) = ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::hover());
        let mut x = header.left() + HISTORY_PAD;
        for (title, w) in [
            (tr!("logs.run_column"), when_width),
            (tr!("logs.task_column"), task_width),
            (tr!("logs.result_column"), result_width),
        ] {
            ui.painter().text(
                egui::pos2(x, header.center().y),
                egui::Align2::LEFT_CENTER,
                title.to_uppercase(),
                egui::FontId::proportional(HISTORY_HEADER_FONT),
                setup::LABEL,
            );
            x += w + HISTORY_GAP;
        }
        ui.painter().hline(header.x_range(), header.bottom(), egui::Stroke::new(1.0, LINE));
        let text_color = ui.visuals().text_color();
        if rows.is_empty() {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(tr!("logs.empty")).font(medium(14.0)));
            return;
        }
        let mut clicked = None;
        for (stamp, when, task, result, color) in rows {
            let (rect, response) = ui.allocate_exact_size(egui::vec2(width, ROW), egui::Sense::click());
            let selected = stamp == self.history_selected && (stamp.is_some() || self.task.is_some());
            let fill = if selected {
                NAV_SELECTED
            } else if response.hovered() {
                NAV_HOVER
            } else {
                egui::Color32::TRANSPARENT
            };
            ui.painter().rect_filled(rect, 10.0, fill);
            let mut x = rect.left() + HISTORY_PAD;
            let font = if stamp.is_none() { medium(HISTORY_FONT) } else { egui::FontId::proportional(HISTORY_FONT) };
            let galley = truncated(ui, when, font, text_color, when_width);
            ui.painter().galley(egui::pos2(x, rect.center().y - galley.size().y * 0.5), galley, text_color);
            x += when_width + HISTORY_GAP;
            let galley = truncated(ui, task, egui::FontId::proportional(HISTORY_FONT), text_color, task_width);
            ui.painter().galley(egui::pos2(x, rect.center().y - galley.size().y * 0.5), galley, text_color);
            x += task_width + HISTORY_GAP;
            paint_pill(ui, egui::pos2(x, rect.center().y), result, color, color.gamma_multiply(0.18));
            if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                clicked = Some(stamp);
            }
        }
        if let Some(stamp) = clicked {
            self.history_selected = stamp;
            self.log_text = None;
        }
    }

    /// The shown run: its steps, then its log with a filter, and the actions.
    fn run_pane(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing.y = 6.0;
        // The title and steps end here at most; the log has the rest.
        let top_end = ui.cursor().top() + ui.available_height() * RUN_TOP_SHARE;
        let live = self.history_selected.is_none() && self.live_listed();
        let run = self.history_selected.as_ref().and_then(|s| self.history.iter().find(|r| &r.stamp == s)).cloned();
        let path = match (&run, live) {
            (Some(run), _) => Some(run.log_path()),
            (None, true) => unfr0zen_host::log_path(),
            _ => None,
        };
        let (title, subtitle) = match (&run, live) {
            (Some(run), _) => {
                (run.title().to_string(), tr!("logs.run_version", when = run.when, version = run.version))
            }
            (None, true) => {
                (self.task.as_ref().map(Task::title).unwrap_or_default().to_string(), tr!("logs.now").to_string())
            }
            _ => {
                ui.label(egui::RichText::new(tr!("logs.select")).color(MUTED));
                return;
            }
        };
        ui.label(egui::RichText::new(title).font(medium(13.0)));
        ui.label(egui::RichText::new(subtitle).size(11.0).color(MUTED));
        ui.add_space(2.0);
        let steps_height = (top_end - ui.cursor().top()).max(40.0);
        egui::ScrollArea::vertical()
            .id_salt("run_steps")
            .max_height(steps_height)
            .auto_shrink([false, true])
            .stick_to_bottom(live)
            .show(ui, |ui| {
                ui.set_width(ui.available_width() - 12.0);
                // The live run and a past one read the same.
                ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(RUN_STEP_FONT));
                ui.spacing_mut().item_spacing.y = 4.0;
                if live {
                    self.progress_ui(ui);
                } else if let Some(run) = &run {
                    for step in &run.steps {
                        ui.horizontal(|ui| {
                            outcome_mark(ui, step.ok, 14.0);
                            ui.label(&step.label);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(
                                    egui::RichText::new(tr!("run.elapsed", seconds = format!("{:.1}", step.elapsed)))
                                        .color(DIM),
                                );
                            });
                        });
                    }
                    if let Some(failure) = &run.failure {
                        ui.add(egui::Label::new(egui::RichText::new(failure).color(BAD)).wrap());
                    }
                }
            });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(path) = &path {
                    if setup::small_button(ui, tr!("logs.reveal"), Look::Secondary, true)
                        .on_hover_text(tr!("logs.reveal_hint"))
                        .clicked()
                    {
                        let _ = path.parent().map(open_path);
                    }
                }
                let width = ui.available_width();
                setup::small_boxed(
                    ui,
                    egui::TextEdit::singleline(&mut self.log_filter).hint_text(tr!("logs.filter")),
                    width,
                )
                .on_hover_text(tr!("logs.filter_hint"));
            });
        });
        // The log is read once per run shown; the live one's new lines as
        // they are written.
        let text = match path {
            Some(path) => {
                let key = path.display().to_string();
                match &mut self.log_text {
                    Some((shown, text)) if *shown == key => {
                        if live {
                            logs::read_more(&path, text);
                        }
                    }
                    _ => self.log_text = Some((key, std::fs::read_to_string(&path).unwrap_or_default())),
                }
                self.log_text.as_ref().map(|(_, t)| t.clone()).unwrap_or_default()
            }
            None => String::new(),
        };
        let filter = self.log_filter.to_lowercase();
        let shown: String = if filter.is_empty() {
            text
        } else {
            text.lines().filter(|l| l.to_lowercase().contains(&filter)).collect::<Vec<_>>().join("\n")
        };
        let frame = egui::Frame::new().fill(STATUS).corner_radius(10).inner_margin(egui::Margin::same(10));
        frame.show(ui, |ui| {
            ui.set_min_height(ui.available_height() - 20.0);
            egui::ScrollArea::both().id_salt("run_log").auto_shrink([false, false]).stick_to_bottom(live).show(
                ui,
                |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(shown).monospace().size(11.0)).extend().selectable(true),
                    );
                },
            );
        });
    }

    /// The question before old logs go.
    fn delete_logs_ui(&mut self, ctx: &egui::Context) {
        if !self.delete_logs {
            return;
        }
        let response = backdrop::modal(ctx, "delete_logs").show(ctx, |ui| {
            ui.set_max_width(340.0);
            dialog_title(ui, tr!("logs.delete_title"));
            ui.add(egui::Label::new(tr!("logs.delete_description")).wrap());
            let mut answer = None;
            ui.horizontal(|ui| {
                if setup::page_button(ui, tr!("common.cancel"), Look::Secondary, true).clicked() {
                    answer = Some(false);
                }
                if setup::page_button(ui, tr!("common.delete"), Look::Danger, true).clicked() {
                    answer = Some(true);
                }
            });
            answer
        });
        match response.inner {
            Some(true) => {
                let live = unfr0zen_host::log_path()
                    .and_then(|p| p.parent()?.file_name().map(|n| n.to_string_lossy().into_owned()));
                logs::delete_older(&self.history, LOG_RETENTION, live.as_deref());
                self.refresh_history();
                self.delete_logs = false;
            }
            Some(false) => self.delete_logs = false,
            None if response.should_close() => self.delete_logs = false,
            None => {}
        }
    }

    fn terminal_page(&mut self, ui: &mut egui::Ui) {
        page_header(ui, tr!("page.terminal"), tr!("console.description"));
        ui.add_space(8.0);
        let idle = !self.running() && !self.uboot.connected() && self.pending_image.is_none();
        self.shell.ui(ui, idle);
    }

    /// Recovery U-Boot: loaded over USB, then its prompt in the terminal.
    fn uboot_page(&mut self, ui: &mut egui::Ui) {
        self.command_page(ui, Task::Uboot, tr!("uboot.description"), tr!("task.uboot"));
        ui.add_space(10.0);
        let idle = !self.running() && !self.shell.connected() && self.pending_image.is_none();
        self.uboot.ui(ui, idle);
    }

    /// Rescue, and under it Nest's own software for a gen 1 or gen 2.
    fn boot_page(&mut self, ui: &mut egui::Ui) {
        self.command_page(ui, Task::Boot, tr!("boot.description"), tr!("task.boot"));
        // Only with one of them on USB, or while its install runs (the unit
        // leaves USB as it restarts).
        let probe = Task::NestSoftware { backup: PathBuf::new(), factory_reset: false };
        let installing = self.running() && matches!(self.task, Some(Task::NestSoftware { .. }));
        if !self.command_target_on_bus(&probe) && !installing {
            return;
        }
        ui.add_space(20.0);
        setup::separator(ui);
        ui.add_space(12.0);
        ui.label(egui::RichText::new(tr!("nest_software.title")).font(medium(17.0)).color(TEXT));
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                egui::RichText::new(tr!("nest_software.description", version = stock::LATEST)).color(MUTED),
            )
            .wrap(),
        );
        ui.add_space(12.0);
        let idle = self.idle();
        setup::toggle_card(
            ui,
            &mut self.factory_reset,
            idle,
            tr!("nest_software.factory_reset"),
            tr!("nest_software.factory_reset_about"),
        );
        ui.horizontal(|ui| {
            if accent_button(
                ui,
                &tr!("nest_software.install", version = stock::LATEST),
                idle && self.command_target_on_bus(&probe),
            )
            .on_disabled_hover_text(tr!("nest_software.disabled"))
            .clicked()
            {
                let backup = self.library.fresh_path();
                self.start(Task::NestSoftware { backup, factory_reset: self.factory_reset });
            }
            if matches!(self.task, Some(Task::NestSoftware { .. })) {
                self.task_summary(ui, Page::Boot);
            }
        });
    }

    /// One supported unit on USB in any mode. Recovery U-Boot needs an i.MX6.
    fn command_target_on_bus(&self, task: &Task) -> bool {
        matches!(self.bus.current(), Bus::One(seen) if command_devices(task).contains(&seen.device))
    }

    /// An advanced command's page: what it does, its button, and how it went.
    fn command_page(&mut self, ui: &mut egui::Ui, task: Task, about: &str, button: &str) {
        page_header(ui, task.title(), about);
        let bus = self.bus.current();
        let devices = command_devices(&task);
        let other = match &bus {
            Bus::One(seen) if !devices.contains(&seen.device) => Some(seen.device),
            _ => None,
        };
        let disabled = if task == Task::Boot { tr!("command.disabled_learning") } else { tr!("command.disabled") };
        ui.add_space(8.0);
        // Boot takes every generation there is to name.
        if task != Task::Boot {
            ui.label(egui::RichText::new(tr!("command.imx6_only")).color(MUTED));
        }
        if let Some(device) = other {
            ui.label(egui::RichText::new(tr!("command.connected_device", device = device.description())).color(WARN));
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            // Only with a unit it acts on on USB, in any mode, is there one to act on.
            if accent_button(ui, button, self.idle() && self.command_target_on_bus(&task))
                .on_hover_text(about)
                .on_disabled_hover_text(disabled)
                .clicked()
            {
                self.start(task.clone());
            }
            // Booting says how it went on its card and in the status bar.
            if task != Task::Boot {
                self.task_summary(ui, task.page());
            }
        });
    }

    /// The run's steps in a card over the window, growing as they come:
    /// up from the first step, so a run that starts by waiting for download
    /// mode opens on that prompt alone; not to be dismissed while it runs,
    /// gone by itself a moment after a success, kept after a failure until
    /// closed, with a link to its log.
    /// The Logs page shows the run itself. Returns whether the card is up.
    fn run_popup(&mut self, ctx: &egui::Context) -> bool {
        let Some(task) = &self.task else { return false };
        // The flow's run shows on Set up and in the status bar, never as a card.
        if self.page == Page::Logs || self.popup_dismissed || self.flow_run {
            return false;
        }
        let outcome = self.logs.outcome.as_ref();
        let shown = match (self.running(), outcome, self.finished_at) {
            (true, _, _) => !self.logs.rows.is_empty(),
            (false, Some(Ok(_)), Some(at)) => at.elapsed() < POPUP_LINGER,
            (false, Some(Err(_)), _) => true,
            _ => false,
        };
        if !shown {
            return false;
        }
        if !self.running() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let (nand, failed) = (task.is_nand(), matches!(outcome, Some(Err(_))));
        // A failed run's card says so where a running one says what it does.
        let doing = if failed { tr!("run.failed_title") } else { task.doing() };
        let mut close = false;
        let mut to_logs = false;
        let response = backdrop::modal(ctx, "run_popup").show(ctx, |ui| {
            ui.set_width(POPUP_WIDTH);
            ui.spacing_mut().item_spacing.y = 5.0;
            // The steps a size smaller than the pages' text.
            ui.style_mut().text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(13.0));
            // The steps' region takes its content's measured height, up to
            // the card's most: inside a card an area only grows when asked,
            // and a scroll region never asks.
            let height = self.card_height.clamp(ui.spacing().interact_size.y, POPUP_MAX_HEIGHT);
            let scroll = egui::ScrollArea::vertical()
                .id_salt("run_popup_steps")
                .min_scrolled_height(height)
                .max_height(height)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width() - 12.0);
                    // The action in place of the word Device, before the unit;
                    // a failed run's close button at the right.
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(doing).font(medium(14.0)).color(MUTED));
                        if let Some(device) = &self.logs.device {
                            // One line always: cut at what the close button leaves.
                            let room = ui.available_width()
                                - if failed { CLOSE_SIZE + ui.spacing().item_spacing.x } else { 0.0 };
                            let height = ui.spacing().interact_size.y;
                            ui.allocate_ui_with_layout(
                                egui::vec2(room, height),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(egui::Label::new(egui::RichText::new(device).strong()).truncate())
                                        .on_hover_text(device);
                                },
                            );
                        }
                        if failed {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                close = close_button(ui).clicked();
                            });
                        }
                    });
                    // A success's line, with its path and checksum, is for
                    // the log: the card leaves too soon to read it.
                    self.steps_ui(ui, failed);
                    if nand && self.logs.transfer.is_some() {
                        ui.add_space(6.0);
                        self.nand_progress(ui);
                    }
                    if failed && self.logged {
                        let link = egui::Label::new(egui::RichText::new(tr!("run.logs_link")).size(12.5).color(ACCENT))
                            .sense(egui::Sense::click());
                        to_logs = ui.add(link).on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
                    }
                });
            let content = scroll.content_size.y;
            if (content - self.card_height).abs() > 0.5 {
                self.card_height = content;
                ctx.request_repaint();
            }
        });
        // Only a failed run's card closes on the backdrop or Escape.
        if close || to_logs || (failed && response.should_close()) {
            self.popup_dismissed = true;
        }
        if to_logs {
            self.show(Page::Logs);
        }
        true
    }

    /// The USB download mode dialog: the time left in a searching ring, and
    /// what to do. Cancel, clicking the backdrop or pressing Escape
    /// dismisses it and cancels the wait.
    fn sdp_ui(&mut self, ctx: &egui::Context) {
        let Some(since) = self.sdp_wait else { return };
        let left = WAIT_USB.saturating_sub(since.elapsed()).as_secs();
        let holding = self.logs.waiting.is_some();
        let response = backdrop::modal(ctx, "enter_sdp").show(ctx, |ui| {
            ui.set_width(520.0);
            ui.horizontal_top(|ui| {
                setup::waiting_ring(ui, 120.0, &format!("{}:{:02}", left / 60, left % 60), tr!("download.left"));
                ui.add_space(20.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    dialog_title(ui, tr!("download.title"));
                    setup::numbered(ui, 1, tr!("download.connect"));
                    if holding {
                        setup::numbered(ui, 2, tr!("download.hold_button"));
                    }
                });
            });
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                setup::page_button(ui, tr!("common.cancel"), Look::Secondary, true).clicked()
            })
            .inner
        });
        if response.inner || response.should_close() {
            if let Some(run) = &self.run {
                run.cancel_wait();
                self.cancelled = true;
                self.popup_dismissed = true;
            }
        }
    }

    /// Holds a close back while a run writes to the unit, until the person
    /// chooses: quitting mid-write can leave the thermostat unable to start.
    fn hold_close(&mut self, ctx: &egui::Context) {
        if !self.running() {
            self.quit_asked = false;
        } else if ctx.input(|i| i.viewport().close_requested()) && !self.quit_anyway {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.quit_asked = true;
        }
    }

    fn quit_ui(&mut self, ctx: &egui::Context) {
        let response = backdrop::modal(ctx, "confirm_quit").show(ctx, |ui| {
            ui.set_max_width(340.0);
            dialog_title(ui, tr!("quit.title"));
            ui.add(egui::Label::new(tr!("quit.description")).wrap());
            let mut answer = None;
            ui.horizontal(|ui| {
                if setup::page_button(ui, tr!("quit.keep_running"), Look::Secondary, true).clicked() {
                    answer = Some(false);
                }
                if setup::page_button(ui, tr!("quit.anyway"), Look::Danger, true).clicked() {
                    answer = Some(true);
                }
            });
            answer
        });
        match response.inner {
            Some(true) => {
                self.quit_anyway = true;
                self.quit_asked = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Some(false) => self.quit_asked = false,
            None if response.should_close() => self.quit_asked = false,
            None => {}
        }
    }

    fn confirm_ui(&mut self, ctx: &egui::Context) {
        let Some((question, _)) = &self.confirm else { return };
        let question = question.clone();
        let answer = backdrop::modal(ctx, "confirm_restore")
            .show(ctx, |ui| {
                ui.set_max_width(320.0);
                dialog_title(ui, tr!("backup.restore_title"));
                ui.add(egui::Label::new(question).wrap());
                let mut answer = None;
                ui.horizontal(|ui| {
                    if setup::page_button(ui, tr!("common.cancel"), Look::Secondary, true).clicked() {
                        answer = Some(false);
                    }
                    if setup::page_button(ui, tr!("backup.erase_restore"), Look::Danger, true).clicked() {
                        answer = Some(true);
                    }
                });
                answer
            })
            .inner;
        if let Some(yes) = answer {
            if let Some((_, reply)) = self.confirm.take() {
                let _ = reply.send(yes);
            }
        }
    }

    /// The setup's offer to update a unit's Nest software, too old for it,
    /// first; Cancel stops the run.
    fn offer_ui(&mut self, ctx: &egui::Context) {
        let Some((outdated, _)) = &self.offer else { return };
        let installed = outdated.installed.as_deref().unwrap_or(tr!("update_first.unknown"));
        let text = tr!("update_first.versions", installed = installed, oldest = stock::OLDEST_SUPPORTED);
        let reset = match outdated.factory_reset {
            true => tr!("update_first.reset", latest = outdated.latest),
            false => tr!("update_first.kept", latest = outdated.latest),
        };
        let answer = backdrop::modal(ctx, "offer_update")
            .show(ctx, |ui| {
                ui.set_max_width(360.0);
                dialog_title(ui, tr!("update_first.title"));
                ui.add(egui::Label::new(text).wrap());
                ui.add(egui::Label::new(egui::RichText::new(reset).color(MUTED)).wrap());
                let mut answer = None;
                ui.horizontal(|ui| {
                    if setup::page_button(ui, tr!("update_first.skip"), Look::Secondary, true).clicked() {
                        answer = Some(false);
                    }
                    let update = tr!("update_first.update", latest = outdated.latest);
                    if setup::page_button(ui, &update, Look::Primary, true).clicked() {
                        answer = Some(true);
                    }
                });
                answer
            })
            .inner;
        if let Some(yes) = answer {
            if let Some((_, reply)) = self.offer.take() {
                let _ = reply.send(yes);
            }
        }
    }

    fn delete_ui(&mut self, ctx: &egui::Context) {
        let Some(path) = self.delete.clone() else { return };
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let response = backdrop::modal(ctx, "confirm_delete").show(ctx, |ui| {
            ui.set_max_width(320.0);
            dialog_title(ui, tr!("backup.delete_title"));
            ui.add(egui::Label::new(tr!("backup.delete_description", name = name)).wrap());
            let mut answer = None;
            ui.horizontal(|ui| {
                if setup::page_button(ui, tr!("common.cancel"), Look::Secondary, true).clicked() {
                    answer = Some(false);
                }
                if setup::page_button(ui, tr!("common.delete"), Look::Danger, true).clicked() {
                    answer = Some(true);
                }
            });
            answer
        });
        match response.inner {
            Some(true) => {
                self.maps.forget(&path);
                if let Err(e) = self.library.delete(&path) {
                    self.logs.outcome = Some(Err(format!("{}: {e}", path.display())));
                }
                self.delete = None;
            }
            Some(false) => self.delete = None,
            None if response.should_close() => self.delete = None,
            None => {}
        }
    }

    fn progress_ui(&self, ui: &mut egui::Ui) {
        if let Some(device) = &self.logs.device {
            ui.horizontal_top(|ui| {
                ui.label(egui::RichText::new(tr!("common.device")).color(MUTED));
                ui.add(egui::Label::new(egui::RichText::new(device).strong()).wrap());
            });
        }
        self.steps_ui(ui, true);
    }

    /// The steps, notes and prompt, without the unit's line, and the
    /// outcome when `with_outcome`.
    fn steps_ui(&self, ui: &mut egui::Ui, with_outcome: bool) {
        for row in &self.logs.rows {
            ui.horizontal(|ui| {
                match row.done {
                    None => {
                        ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                        ui.label(&row.label);
                    }
                    Some((_, ok)) => {
                        outcome_mark(ui, ok, 14.0);
                        ui.label(&row.label);
                    }
                }
                // A running step counts up, repainted with the window.
                let elapsed = row.done.map_or_else(|| row.started.elapsed(), |(elapsed, _)| elapsed);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(tr!("run.elapsed", seconds = format!("{:.1}", elapsed.as_secs_f64())))
                            .color(DIM),
                    );
                });
            });
        }
        for note in &self.logs.notes {
            ui.label(egui::RichText::new(note).weak().italics());
        }
        if let Some(prompt) = self.logs.waiting.as_ref().filter(|_| self.sdp_wait.is_none()) {
            // The current prompt the run is waiting on: white until it is met.
            // The SDP popup shows its own.
            ui.label(egui::RichText::new(prompt).color(egui::Color32::WHITE).strong());
        }
        if let Some(outcome) = self.logs.outcome.as_ref().filter(|_| with_outcome) {
            // Spaced as a step; long paths wrap, each line starting after
            // the mark.
            ui.horizontal_top(|ui| {
                outcome_mark(ui, outcome.is_ok(), 14.0);
                let text = match outcome {
                    Ok(message) => egui::RichText::new(message).color(OK).strong(),
                    Err(message) => egui::RichText::new(message).color(BAD),
                };
                // A failure's text can be copied, for a bug report.
                ui.add(egui::Label::new(text).wrap().selectable(outcome.is_err()));
            });
        }
    }
}

fn text_of(outcome: &Result<String, String>) -> String {
    match outcome {
        Ok(t) | Err(t) => t.clone(),
    }
}

/// A dialog's question, in the display cut.
fn dialog_title(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).font(display(22.0)));
    ui.add_space(2.0);
}

/// The page's title, as the set-up flow's steps have theirs, and what it does.
fn page_header(ui: &mut egui::Ui, title: &str, about: &str) {
    ui.label(egui::RichText::new(title).font(display(34.0)));
    ui.add_space(2.0);
    ui.add(egui::Label::new(egui::RichText::new(about).color(MUTED)).wrap());
    ui.add_space(8.0);
}

/// The sidebar row for `page`.
fn nav_id(page: Page) -> egui::Id {
    egui::Id::unique(("nav", page))
}

/// The page's icon, a line drawing 12 px across centred on `c`.
fn nav_icon(painter: &egui::Painter, page: Page, c: egui::Pos2, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.5, color);
    let p = |x: f32, y: f32| c + egui::vec2(x, y);
    let path = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(points.iter().map(|&(x, y)| p(x, y)).collect(), stroke));
    };
    match page {
        // A bolt.
        Page::SetUp => {
            path(&[(1.0, -6.0), (-4.0, 1.0), (0.0, 1.0), (-1.0, 6.0), (4.0, -1.0), (0.0, -1.0), (1.0, -6.0)])
        }
        // Two drives.
        Page::Backups => {
            for y in [-5.0, 1.0] {
                painter.rect_stroke(
                    egui::Rect::from_min_size(p(-6.0, y), egui::vec2(12.0, 4.0)),
                    1.0,
                    stroke,
                    egui::StrokeKind::Middle,
                );
            }
        }
        // Lines of text.
        Page::Logs => {
            path(&[(-6.0, -4.0), (6.0, -4.0)]);
            path(&[(-6.0, 0.0), (2.0, 0.0)]);
            path(&[(-6.0, 4.0), (5.0, 4.0)]);
        }
        // A prompt.
        Page::Terminal => {
            path(&[(-6.0, -4.0), (-2.0, 0.0), (-6.0, 4.0)]);
            path(&[(0.0, 4.0), (6.0, 4.0)]);
        }
        // An "i" in a ring.
        Page::About => {
            let ring: Vec<(f32, f32)> = (0..=32)
                .map(|i| {
                    let a = 2.0 * std::f32::consts::PI * i as f32 / 32.0;
                    (6.0 * a.cos(), 6.0 * a.sin())
                })
                .collect();
            path(&ring);
            path(&[(0.0, -0.5), (0.0, 3.0)]);
            painter.circle_filled(p(0.0, -3.0), 1.0, color);
        }
        // A chip with its pins.
        Page::Uboot => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(8.0, 8.0)),
                1.0,
                stroke,
                egui::StrokeKind::Middle,
            );
            for at in [-2.0, 2.0] {
                path(&[(at, -6.5), (at, -4.0)]);
                path(&[(at, 4.0), (at, 6.5)]);
                path(&[(-6.5, at), (-4.0, at)]);
                path(&[(4.0, at), (6.5, at)]);
            }
        }
        // A lifebuoy: two rings, the bands between them on the diagonals.
        Page::Boot => {
            let ring = |r: f32| {
                (0..=32)
                    .map(|i| {
                        let a = 2.0 * std::f32::consts::PI * i as f32 / 32.0;
                        (r * a.cos(), r * a.sin())
                    })
                    .collect::<Vec<_>>()
            };
            path(&ring(6.0));
            path(&ring(2.5));
            let d = std::f32::consts::FRAC_1_SQRT_2;
            for (x, y) in [(d, d), (-d, d), (d, -d), (-d, -d)] {
                path(&[(2.5 * x, 2.5 * y), (6.0 * x, 6.0 * y)]);
            }
        }
    }
}

/// The generations an advanced command acts on.
fn command_devices(task: &Task) -> &'static [Device] {
    match task {
        Task::Boot => &[Device::Diamond3, Device::J49, Device::Diamond, Device::Onyx],
        Task::NestSoftware { .. } => &[Device::Diamond, Device::J49],
        _ => &[Device::Diamond3, Device::Onyx],
    }
}

/// The id of the delete icon on a backup's row.
fn delete_id(path: &Path) -> egui::Id {
    egui::Id::unique(("delete_backup", path))
}

/// The id of the icon on a backup's row that opens its folder.
fn reveal_id(path: &Path) -> egui::Id {
    egui::Id::unique(("reveal_backup", path))
}

/// What takes a backup row's icons, drawn on a 12 px grid, to 10 px across.
const ROW_ICON_SCALE: f32 = 10.0 / 12.0;

/// A folder, a line drawing centred on `c`.
fn folder_icon(painter: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let points = [(-6.0, -4.5), (-2.0, -4.5), (-0.5, -2.5), (6.0, -2.5), (6.0, 4.5), (-6.0, 4.5), (-6.0, -4.5)];
    painter.add(egui::Shape::line(
        points.iter().map(|&(x, y)| c + ROW_ICON_SCALE * egui::vec2(x, y)).collect(),
        egui::Stroke::new(1.25, color),
    ));
}

/// A trash can, a line drawing centred on `c`.
fn trash_icon(painter: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.25, color);
    for points in [
        // The lid and its handle.
        &[(-6.0, -3.5), (6.0, -3.5)][..],
        &[(-2.0, -3.5), (-2.0, -6.0), (2.0, -6.0), (2.0, -3.5)],
        // The can, narrowing downwards, and its ribs.
        &[(-4.5, -3.5), (-3.5, 6.0), (3.5, 6.0), (4.5, -3.5)],
        &[(-1.25, -1.0), (-1.25, 3.5)],
        &[(1.25, -1.0), (1.25, 3.5)],
    ] {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| c + ROW_ICON_SCALE * egui::vec2(x, y)).collect(),
            stroke,
        ));
    }
}

/// A section's name, in small capitals.
pub(crate) fn section(ui: &mut egui::Ui, name: &str) {
    section_after(ui, name, 10.0);
}

/// A section's heading, `space` below what comes before it.
pub(crate) fn section_after(ui: &mut egui::Ui, name: &str, space: f32) {
    ui.add_space(space);
    ui.horizontal(|ui| {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(name.to_uppercase()).size(10.0).strong().color(DIM));
    });
    ui.add_space(4.0);
}

const NAME: &str = "unfr0zen";
/// The byte index of the name's zero, drawn slashed.
const NAME_ZERO: usize = 4;
/// Seconds from launch to the name's first glint.
const GLINT_FIRST: f64 = 0.5;
/// Seconds between the starts of the name's glints.
const GLINT_PERIOD: f64 = 8.0;
/// Seconds a glint takes to cross the name.
const GLINT_CROSSING: f64 = 1.2;
/// Letters from the glint's centre to where it fades out.
const GLINT_REACH: f64 = 2.0;

/// Seconds into the glint under way at `time`; while none is, negative: the
/// seconds until the next.
fn glint_phase(time: f64) -> f64 {
    let since_first = time - GLINT_FIRST;
    if since_first < 0.0 {
        return since_first;
    }
    let phase = since_first.rem_euclid(GLINT_PERIOD);
    if phase < GLINT_CROSSING {
        phase
    } else {
        phase - GLINT_PERIOD
    }
}

/// The colour at `time` of the name's letter at `index`: white under the
/// glint, which enters and leaves past the ends so no letter jumps.
fn name_color(index: usize, time: f64) -> egui::Color32 {
    let rest = if index == NAME_ZERO { ACCENT } else { MUTED };
    let phase = glint_phase(time);
    if phase < 0.0 {
        return rest;
    }
    let center = phase / GLINT_CROSSING * (NAME.len() as f64 + 2.0 * GLINT_REACH) - GLINT_REACH;
    let glint = 1.0 - (index as f64 + 0.5 - center).abs() / GLINT_REACH;
    rest.lerp_to_gamma(egui::Color32::WHITE, glint.max(0.0) as f32)
}

/// A translated heading with the app name's animated colour spans.
pub(crate) fn name_heading(ui: &mut egui::Ui, text: &str) {
    let font = display(30.0);
    let time = ui.input(|input| input.time);
    let start = text.find(NAME).expect("the heading contains the app name");
    let mut job = egui::text::LayoutJob::single_section(text.to_string(), egui::TextFormat::default());
    // One section per letter: merging equal neighbours would reshape and jump
    // the letters as a glint passes.
    job.sections = std::iter::once(egui::text::LayoutSection {
        leading_space: 0.0,
        wrap_indent: 0.0,
        byte_range: egui::text::ByteIndex(0)..egui::text::ByteIndex(start),
        format: egui::TextFormat::simple(font.clone(), ui.visuals().strong_text_color()),
    })
    .chain((0..NAME.len()).map(|index| egui::text::LayoutSection {
        leading_space: 0.0,
        wrap_indent: 0.0,
        byte_range: egui::text::ByteIndex(start + index)..egui::text::ByteIndex(start + index + 1),
        format: egui::TextFormat::simple(font.clone(), name_color(index, time)),
    }))
    .chain(std::iter::once(egui::text::LayoutSection {
        leading_space: 0.0,
        wrap_indent: 0.0,
        byte_range: egui::text::ByteIndex(start + NAME.len())..egui::text::ByteIndex(text.len()),
        format: egui::TextFormat::simple(font.clone(), ui.visuals().strong_text_color()),
    }))
    .collect();
    let zero = text[..start + NAME_ZERO].chars().count();
    slashed_zero_label(ui, job, zero, font.size, name_color(NAME_ZERO, time));
    ui.ctx().request_repaint_after(glint_wait(time));
}

/// Lays out `job` and draws it with a slash through the zero at character
/// `zero`, the name's look: no bundled font has a slashed zero to select.
fn slashed_zero_label(ui: &mut egui::Ui, job: egui::text::LayoutJob, zero: usize, size: f32, color: egui::Color32) {
    let galley = ui.painter().layout_job(job);
    let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
    let glyph = galley.rows.iter().flat_map(|row| row.glyphs.iter().map(move |glyph| (row.pos, glyph))).nth(zero);
    ui.painter().galley(rect.min, galley.clone(), color);
    if let Some((row, glyph)) = glyph {
        let ink = egui::Rect::from_min_size(
            rect.min + row.to_vec2() + glyph.pos.to_vec2() + glyph.uv_rect.offset,
            glyph.uv_rect.size,
        );
        let stroke = egui::Stroke::new(size * 0.06, color);
        ui.painter()
            .line_segment([ink.lerp_inside(egui::vec2(0.3, 0.78)), ink.lerp_inside(egui::vec2(0.7, 0.22))], stroke);
    }
}

/// How long the name can go without a repaint: until the next glint, then
/// a smooth frame rate while it crosses.
fn glint_wait(time: f64) -> Duration {
    let phase = glint_phase(time);
    if phase < 0.0 {
        Duration::from_secs_f64(-phase)
    } else {
        Duration::from_millis(33)
    }
}

fn bus_color(bus: &Bus) -> egui::Color32 {
    match bus {
        Bus::Nothing => DIM,
        Bus::One(_) => OK,
        Bus::Several(_) => WARN,
    }
}

/// `text` on one line, cut with an ellipsis at `max_width`.
pub(crate) fn truncated(
    ui: &egui::Ui,
    text: String,
    font: egui::FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width);
    ui.fonts_mut(|f| f.layout_job(job))
}

/// A rounded tag with `text` in it, as a widget; clickable when `click`.
fn pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32, click: bool) -> egui::Response {
    let font = egui::FontId::proportional(11.5);
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font, fg));
    let size = galley.size() + egui::vec2(16.0, 6.0);
    let sense = if click { egui::Sense::click() } else { egui::Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    ui.painter().rect(rect, 5.0, bg, egui::Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
    ui.painter().galley(rect.center() - galley.size() * 0.5, galley, fg);
    if click {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// A rounded tag painted with its left edge at `left`, centred on its y.
fn paint_pill(ui: &egui::Ui, left: egui::Pos2, text: &str, fg: egui::Color32, bg: egui::Color32) {
    let galley = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), egui::FontId::proportional(11.0), fg));
    let size = galley.size() + egui::vec2(14.0, 4.0);
    let rect = egui::Rect::from_min_size(egui::pos2(left.x, left.y - size.y * 0.5), size);
    ui.painter().rect_filled(rect, 5.0, bg);
    ui.painter().galley(rect.center() - galley.size() * 0.5, galley, fg);
}

/// `path` with the home directory as ~.
fn short_path(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// A close glyph: an × in a square that lights on hover.
fn close_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(CLOSE_SIZE, CLOSE_SIZE), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tr!("common.close"));
    let color = if response.hovered() { ui.visuals().strong_text_color() } else { MUTED };
    if response.hovered() {
        ui.painter().circle_filled(rect.center(), CLOSE_SIZE * 0.5, NAV_HOVER);
    }
    let stroke = egui::Stroke::new(1.5, color);
    let (c, r) = (rect.center(), 4.0);
    ui.painter().line_segment([c + egui::vec2(-r, -r), c + egui::vec2(r, r)], stroke);
    ui.painter().line_segment([c + egui::vec2(-r, r), c + egui::vec2(r, -r)], stroke);
    response
}

/// A small status dot.
fn dot(ui: &mut egui::Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

/// The Backups page's buttons, all one width: its longest label's.
const BACKUPS_BUTTON: f32 = 160.0;

/// Every page's buttons are this high, as the set-up flow's.
pub(crate) const BUTTON_HEIGHT: f32 = 36.0;

/// The primary action, on the accent fill.
pub(crate) fn accent_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> egui::Response {
    accent_button_sized(ui, text, enabled, egui::vec2(120.0, BUTTON_HEIGHT))
}

fn accent_button_sized(ui: &mut egui::Ui, text: &str, enabled: bool, size: egui::Vec2) -> egui::Response {
    setup::rounded_button(ui, text, Look::Primary, enabled, size)
}

/// The texts under the progress bar: bytes done of the total (and the piece
/// under way, until bytes have moved), then the rate and the time left once
/// they have.
fn transfer_texts(done: u64, next: u64, total: u64, rate: Option<f64>) -> (String, String, String) {
    const MIB: f64 = (1u64 << 20) as f64;
    let done_size = format!("{:.1}", done as f64 / MIB);
    let total_size = format!("{:.1}", total as f64 / MIB);
    let size = tr!("transfer.size", done = done_size, total = total_size);
    let Some(rate) = rate.filter(|r| *r > 0.0) else {
        let size = if next > 0 {
            tr!(
                "transfer.size_under_way",
                done = done_size,
                total = total_size,
                next = format!("{:.1}", next as f64 / MIB)
            )
        } else {
            size
        };
        return (size, String::new(), String::new());
    };
    let left = (total.saturating_sub(done) as f64 / rate).round() as u64;
    let left = if left >= 60 {
        tr!("transfer.minutes_left", minutes = left / 60, seconds = format!("{:02}", left % 60))
    } else {
        tr!("transfer.seconds_left", seconds = left)
    };
    (size, tr!("transfer.speed", speed = format!("{:.1}", rate / MIB)), left)
}

/// Draws a check or cross in a small square, so it renders regardless of the
/// font (no bundled font has U+2713/U+2717, which showed as empty boxes).
fn outcome_mark(ui: &mut egui::Ui, ok: bool, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let stroke = egui::Stroke::new(2.0, if ok { OK } else { BAD });
    let painter = ui.painter();
    if ok {
        // A check: a short stroke down to the vertex, a longer one up to the right.
        let p = |fx: f32, fy: f32| egui::pos2(rect.left() + size * fx, rect.top() + size * fy);
        painter.line_segment([p(0.20, 0.55), p(0.42, 0.74)], stroke);
        painter.line_segment([p(0.42, 0.74), p(0.80, 0.28)], stroke);
    } else {
        let pad = egui::vec2(2.5, 2.5);
        painter.line_segment([rect.left_top() + pad, rect.right_bottom() - pad], stroke);
        painter.line_segment(
            [rect.right_top() + egui::vec2(-pad.x, pad.y), rect.left_bottom() + egui::vec2(pad.x, -pad.y)],
            stroke,
        );
    }
}

/// Opens a folder in the platform's file manager.
fn open_path(path: &Path) -> std::io::Result<()> {
    opener().arg(path).spawn().map(drop)
}

/// The platform command that opens a path.
fn opener() -> std::process::Command {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program)
}

/// Minimize and close at the title bar's right end, for the windows the OS
/// draws no frame around. The window is fixed in size, so no maximize.
fn caption_buttons(ui: &mut egui::Ui) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for close in [true, false] {
            let size = egui::vec2(CAPTION_BUTTON, TITLE_HEIGHT);
            let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
            let hovered = response.hovered();
            if hovered {
                ui.painter().rect_filled(rect, 0.0, if close { CLOSE_HOVER } else { NAV_SELECTED });
            }
            let stroke = egui::Stroke::new(1.0, if hovered { egui::Color32::WHITE } else { TEXT });
            let c = rect.center();
            let r = 5.0;
            if close {
                ui.painter().line_segment([c + egui::vec2(-r, -r), c + egui::vec2(r, r)], stroke);
                ui.painter().line_segment([c + egui::vec2(-r, r), c + egui::vec2(r, -r)], stroke);
            } else {
                ui.painter().hline(c.x - r..=c.x + r, c.y.round() + 0.5, stroke);
            }
            if response.clicked() {
                let command = if close { egui::ViewportCommand::Close } else { egui::ViewportCommand::Minimized(true) };
                ui.ctx().send_viewport_cmd(command);
            }
        }
    });
}

/// DX12 adapters first, hardware before software, then the rest in wgpu's
/// order. wgpu's own choice can fall on GL, which under Remote Desktop
/// draws the undecorated window's frame offset by a caption and a border,
/// so clicks land off what they show.
#[cfg(windows)]
fn prefer_dx12(options: &mut eframe::NativeOptions) {
    use eframe::egui_wgpu::WgpuSetup;
    use eframe::wgpu;
    let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup else {
        return;
    };
    setup.native_adapter_selector =
        Some(std::sync::Arc::new(|adapters: &[wgpu::Adapter], surface: Option<&wgpu::Surface<'_>>| {
            let rank = |adapter: &&wgpu::Adapter| {
                let info = adapter.get_info();
                (info.backend != wgpu::Backend::Dx12, info.device_type == wgpu::DeviceType::Cpu)
            };
            let chosen = adapters
                .iter()
                .filter(|adapter| surface.is_none_or(|surface| adapter.is_surface_supported(surface)))
                .min_by_key(rank)
                .cloned()
                .ok_or_else(|| "no graphics adapter can draw to the window".to_string())?;
            log::info!("Graphics adapter: {:?} on {:?}", chosen.get_info().name, chosen.get_info().backend);
            Ok(chosen)
        }));
}

/// Windows 11 rounds only framed windows' corners by itself; rounds this
/// undecorated one's as well. Older Windows ignore the attribute.
#[cfg(windows)]
fn round_corners(cc: &eframe::CreationContext<'_>) {
    use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
    let Ok(handle) = cc.window_handle() else { return };
    let RawWindowHandle::Win32(window) = handle.as_raw() else {
        return;
    };
    let preference = DWMWCP_ROUND;
    // SAFETY: the handle is the live main window's; the attribute takes a
    // DWM_WINDOW_CORNER_PREFERENCE, read for its size.
    unsafe {
        DwmSetWindowAttribute(
            window.hwnd.get() as *mut std::ffi::c_void,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&preference as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One unit of `device` on USB, running its application.
    fn on_usb(device: Device) -> Watcher {
        Watcher::fixed(Bus::One(bus::Seen {
            device,
            mode: "app",
            port: "1".into(),
            id: (0x2464, 0x0030),
            serial: None,
        }))
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("unfr0zen-gui-main-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn render(app: &mut App, size: [f32; 2]) -> egui::FullOutput {
        render_frames(app, size, 1)
    }

    /// `frames` frames on one context: an anchored area needs a second to
    /// be placed by its size.
    fn render_frames(app: &mut App, size: [f32; 2], frames: usize) -> egui::FullOutput {
        let context = egui::Context::default();
        install_fonts(&context);
        let mut output = None;
        for _ in 0..frames {
            output = Some(context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(size[0], size[1]))),
                    ..Default::default()
                },
                |ui| app.frame_ui(ui),
            ));
        }
        output.unwrap()
    }

    /// One frame on `context` with the window's close button pressed.
    fn close_frame(app: &mut App, context: &egui::Context) -> egui::FullOutput {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
            ..Default::default()
        };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        context.run_frame(input, |ui| app.frame_ui(ui))
    }

    fn commands(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
        output.viewport_output.get(&egui::ViewportId::ROOT).map_or(&[], |o| o.commands.as_slice())
    }

    #[test]
    fn a_failed_runs_error_can_be_selected_and_copied() {
        const ERROR: &str = "no application root volume found";
        let context = egui::Context::default();
        install_fonts(&context);
        // The app's style, which leaves the rest of its text unselectable.
        install_style(&context);
        let mut app = App {
            bus: on_usb(Device::Diamond3),
            step: setup::Step::Review,
            page: Page::SetUp,
            flow_run: true,
            task: Some(Task::SetUp),
            ..App::default()
        };
        app.logs.outcome = Some(Err(ERROR.into()));
        let mut time = 0.0;
        let mut frame = |app: &mut App, events: Vec<egui::Event>| {
            time += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                time: Some(time),
                events,
                ..Default::default()
            };
            context.run_frame(input, |ui| app.frame_ui(ui))
        };
        frame(&mut app, Vec::new());
        let output = frame(&mut app, Vec::new());
        // The middle of the error's first word, wherever it is drawn.
        let places: Vec<egui::Pos2> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.job.text == ERROR => {
                    Some(text.pos + egui::vec2(6.0, text.galley.size().y / 2.0))
                }
                _ => None,
            })
            .collect();
        assert!(!places.is_empty(), "the error is shown");
        for at in places {
            let press = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&mut app, vec![egui::Event::PointerMoved(at)]);
            for _ in 0..2 {
                frame(&mut app, vec![press(true)]);
                frame(&mut app, vec![press(false)]);
            }
            let output = frame(&mut app, vec![egui::Event::Copy]);
            let copied: Vec<_> = output
                .platform_output
                .commands
                .iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(copied, ["no"], "at {at:?}: a double click selects the first word, which copies");
            // Away from it again, which clears the selection.
            frame(&mut app, vec![egui::Event::PointerGone]);
        }
    }

    #[test]
    fn closing_mid_run_asks_first_and_closing_when_idle_does_not() {
        let context = egui::Context::default();
        install_fonts(&context);
        let mut app = App { task: Some(Task::SetUp), page: Page::SetUp, ..App::default() };
        let output = close_frame(&mut app, &context);
        assert!(!commands(&output).contains(&egui::ViewportCommand::CancelClose), "nothing runs: it closes");
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(600));
            Ok(String::new())
        }));
        let output = close_frame(&mut app, &context);
        assert!(commands(&output).contains(&egui::ViewportCommand::CancelClose));
        assert!(app.quit_asked);
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == tr!("quit.title")), "{shown:?}");
        // Quit anyway: the next close goes through.
        app.quit_anyway = true;
        let output = close_frame(&mut app, &context);
        assert!(!commands(&output).contains(&egui::ViewportCommand::CancelClose));
    }

    fn texts(output: &egui::FullOutput) -> Vec<String> {
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn showing_the_backups_page_reads_the_folder() {
        let dir = temp_dir("backups-page");
        std::fs::File::create(dir.join("nand.bin")).unwrap().set_len(512 << 20).unwrap();
        let mut app = App { library: Library::new(dir.clone()), ..App::default() };
        assert!(app.library.entries.is_empty());
        app.show(Page::Backups);
        assert_eq!(app.page, Page::Backups);
        assert_eq!(app.library.entries.len(), 1);
        assert_eq!(app.library.selected().unwrap().name(), "nand.bin");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finished_nand_task_refreshes_the_folder_and_keeps_the_page() {
        let dir = temp_dir("done");
        let mut app = App { library: Library::new(dir.clone()), page: Page::Backups, ..App::default() };
        app.task = Some(Task::Backup(dir.join("nand.bin")));
        std::fs::File::create(dir.join("nand.bin")).unwrap().set_len(512 << 20).unwrap();
        app.on_event(Event::Done(Ok("Backed up".into())));
        assert_eq!(app.library.entries.len(), 1);
        assert_eq!(app.page, Page::Backups);
        assert!(!app.running());
        let mut app = App { library: Library::new(dir.clone()), task: Some(Task::SetUp), ..App::default() };
        app.on_event(Event::Done(Ok("Set up".into())));
        assert!(app.library.entries.is_empty(), "a setup does not touch the folder");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_task_names_the_page_its_summary_shows_on() {
        assert_eq!(Task::SetUp.page(), Page::SetUp);
        assert_eq!(Task::Backup("a".into()).page(), Page::Backups);
        assert_eq!(Task::Restore("a".into()).page(), Page::Backups);
        assert_eq!(Task::Uboot.page(), Page::Uboot);
        assert_eq!(Task::Boot.page(), Page::Boot);
        assert!(Task::Restore("a".into()).is_nand() && !Task::Boot.is_nand());
    }

    #[test]
    fn advanced_lists_boot_application_first_and_no_uboot_console() {
        let mut app = App::default();
        let texts = texts(&render(&mut app, WINDOW));
        let at = |title: &str| texts.iter().position(|t| t == title);
        assert!(at("Rescue").unwrap() < at("Serial console").unwrap(), "{texts:?}");
        assert_eq!(at("U-Boot console"), None, "{texts:?}");
    }

    #[test]
    fn a_failed_start_is_reported_without_a_run() {
        let mut app = App::default();
        app.form.matter.on = true;
        app.form.matter.code = "1559-813-5764".into();
        app.start(Task::SetUp);
        assert!(!app.running());
        assert_eq!(app.task, Some(Task::SetUp));
        assert!(app.logs.outcome.as_ref().unwrap().as_ref().err().unwrap().contains("check digit"));
    }

    #[test]
    fn the_flow_steps_through_and_skips_the_integrations() {
        let mut app = App { bus: on_usb(Device::Diamond3), ..App::default() };
        assert_eq!(app.screen_name(), "Step(Connect)");
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "Connect your thermostat"), "{shown:?}");
        app.step = setup::Step::Integrations;
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "Skip"), "nothing chosen: {shown:?}");
        app.form.mqtt.on = true;
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "Continue") && !shown.iter().any(|t| t == "Skip"), "{shown:?}");
        app.step = setup::Step::Features;
        let shown = texts(&render_frames(&mut app, [WINDOW[0], 2000.0], 2));
        assert!(shown.iter().any(|t| t == "Doom"), "{shown:?}");
    }

    #[test]
    fn continue_needs_a_supported_unit_and_its_leaving_goes_back_to_connect() {
        let release = || App { steps_without_unit: false, ..App::default() };
        let continue_enabled = |app: &mut App| {
            let output = render_frames(app, WINDOW, 2);
            let label = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(t) if t.galley.job.text == "Continue" => {
                        Some(t.galley.job.sections[0].format.color)
                    }
                    _ => None,
                })
                .expect("Continue is drawn");
            label == ON_ACCENT
        };
        assert!(!continue_enabled(&mut release()), "nothing on USB");
        assert!(continue_enabled(&mut App { bus: on_usb(Device::Onyx), ..release() }), "a Thermostat E");
        assert!(continue_enabled(&mut App { bus: on_usb(Device::J49), ..release() }));
        assert!(
            continue_enabled(&mut App { steps_without_unit: true, ..App::default() }),
            "a debug build goes on without one"
        );
        let mut app = App { step: setup::Step::Features, ..release() };
        render_frames(&mut app, WINDOW, 1);
        assert_eq!(app.screen_name(), "Step(Connect)", "unplugged before the run");
        let mut running = App { step: setup::Step::Review, flow_run: true, task: Some(Task::SetUp), ..App::default() };
        running.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        render_frames(&mut running, WINDOW, 1);
        assert_eq!(
            (running.step, running.screen_name().as_str()),
            (setup::Step::Review, "Running"),
            "a run re-enumerates the unit"
        );
    }

    #[test]
    fn a_full_review_value_wraps_whole_onto_more_lines() {
        let mut app = App { bus: on_usb(Device::J49), step: setup::Step::Review, ..App::default() };
        app.form.ssh = true;
        app.form.usb_shell = true;
        app.form.doom = true;
        let output = render_frames(&mut app, [WINDOW[0], WINDOW[1]], 2);
        let extras = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text.starts_with("SSH · ") => Some(t.galley.clone()),
                _ => None,
            })
            .expect("the extras are listed");
        assert_eq!(extras.job.text, "SSH · USB console · Doom");
        assert!(!extras.elided, "not cut");
    }

    #[test]
    fn a_failed_flow_stays_off_other_pages_and_another_task_takes_set_up_off_it() {
        let mut app = App { flow_run: true, task: Some(Task::BackupSetUp("nand.bin".into())), ..App::default() };
        app.on_event(Event::Done(Err("nlclient undo journal does not match the executable".into())));
        assert_eq!(app.screen_name(), "Failed");
        // On Backups, no card repeats the flow's failure; the status bar has it.
        app.show(Page::Backups);
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(!shown.iter().any(|t| t.contains("undo journal")), "{shown:?}");
        // A task started there, and its success, are not the flow's. A
        // restore of a missing image ends before anything reaches USB.
        app.start(Task::Restore("/nonexistent/nand.bin".into()));
        assert!(!app.flow_run);
        app.run = None;
        app.logs.outcome = Some(Ok("NAND restored".into()));
        assert_eq!(app.screen_name(), "Step(Connect)", "not the flow's Done");
    }

    #[test]
    fn the_review_step_offers_the_backup_and_starts_the_flows_run() {
        let mut app = App { bus: on_usb(Device::Diamond3), step: setup::Step::Review, ..App::default() };
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        for label in ["Back up first?", "Back up, then set up", "Set up without a backup", "Back up and set up"] {
            assert!(shown.iter().any(|t| t == label), "{label}: {shown:?}");
        }
        // Options that fail before the unit is touched start the setup at
        // once, which reports the failure in the flow.
        app.form.matter.on = true;
        app.form.matter.code = "1559-813-5764".into();
        app.form.backup_first = false;
        app.start_flow();
        assert!(app.flow_run && !app.running());
        assert_eq!(app.task, Some(Task::SetUp));
        assert_eq!(app.screen_name(), "Failed");
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "Setup stopped"), "{shown:?}");
        // Setting up is the flow's own phase; the run card would name it again.
        assert_eq!(shown.iter().filter(|t| *t == "Setting up").count(), 1, "no run card over the flow: {shown:?}");
    }

    #[test]
    fn done_lists_a_next_step_per_integration_chosen() {
        let mut app =
            App { flow_run: true, task: Some(Task::SetUp), flow_backup: Some("nand-1.bin".into()), ..App::default() };
        app.form.matter.on = true;
        app.logs.outcome = Some(Ok("set up".into()));
        assert_eq!(app.screen_name(), "Done");
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        for label in ["Your thermostat is ready", "Put it back on its base", "Pair it with Matter"] {
            assert!(shown.iter().any(|t| t == label), "{label}: {shown:?}");
        }
        assert!(!shown.iter().any(|t| t == "Check your MQTT broker"), "{shown:?}");
    }

    #[test]
    fn a_backup_before_the_setup_is_one_run_listed_by_its_phases() {
        let dir = temp_dir("backup-setup");
        let mut app = App { library: Library::new(dir.clone()), ..App::default() };
        // Options that fail before the unit is touched keep the run off USB.
        app.form.matter.on = true;
        app.form.matter.code = "1559-813-5764".into();
        app.start_flow();
        assert!(
            matches!(&app.task, Some(Task::BackupSetUp(out)) if out.parent() == Some(dir.as_path())),
            "{:?}",
            app.task
        );
        assert_eq!(app.screen_name(), "Failed");
        assert!(app.flow_backup.is_none(), "no backup was written");
        let out = dir.join("nand.bin");
        let mut app = App { flow_run: true, task: Some(Task::BackupSetUp(out.clone())), ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        use unfr0zen_host::Phase;
        // Every phase is listed from the start, the steps inside them not.
        let titles = [
            "Waiting for download mode",
            "Starting recovery",
            "Backing up",
            "Checking your thermostat",
            "Preparing new features",
            "Setting up",
            "Restarting",
        ];
        app.on_event(Event::Phase(Phase::DownloadMode));
        app.on_event(Event::Phase(Phase::Recovery));
        app.on_event(Event::Begin("Load recovery U-Boot".into()));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(titles.iter().all(|title| shown.iter().any(|t| t == title)), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "Load recovery U-Boot"), "{shown:?}");
        app.on_event(Event::Phase(Phase::Backup));
        assert!(app.backing_up());
        app.on_event(Event::Phase(Phase::Check));
        assert!(!app.backing_up(), "setting up once the backup is done");
        assert_eq!(
            app.logs.phases.iter().map(|row| row.done.map(|(_, ok)| ok)).collect::<Vec<_>>(),
            [Some(true), Some(true), Some(true), None]
        );
        // A damaged backup, 81 of its blocks unreadable, is not named.
        let mut damaged = App { flow_run: true, task: Some(Task::BackupSetUp(out.clone())), ..App::default() };
        std::fs::File::create(&out).unwrap().set_len(512 << 20).unwrap();
        std::fs::write(unfr0zen_host::nand::checksum_path(&out), "sum").unwrap();
        let listed = unfr0zen_host::nand::bad_blocks_path(&out);
        std::fs::write(&listed, (0..81).map(|block| format!("{:08x}\n", block << 17)).collect::<String>()).unwrap();
        damaged.on_event(Event::Phase(Phase::Backup));
        damaged.on_event(Event::Done(Err("the backup is damaged".into())));
        let shown = texts(&render_frames(&mut damaged, WINDOW, 2));
        assert!(shown.iter().any(|t| t.starts_with("unfr0zen stopped before changing anything")), "{shown:?}");
        assert!(!shown.iter().any(|t| t.contains("Backup saved") || t.contains("a backup in Backups")), "{shown:?}");
        // A setup that fails after the backup marks its phase and still
        // names the backup.
        std::fs::remove_file(&listed).unwrap();
        app.on_event(Event::Done(Err("the unit came back in app mode".into())));
        assert_eq!(app.logs.phases.last().unwrap().done.map(|(_, ok)| ok), Some(false));
        assert_eq!(app.flow_backup.as_deref(), Some(out.as_path()));
        // What the page says of the unit goes by the phases, not the files.
        app.flow_backup = None;
        app.on_event(Event::Phase(Phase::SetUp));
        app.on_event(Event::Done(Err("the volume is full".into())));
        app.flow_backup = None;
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(!shown.iter().any(|t| t.contains("before changing anything")), "{shown:?}");
        // Without a backup first, Backing up is not listed.
        let mut plain = App { flow_run: true, task: Some(Task::SetUp), ..App::default() };
        plain.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        plain.on_event(Event::Phase(Phase::DownloadMode));
        let shown = texts(&render_frames(&mut plain, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "Restarting") && !shown.iter().any(|t| t == "Backing up"), "{shown:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Each page, and each step of the setup flow, as a PNG in
    /// $UNFR0ZEN_SNAPSHOTS, to look at:
    /// `UNFR0ZEN_SNAPSHOTS=dir cargo test -p unfr0zen-gui snapshots -- --ignored`.
    #[test]
    #[ignore]
    fn snapshots() {
        use crate::bus::Seen;
        let dir = PathBuf::from(std::env::var_os("UNFR0ZEN_SNAPSHOTS").expect("UNFR0ZEN_SNAPSHOTS"));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = |name: &str, app: &mut App, size: [f32; 2]| {
            snapshot::render(size, 2.0, 4, &dir.join(format!("{name}.png")), |ui| app.frame_ui(ui));
        };
        // A dialog fades in over its first frames.
        let dialog = |name: &str, app: &mut App| {
            snapshot::render(WINDOW, 2.0, 40, &dir.join(format!("{name}.png")), |ui| app.frame_ui(ui));
        };
        for page in Page::MAIN.into_iter().chain(Page::ADVANCED).filter(|p| *p != Page::SetUp) {
            let mut app = App::default();
            app.show(page);
            shot(&format!("{page:?}").to_lowercase(), &mut app, WINDOW);
        }
        let gen3 = || {
            Watcher::fixed(Bus::One(Seen {
                device: Device::Diamond3,
                mode: "app",
                port: "1".into(),
                id: (0x2464, 0x0030),
                serial: None,
            }))
        };
        let flow = |step| App { bus: gen3(), step, ..App::default() };
        shot("1-connect", &mut flow(setup::Step::Connect), WINDOW);
        shot("1-connect-waiting", &mut App::default(), WINDOW);
        shot("2-integrations", &mut flow(setup::Step::Integrations), WINDOW);
        let mut chosen = flow(setup::Step::Integrations);
        chosen.form.mqtt.on = true;
        chosen.form.mqtt.value = "10.22.4.2".into();
        chosen.form.matter.on = true;
        shot("2-integrations-chosen", &mut chosen, [WINDOW[0], 1400.0]);
        let mut features = flow(setup::Step::Features);
        features.form.doom = true;
        features.form.ssh = true;
        shot("3-features", &mut features, [WINDOW[0], 1400.0]);
        features.form.usb_shell = true;
        shot("3-features-both-shells", &mut features, [WINDOW[0], 1400.0]);
        let mut review = flow(setup::Step::Review);
        review.form.mqtt.on = true;
        review.form.mqtt.value = "10.22.4.2".into();
        shot("4-review", &mut review, WINDOW);
        review.developer_open = true;
        shot("4-review-developer", &mut review, WINDOW);
        review.form.ssh = true;
        review.form.usb_shell = true;
        review.form.doom = true;
        review.form.matter.on = true;
        review.developer_open = false;
        shot("4-review-full", &mut review, WINDOW);
        let mut running = flow(setup::Step::Review);
        running.flow_run = true;
        running.task = Some(Task::BackupSetUp("nand-20261109-1131.bin".into()));
        running.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(String::new())
        }));
        running.on_event(Event::Phase(unfr0zen_host::Phase::DownloadMode));
        running.on_event(Event::Phase(unfr0zen_host::Phase::Recovery));
        running.on_event(Event::Phase(unfr0zen_host::Phase::Backup));
        running.on_event(Event::Begin("Back up NAND".into()));
        running.on_transfer(210 << 20, 1 << 20, 512 << 20);
        shot("5-running", &mut running, WINDOW);
        let mut done = flow(setup::Step::Review);
        done.form.mqtt.on = true;
        done.form.matter.on = true;
        done.flow_run = true;
        done.task = Some(Task::SetUp);
        done.flow_backup = Some("nand-20261109-1131.bin".into());
        done.logs.outcome = Some(Ok("set up".into()));
        shot("6-done", &mut done, WINDOW);
        let mut failed = flow(setup::Step::Review);
        failed.flow_run = true;
        failed.task = Some(Task::SetUp);
        failed.logs.rows.push(Row {
            label: "Find the application root volume".into(),
            started: Instant::now(),
            done: Some((Duration::from_secs(2), false)),
        });
        failed.logs.outcome = Some(Err("no application root volume found".into()));
        shot("7-failed", &mut failed, WINDOW);
        let mut sdp = flow(setup::Step::Review);
        sdp.flow_run = true;
        sdp.task = Some(Task::SetUp);
        sdp.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(String::new())
        }));
        sdp.on_event(Event::Waiting("Hold the front panel button".into()));
        sdp.on_event(Event::Begin(unfr0zen_host::WAIT_USB_BOOT_STAGE.into()));
        dialog("8-download-mode", &mut sdp);
        let mut delete = App { page: Page::Backups, delete: Some("nand-20261109-1131.bin".into()), ..App::default() };
        delete.show(Page::Backups);
        dialog("9-delete-backup", &mut delete);
        let mut card =
            App { page: Page::Backups, task: Some(Task::Backup("nand-20261111-2010.bin".into())), ..App::default() };
        card.show(Page::Backups);
        card.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(String::new())
        }));
        card.on_event(Event::Device("Nest gen 3 (diamond3): i.MX6SoloX rev 1.2".into()));
        card.on_event(Event::Begin("Load recovery U-Boot".into()));
        card.on_event(Event::End { label: "Load recovery U-Boot".into(), elapsed: Duration::from_secs(6), ok: true });
        card.on_event(Event::Begin("Back up NAND".into()));
        card.on_transfer(210 << 20, 16 << 20, 512 << 20);
        dialog("10-run-card", &mut card);
        let mut offer = App::default();
        let outdated = stock::Outdated { installed: Some("4.0.1".into()), latest: stock::LATEST, factory_reset: true };
        offer.on_event(Event::OfferUpdate(outdated, std::sync::mpsc::channel().0));
        dialog("11-update-first", &mut offer);
    }

    /// The README's and the website's screenshots, as bare windows at 2x in
    /// $UNFR0ZEN_SCREENSHOTS, the backups from this machine's own.
    /// utils/app-screenshots.py frames them as macOS windows:
    /// `UNFR0ZEN_SCREENSHOTS=dir cargo test -p unfr0zen-gui screenshots -- --ignored`.
    #[test]
    #[ignore]
    fn screenshots() {
        let dir = PathBuf::from(std::env::var_os("UNFR0ZEN_SCREENSHOTS").expect("UNFR0ZEN_SCREENSHOTS"));
        std::fs::create_dir_all(&dir).unwrap();
        // Without the version, which names a commit.
        let shot = |name: &str, app: &mut App| {
            app.version = "";
            snapshot::render(WINDOW, 2.0, 6, &dir.join(format!("{name}.png")), |ui| app.frame_ui(ui));
        };
        let mut integrations = App { bus: on_usb(Device::Diamond3), step: setup::Step::Integrations, ..App::default() };
        integrations.form.mqtt.on = true;
        integrations.form.mqtt.value = "homeassistant.local".into();
        integrations.form.matter.on = true;
        shot("1-integrations", &mut integrations);
        let mut features = App { bus: on_usb(Device::Diamond3), step: setup::Step::Features, ..App::default() };
        features.form.block_cloud = true;
        features.form.doom = true;
        shot("2-features", &mut features);
        let mut backups = App { bus: on_usb(Device::Diamond3), ..App::default() };
        backups.show(Page::Backups);
        // The map is read on a thread of its own: shown once it has been.
        for _ in 0..100 {
            if !texts(&render(&mut backups, WINDOW)).iter().any(|t| t == tr!("backup.reading")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        shot("3-backups", &mut backups);
        // The install guide's: the setup flow from connecting to done.
        let dialog = |name: &str, app: &mut App| {
            app.version = "";
            snapshot::render(WINDOW, 2.0, 40, &dir.join(format!("{name}.png")), |ui| app.frame_ui(ui));
        };
        let flow = |step| App { bus: on_usb(Device::Diamond3), step, ..App::default() };
        shot(
            "guide-connect-waiting",
            &mut App { bus: Watcher::fixed(Bus::Nothing), steps_without_unit: false, ..App::default() },
        );
        shot("guide-connect", &mut flow(setup::Step::Connect));
        let mut review = flow(setup::Step::Review);
        review.form.mqtt.on = true;
        review.form.mqtt.value = "homeassistant.local".into();
        shot("guide-review", &mut review);
        shot(
            "guide-developer",
            &mut App {
                bus: on_usb(Device::Diamond),
                step: setup::Step::Review,
                developer_open: true,
                ..App::default()
            },
        );
        let mut sdp = flow(setup::Step::Review);
        sdp.flow_run = true;
        sdp.task = Some(Task::SetUp);
        sdp.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(String::new())
        }));
        sdp.on_event(Event::Waiting("Hold the front panel button".into()));
        sdp.on_event(Event::Begin(unfr0zen_host::WAIT_USB_BOOT_STAGE.into()));
        dialog("guide-download-mode", &mut sdp);
        let mut running = flow(setup::Step::Review);
        running.flow_run = true;
        running.task = Some(Task::BackupSetUp("nand-20261113-1012.bin".into()));
        running.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(60));
            Ok(String::new())
        }));
        running.on_event(Event::Phase(unfr0zen_host::Phase::DownloadMode));
        running.on_event(Event::Phase(unfr0zen_host::Phase::Recovery));
        running.on_event(Event::Phase(unfr0zen_host::Phase::Backup));
        running.on_event(Event::Begin("Back up NAND".into()));
        running.on_transfer(210 << 20, 1 << 20, 512 << 20);
        shot("guide-running", &mut running);
        let mut done = flow(setup::Step::Review);
        done.form.mqtt.on = true;
        done.flow_run = true;
        done.task = Some(Task::SetUp);
        done.flow_backup = Some("nand-20261113-1012.bin".into());
        done.logs.outcome = Some(Ok("set up".into()));
        shot("guide-done", &mut done);
    }

    #[test]
    fn every_page_renders_in_the_window() {
        let dir = temp_dir("pages");
        std::fs::File::create(dir.join("nand.bin")).unwrap().set_len(512 << 20).unwrap();
        for page in Page::MAIN.into_iter().chain(Page::ADVANCED) {
            let mut app = App { library: Library::new(dir.clone()), ..App::default() };
            app.task = Some(Task::SetUp);
            app.logs.outcome = Some(Err("the volume has too little free space".into()));
            app.show(page);
            let output = render(&mut app, WINDOW);
            let texts = texts(&output);
            assert!(texts.iter().any(|t| t == page.title()), "{page:?} shows its title: {texts:?}");
            assert!(texts.iter().any(|t| t == "Disconnected"), "{page:?} shows the bus");
            for nav in Page::MAIN.into_iter().chain(Page::ADVANCED) {
                assert!(texts.iter().any(|t| t == nav.title()), "{page:?} lists {nav:?}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_backups_page_lists_the_folder_and_the_selection() {
        let dir = temp_dir("list");
        std::fs::File::create(dir.join("kitchen.bin")).unwrap().set_len(512 << 20).unwrap();
        let mut app = App { library: Library::new(dir.clone()), ..App::default() };
        app.show(Page::Backups);
        let texts = texts(&render(&mut app, WINDOW));
        assert!(
            texts.iter().filter(|t| *t == "kitchen.bin").count() >= 2,
            "in the table and the detail pane: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "none"), "no checksum beside it");
        assert!(texts.iter().any(|t| t == "Restore to unit"));
        assert!(!texts.iter().any(|t| t == "Verify against unit"));
        assert!(
            !texts.iter().any(|t| t == "Delete" || t == "Reveal in Finder" || t == "Show in folder"),
            "the side panel has neither button: {texts:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_backups_buttons_sit_side_by_side_at_the_left_under_the_pane() {
        let dir = temp_dir("buttons");
        let mut app = App { library: Library::new(dir.clone()), ..App::default() };
        app.show(Page::Backups);
        let output = render_frames(&mut app, WINDOW, 2);
        let rect = |text: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(t) if t.galley.job.text == text => {
                        Some(t.galley.rect.translate(t.pos.to_vec2()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{text} is drawn"))
        };
        const BUTTON: f32 = BACKUPS_BUTTON;
        let pane = rect("Select a backup");
        let (back_up, restore) = (rect("Back up unit"), rect("Restore from file"));
        assert!((back_up.center().x - (rect("NAND backups").left() + BUTTON / 2.0)).abs() < 1.0, "{back_up:?}");
        assert!((restore.center().x - back_up.center().x - (BUTTON + 8.0)).abs() < 1.0, "{back_up:?} {restore:?}");
        assert!(
            (back_up.center().y - restore.center().y).abs() < 1.0 && back_up.top() > pane.bottom(),
            "{back_up:?} {restore:?} {pane:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_backups_trash_can_asks_to_delete_that_backup_and_leaves_the_selection() {
        let dir = temp_dir("trash");
        for name in ["kitchen.bin", "lounge.bin"] {
            std::fs::File::create(dir.join(name)).unwrap().set_len(512 << 20).unwrap();
        }
        let mut app = App { library: Library::new(dir.clone()), ..App::default() };
        app.show(Page::Backups);
        let selected = app.library.selected.clone();
        let target = app.library.entries.iter().map(|e| e.path.clone()).find(|p| Some(p) != selected.as_ref()).unwrap();
        let context = egui::Context::default();
        install_fonts(&context);
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                    events,
                    ..Default::default()
                },
                |ui| app.frame_ui(ui),
            )
        };
        frame(&mut app, Vec::new());
        frame(&mut app, Vec::new());
        let at = context.read_response(delete_id(&target)).unwrap().rect.center();
        let folder = context.read_response(reveal_id(&target)).unwrap().rect.center();
        assert!(folder.x < at.x && folder.y == at.y, "the folder icon sits left of the trash can: {folder:?} {at:?}");
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let click = |app: &mut App| {
            frame(app, vec![egui::Event::PointerMoved(at)]);
            frame(app, vec![press(true)]);
            frame(app, vec![press(false)]);
        };
        click(&mut app);
        assert_eq!(app.delete.as_ref(), Some(&target));
        assert_eq!(app.library.selected, selected);
        assert!(texts(&frame(&mut app, Vec::new())).iter().any(|t| t == "Delete this backup?"));

        // During a run it does nothing.
        app.delete = None;
        frame(&mut app, vec![egui::Event::PointerGone]);
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        click(&mut app);
        assert_eq!(app.delete, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_dropdowns_last_row_stays_put_under_the_pointer_with_no_scrollbar() {
        let mut chosen = "auto";
        let context = egui::Context::default();
        install_fonts(&context);
        // The app's theme gives inactive widgets this border.
        context.all_styles_mut(|style| style.visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, LINE));
        let mut frame = |events: Vec<egui::Event>| {
            context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    boxed_select(ui, "dropdown", 300.0, chosen, |ui| {
                        for row in ["auto", "diamond", "j49", "diamond3", "onyx"] {
                            ui.selectable_value(&mut chosen, row, row);
                        }
                    });
                },
            )
        };
        let text_at = |output: &egui::FullOutput, want: &str| {
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::epaint::Shape::Text(text) if text.galley.job.text == want => {
                        Some((text.pos, clipped.clip_rect))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let settled = (0..4).map(|_| frame(vec![])).last().unwrap();
        let (device, _) = text_at(&settled, "auto")[0];
        let press = |pressed| egui::Event::PointerButton {
            pos: device,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(device)]);
        frame(vec![press(true)]);
        frame(vec![press(false)]);
        let open = (0..6).map(|_| frame(vec![])).last().unwrap();
        let (row, list) = *text_at(&open, "diamond3").last().unwrap();
        // The chosen row, auto, sits on the accent.
        let (chosen, _) = *text_at(&open, "auto").iter().find(|(_, clip)| *clip == list).expect("auto is listed");
        // The list may still be fading in: the accent, whatever its alpha.
        let accent = |fill: egui::Color32| {
            fill.a() > 0 && {
                let [r, g, b, _] = fill.to_srgba_unmultiplied();
                [r, g, b].iter().zip([ACCENT.r(), ACCENT.g(), ACCENT.b()]).all(|(x, y)| x.abs_diff(y) <= 3)
            }
        };
        assert!(
            open.shapes.iter().any(|clipped| matches!(&clipped.shape,
            egui::epaint::Shape::Rect(r) if accent(r.fill) && r.rect.contains(chosen + egui::vec2(2.0, 2.0)))),
            "the chosen row is on the accent"
        );
        frame(vec![egui::Event::PointerMoved(row + egui::vec2(4.0, 4.0))]);
        let hovered = (0..30).map(|_| frame(vec![])).last().unwrap();
        assert_eq!(
            *text_at(&hovered, "diamond3").last().unwrap(),
            (row, list),
            "the row and the list keep their place and size"
        );
        // The list's own: the page behind it may scroll.
        let bars = hovered
            .shapes
            .iter()
            .filter(|clipped| {
                clipped.clip_rect == list
                    && matches!(&clipped.shape,
            egui::epaint::Shape::Rect(rect) if rect.rect.width() <= 4.0 && rect.rect.height() > 20.0)
            })
            .count();
        assert_eq!(bars, 0, "no scrollbar over the list");
    }

    #[test]
    fn a_run_called_off_with_no_log_leaves_no_row_on_the_logs_page() {
        let mut app = App { task: Some(Task::Restore("a".into())), page: Page::Logs, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "now"), "listed while it runs: {shown:?}");
        app.cancelled = true;
        app.popup_dismissed = true;
        app.on_event(Event::End { label: WAIT_USB_BOOT_STAGE.into(), elapsed: Duration::ZERO, ok: false });
        app.on_event(Event::Done(Err("no unit entered USB download mode".into())));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(!shown.iter().any(|t| t == "now" || t.contains("no unit entered")), "{shown:?}");
    }

    #[test]
    fn the_run_card_stays_while_running_and_after_a_failure_only() {
        let mut app = App { task: Some(Task::Backup("a".into())), page: Page::SetUp, ..App::default() };
        // Longer than the test runs: the fake run must not finish and retire
        // itself while the assertions below still expect it live.
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(600));
            Ok(String::new())
        }));
        app.on_event(Event::Begin("Read NAND".into()));
        let card = |app: &mut App, text: &str| texts(&render_frames(app, WINDOW, 2)).iter().any(|t| t == text);
        assert!(card(&mut app, "Read NAND"));
        app.show(Page::Backups);
        assert!(card(&mut app, "Read NAND"), "on every page");
        app.show(Page::Logs);
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert_eq!(
            shown.iter().filter(|t| *t == "Read NAND").count(),
            1,
            "the Logs page shows the run itself, not the card"
        );
        app.show(Page::SetUp);
        app.run = None;
        app.on_event(Event::Done(Ok("Backed up to a path with its checksum".into())));
        assert!(
            card(&mut app, "Read NAND") && !card(&mut app, "Backed up to a path with its checksum"),
            "a success keeps the card a moment, without its line"
        );
        app.finished_at = Some(Instant::now() - POPUP_LINGER);
        assert!(!card(&mut app, "Read NAND"), "gone after lingering");
        app.logs.outcome = Some(Err("no unit".into()));
        assert!(
            card(&mut app, "no unit") && !card(&mut app, "Logs ›"),
            "a failure stays, with no link while it kept no log"
        );
        app.logged = true;
        assert!(card(&mut app, "no unit") && card(&mut app, "Logs ›"), "with its link once it did");
        app.popup_dismissed = true;
        assert!(!card(&mut app, "no unit"));
        // A wait called off ends the run without an error shown.
        let mut app = App { task: Some(Task::SetUp), page: Page::SetUp, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(600));
            Ok(String::new())
        }));
        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        app.sdp_wait = None;
        app.cancelled = true;
        app.popup_dismissed = true;
        app.run = None;
        app.on_event(Event::Done(Err("no unit entered USB download mode".into())));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(!shown.iter().any(|t| t.contains("no unit entered")), "{shown:?}");
        assert!(unfr0zen_host::log_path().is_none(), "no log is kept of it");
        // The download prompt replaces the card until it is answered.
        let mut app = App { task: Some(Task::Restore("a".into())), page: Page::Backups, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        app.on_event(Event::Begin("Restart the unit from an earlier initramfs shell".into()));
        app.on_event(Event::End {
            label: "Restart the unit from an earlier initramfs shell".into(),
            elapsed: Duration::ZERO,
            ok: true,
        });
        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(
            !shown.iter().any(|t| t == "Restart the unit from an earlier initramfs shell")
                && shown.iter().any(|t| t == "Enter USB download mode"),
            "{shown:?}"
        );
        app.sdp_wait = None;
        assert!(card(&mut app, "Restart the unit from an earlier initramfs shell"), "the card is back");
        // So does the restore's confirmation.
        let (reply, _answer) = std::sync::mpsc::channel();
        app.on_event(Event::Confirm("Erase the NAND?".into(), reply));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(
            !shown.iter().any(|t| t == "Restart the unit from an earlier initramfs shell")
                && shown.iter().any(|t| t == "Restore NAND?"),
            "{shown:?}"
        );
    }

    #[test]
    fn the_title_bar_names_the_app_with_its_zero_in_the_accent() {
        let output = render(&mut App::default(), WINDOW);
        let name = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text == "unfr0zen" => Some(t.galley.clone()),
                _ => None,
            })
            .expect("the name is drawn");
        let colors: Vec<_> = name.job.sections.iter().map(|section| section.format.color).collect();
        assert_eq!(colors, [MUTED, MUTED, MUTED, MUTED, ACCENT, MUTED, MUTED, MUTED]);
    }

    #[test]
    fn a_failed_flow_run_left_for_the_review_brings_up_no_card() {
        let mut app = App {
            task: Some(Task::SetUp),
            page: Page::SetUp,
            flow_run: true,
            finished_at: Some(Instant::now()),
            logged: true,
            step: setup::Step::Review,
            ..App::default()
        };
        app.logs.outcome = Some(Err("endpoint stalled".into()));
        app.on_event(Event::Device("Nest gen 2 (j49)".into()));
        assert_eq!(app.screen_name(), "Failed");
        app.back_to_review();
        assert_eq!(app.screen_name(), "Step(Review)");
        let drawn = |app: &mut App| {
            render_frames(app, WINDOW, 4).shapes.iter().any(|shape| {
                matches!(&shape.shape,
            egui::epaint::Shape::Text(t) if t.galley.job.text == "Failed")
            })
        };
        assert!(!drawn(&mut app), "the failed run's card stays down");
    }

    #[test]
    fn a_failed_run_cards_logs_link_lines_up_with_its_title() {
        let mut app = App {
            task: Some(Task::Backup("a".into())),
            page: Page::SetUp,
            finished_at: Some(Instant::now()),
            logged: true,
            ..App::default()
        };
        app.logs.outcome = Some(Err("no unit".into()));
        let output = render_frames(&mut app, WINDOW, 4);
        let left = |text: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(t) if t.galley.job.text == text => Some(t.pos.x),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{text} is drawn"))
        };
        assert_eq!(left("Logs ›"), left("Failed"));
    }

    #[test]
    fn about_is_a_page_below_logs_and_the_version_opens_it() {
        let context = egui::Context::default();
        install_fonts(&context);
        let mut app = App::default();
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                    events,
                    ..Default::default()
                },
                |ui| app.frame_ui(ui),
            )
        };
        let output = frame(&mut app, Vec::new());
        let shown = texts(&output);
        let order =
            |text: &str| shown.iter().position(|t| t == text).unwrap_or_else(|| panic!("{text} is drawn: {shown:?}"));
        assert!(order("Logs") < order("About") && order("About") < order("ADVANCED"), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "i" || t == "About unfr0zen"), "no info button, no dialog: {shown:?}");
        let version = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text == BUILD_VERSION => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                _ => None,
            })
            .unwrap();
        let press = |pressed| egui::Event::PointerButton {
            pos: version,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut app, vec![egui::Event::PointerMoved(version)]);
        frame(&mut app, vec![press(true)]);
        frame(&mut app, vec![press(false)]);
        assert_eq!(app.page, Page::About);
        let shown = texts(&frame(&mut app, Vec::new()));
        for text in [
            "About unfr0zen",
            "Licenses",
            "unfr0zen (GPLv3)",
            "https://github.com/unfr0zen",
            "Credits",
            "BusyBox —",
            "the BusyBox project",
            "official loader —",
            "cuckoo loader —",
            "@ajb142",
            "@guyman70718",
        ] {
            assert!(shown.iter().any(|t| t == text), "{text}: {shown:?}");
        }
        assert!(!shown.iter().any(|t| t == "Close"), "{shown:?}");
        assert!(shown.iter().any(|t| t.starts_with("Open-source libraries")), "the libraries panel: {shown:?}");
    }

    #[test]
    fn main_page_controls_show_hints_on_hover() {
        for (page, label, hint) in [
            (Page::SetUp, "Back up and set up", "Set up the connected thermostat with the selected options"),
            (Page::Boot, "Rescue", "Connect one supported Nest thermostat, finish any operation, close file pickers, and disconnect any open console first"),
        ] {
            let context = egui::Context::default();
            install_fonts(&context);
            // The Boot page's hint is the one it shows with no unit on USB.
            let bus = if page == Page::SetUp { on_usb(Device::Diamond3) } else { Watcher::default() };
            let mut app = App { bus, page, step: setup::Step::Review, ..App::default() };
            let frame = |app: &mut App, time, events| context.run_frame(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                time: Some(time),
                events,
                ..Default::default()
            }, |ui| app.frame_ui(ui));
            frame(&mut app, 0.0, Vec::new());
            let output = frame(&mut app, 0.1, Vec::new());
            assert!(!texts(&output).iter().any(|text| text == hint), "no hint before hovering");
            let at = output.shapes.iter().rev().find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text == label => Some(t.galley.rect.translate(t.pos.to_vec2()).center()),
                _ => None,
            }).unwrap_or_else(|| panic!("{label} is drawn"));
            frame(&mut app, 0.2, vec![egui::Event::PointerMoved(at)]);
            let mut shown = Vec::new();
            for time in [0.3, 1.0, 1.1, 1.2] {
                shown = texts(&frame(&mut app, time, Vec::new()));
            }
            assert!(shown.iter().any(|text| text == hint), "{label}: {shown:?}");
            assert!(app.task.is_none(), "hovering does not start a task");
        }
    }

    #[test]
    fn the_zoom_keys_leave_the_window_at_its_one_size() {
        let press = |context: &egui::Context| {
            let event = egui::Event::Key {
                key: egui::Key::Plus,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            };
            let _ = context.run_frame(egui::RawInput { events: vec![event], ..Default::default() }, |_| {});
            // A new zoom takes effect as the next frame begins.
            let _ = context.run_frame(egui::RawInput::default(), |_| {});
            context.zoom_factor()
        };
        assert!(press(&egui::Context::default()) > 1.0, "egui zooms unless told not to");
        let context = egui::Context::default();
        no_zoom_keys(&context);
        assert_eq!(press(&context), 1.0);
    }

    #[test]
    fn a_glint_leaves_the_title_bar_where_it_is() {
        let context = egui::Context::default();
        install_fonts(&context);
        let mut app = App::default();
        let mut at = |time: f64| {
            let output = context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                    time: Some(time),
                    ..Default::default()
                },
                |ui| app.frame_ui(ui),
            );
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(t) if t.galley.job.text == "›" => Some(t.pos.x),
                    _ => None,
                })
                .expect("the separator is drawn")
        };
        let rest = at(0.0);
        for step in 0..=20 {
            let time = GLINT_FIRST + GLINT_CROSSING * f64::from(step) / 20.0;
            assert_eq!(at(time), rest, "at {time}");
        }
    }

    #[test]
    fn a_glint_comes_soon_after_launch_then_each_period_left_to_right() {
        let start = GLINT_FIRST;
        let next = GLINT_FIRST + GLINT_PERIOD;
        let rest = |index| if index == 4 { ACCENT } else { MUTED };
        let brightest = |time: f64| (0..NAME.len()).max_by_key(|&index| name_color(index, time).r()).unwrap();
        for time in [0.0, start - 0.01, start + GLINT_CROSSING + 0.01, next - 0.01] {
            assert!((0..NAME.len()).all(|index| name_color(index, time) == rest(index)), "at rest at {time}");
        }
        assert!((0..NAME.len()).all(|index| name_color(index, start) == rest(index)), "it enters without a jump");
        assert!(brightest(start + GLINT_CROSSING * 0.3) < brightest(start + GLINT_CROSSING * 0.7), "left to right");
        assert_eq!(
            name_color(0, start + GLINT_CROSSING * (GLINT_REACH + 0.5) / (NAME.len() as f64 + 2.0 * GLINT_REACH)),
            egui::Color32::WHITE,
            "white at its centre"
        );
        assert_eq!(
            name_color(4, next + GLINT_CROSSING * 0.5),
            name_color(4, start + GLINT_CROSSING * 0.5),
            "again each period"
        );
        assert_eq!(glint_wait(0.0), Duration::from_secs_f64(GLINT_FIRST), "no repaints before the first");
        assert!(
            (glint_wait(start + GLINT_CROSSING).as_secs_f64() - (GLINT_PERIOD - GLINT_CROSSING)).abs() < 1e-9,
            "nor between glints"
        );
        assert_eq!(glint_wait(start + 0.1), Duration::from_millis(33));
    }

    #[test]
    fn a_run_waiting_for_download_mode_opens_on_the_prompt_without_the_card() {
        let mut app = App { task: Some(Task::Restore("a".into())), page: Page::Backups, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        app.on_event(Event::Device("Nest gen 3".into()));
        assert!(!texts(&render_frames(&mut app, WINDOW, 4)).iter().any(|t| t == "Nest gen 3"), "no card before a step");
        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        let shown = texts(&render_frames(&mut app, WINDOW, 4));
        assert!(shown.iter().any(|t| t == "Enter USB download mode"), "{shown:?}");
        assert!(!shown.iter().any(|t| t == "Nest gen 3"), "{shown:?}");
        app.on_event(Event::End { label: WAIT_USB_BOOT_STAGE.into(), elapsed: Duration::ZERO, ok: true });
        app.on_event(Event::Begin("Check the image's SHA-256".into()));
        assert!(
            texts(&render_frames(&mut app, WINDOW, 4)).iter().any(|t| t == "Nest gen 3"),
            "the card comes with the first step"
        );
    }

    #[test]
    fn only_the_u_boot_page_repeats_its_outcome_beside_its_button() {
        for (task, page, beside) in [(Task::Boot, Page::Boot, false), (Task::Uboot, Page::Uboot, true)] {
            let mut app = App { task: Some(task), page, popup_dismissed: true, ..App::default() };
            app.logs.outcome = Some(Ok("It went well".into()));
            let shown = texts(&render_frames(&mut app, WINDOW, 2));
            assert_eq!(shown.iter().any(|t| t == "It went well"), beside, "{page:?}: {shown:?}");
        }
    }

    #[test]
    fn the_run_cards_first_line_stays_on_one_line_uncut() {
        const LONGEST: &str = "Nest gen 3 (diamond3): i.MX6SoloX rev 1.2";
        for task in [Task::SetUp, Task::Backup("a".into()), Task::Restore("a".into()), Task::Uboot, Task::Boot] {
            for failed in [false, true] {
                let doing = task.doing();
                let mut app = App { task: Some(task.clone()), page: Page::SetUp, ..App::default() };
                app.on_event(Event::Device(LONGEST.into()));
                if failed {
                    app.finished_at = Some(Instant::now());
                    app.logs.outcome = Some(Err("no unit".into()));
                } else {
                    app.run = Some(Run::task(|_| {
                        std::thread::sleep(Duration::from_secs(5));
                        Ok(String::new())
                    }));
                    app.on_event(Event::Begin("Read NAND".into()));
                }
                let output = render_frames(&mut app, WINDOW, 4);
                let galley = output
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::epaint::Shape::Text(t) if t.galley.job.text == LONGEST => Some(t.galley.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("{doing}: the unit is drawn"));
                assert!(
                    galley.rows.len() == 1 && !galley.elided,
                    "{doing}, failed {failed}: {} rows, cut {}",
                    galley.rows.len(),
                    galley.elided
                );
            }
        }
    }

    #[test]
    fn the_run_card_grows_with_its_steps_until_its_most() {
        let mut app = App { task: Some(Task::SetUp), page: Page::SetUp, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        // Every step's label visible: inside its clip rect, not scrolled
        // away. The card takes a few frames to measure itself and settle.
        let visible = |app: &mut App, label: &str| {
            let output = render_frames(app, WINDOW, 4);
            output.shapes.iter().any(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text == label => {
                    shape.clip_rect.contains_rect(t.galley.rect.translate(t.pos.to_vec2()))
                }
                _ => false,
            })
        };
        for i in 0..12 {
            app.on_event(Event::Begin(format!("Step number {i}")));
            app.on_event(Event::End { label: format!("Step number {i}"), elapsed: Duration::ZERO, ok: true });
        }
        assert!(visible(&mut app, "Step number 0") && visible(&mut app, "Step number 11"), "twelve steps fit the card");
        for i in 12..40 {
            app.on_event(Event::Begin(format!("Step number {i}")));
        }
        assert!(visible(&mut app, "Step number 39"), "the newest step shows once the card is full");
        assert!(!visible(&mut app, "Step number 0"), "the oldest has scrolled away");
    }

    #[test]
    fn the_run_pane_shows_live_and_past_steps_at_one_size() {
        let size_of = |app: &mut App, label: &str| {
            render_frames(app, WINDOW, 2).shapes.iter().find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text == label => {
                    Some(t.galley.job.sections[0].format.font_id.size)
                }
                _ => None,
            })
        };
        let mut live = App { task: Some(Task::SetUp), page: Page::Logs, logged: true, ..App::default() };
        live.on_event(Event::Device("Nest gen 3 (diamond3)".into()));
        live.on_event(Event::Begin("Load recovery U-Boot".into()));
        assert_eq!(size_of(&mut live, "Load recovery U-Boot"), Some(RUN_STEP_FONT));
        assert_eq!(size_of(&mut live, "Device"), Some(RUN_STEP_FONT));
        let text = "[ 1.0] Selected: Set up\n[ 2.0] Load recovery U-Boot: done (1.2s)\n";
        let run = logs::parse("20261104-120000", Path::new("/nonexistent"), text);
        let mut past = App {
            page: Page::Logs,
            history: vec![run],
            history_selected: Some("20261104-120000".into()),
            ..App::default()
        };
        assert_eq!(size_of(&mut past, "Load recovery U-Boot"), Some(RUN_STEP_FONT));
        assert_eq!(size_of(&mut past, "1.2s"), Some(RUN_STEP_FONT));
    }

    #[test]
    fn the_run_panes_top_part_takes_three_eighths_of_it_at_most() {
        let mut app = App { task: Some(Task::SetUp), page: Page::Logs, logged: true, ..App::default() };
        for i in 0..40 {
            app.on_event(Event::Begin(format!("Step number {i}")));
            app.on_event(Event::End { label: format!("Step number {i}"), elapsed: Duration::ZERO, ok: true });
        }
        let output = render_frames(&mut app, WINDOW, 3);
        let pane = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Rect(r) if r.fill == CARD && r.rect.left() > SIDEBAR_WIDTH => Some(r.rect),
                _ => None,
            })
            .expect("the run pane is drawn");
        let steps_end = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text.starts_with("Step number") => {
                    Some(shape.clip_rect.bottom())
                }
                _ => None,
            })
            .expect("a step is drawn");
        let inner = pane.shrink(16.0);
        let share = (steps_end - inner.top()) / inner.height();
        assert!((share - RUN_TOP_SHARE).abs() < 0.01, "the top part takes {share} of the pane");
    }

    #[test]
    fn boot_takes_any_learning_thermostat_and_uboot_only_a_diamond3() {
        let seen = |device| bus::Seen { device, mode: "app", port: "1".into(), id: (0, 0), serial: None };
        let on = |device| App { bus: bus::Watcher::fixed(bus::Bus::One(seen(device))), ..App::default() };
        for device in [Device::Diamond3, Device::J49, Device::Diamond] {
            assert!(on(device).command_target_on_bus(&Task::Boot), "{device:?} boots");
        }
        assert!(on(Device::Onyx).command_target_on_bus(&Task::Boot), "the Thermostat E does");
        assert!(on(Device::Diamond3).command_target_on_bus(&Task::Uboot));
        assert!(!on(Device::J49).command_target_on_bus(&Task::Uboot), "recovery U-Boot is the 3rd generation's");
        let none = App { bus: bus::Watcher::fixed(bus::Bus::Nothing), ..App::default() };
        assert!(!none.command_target_on_bus(&Task::Boot), "nothing on the bus");
    }

    #[test]
    fn the_logs_page_preselects_the_most_recent_run() {
        let newer = "20261105-100200";
        let mut app = App {
            history: vec![
                logs::parse(newer, Path::new("/x"), "[ 1.0] Back up NAND: done (18.3s)\n"),
                logs::parse("20261105-100100", Path::new("/x"), "[ 1.0] Restore NAND: failed (2.1s): no room\n"),
            ],
            ..App::default()
        };
        app.preselect_latest_run();
        assert_eq!(app.history_selected.as_deref(), Some(newer), "the newest run is shown");
        // A valid choice the user made is kept.
        app.history_selected = Some("20261105-100100".into());
        app.preselect_latest_run();
        assert_eq!(app.history_selected.as_deref(), Some("20261105-100100"));
        // A live run heads the list on its own, so nothing is preselected.
        app.history_selected = None;
        app.task = Some(Task::SetUp);
        app.logged = true;
        app.preselect_latest_run();
        assert_eq!(app.history_selected, None);
        // With no runs, nothing is selected.
        let mut empty = App::default();
        empty.preselect_latest_run();
        assert_eq!(empty.history_selected, None);
    }

    #[test]
    fn the_logs_page_lists_the_folders_runs_and_the_live_one() {
        let dir = temp_dir("logs-page");
        std::fs::create_dir_all(dir.join("20261104-120000")).unwrap();
        std::fs::write(
            dir.join("20261104-120000/unfr0zen.log"),
            "[ 1.0] Selected: Boot the application\n[ 2.0] Chainload stock U-Boot from NAND: done (1.2s)\n",
        )
        .unwrap();
        let mut app = App { page: Page::Logs, ..App::default() };
        app.history = logs::scan(&dir, &[]);
        let shown = texts(&render(&mut app, WINDOW));
        assert!(shown.iter().any(|t| t == "Boot the application"), "{shown:?}");
        assert!(shown.iter().any(|t| t == "Select a run"));
        app.history_selected = Some("20261104-120000".into());
        let shown = texts(&render(&mut app, WINDOW));
        assert!(shown.iter().any(|t| t == "Chainload stock U-Boot from NAND"), "{shown:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_sidebar_takes_no_clicks_while_a_run_goes() {
        let mut app = App { task: Some(Task::SetUp), popup_dismissed: true, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        let context = egui::Context::default();
        install_fonts(&context);
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            context.run_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(WINDOW[0], WINDOW[1]))),
                    events,
                    ..Default::default()
                },
                |ui| app.frame_ui(ui),
            )
        };
        frame(&mut app, Vec::new());
        let at = context.read_response(nav_id(Page::Logs)).unwrap().rect.center();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let click = |app: &mut App| {
            frame(app, vec![egui::Event::PointerMoved(at)]);
            frame(app, vec![press(true)]);
            frame(app, vec![press(false)]);
        };
        click(&mut app);
        assert_eq!(app.page, Page::SetUp);
        app.task = Some(Task::Uboot);
        click(&mut app);
        assert_eq!(app.page, Page::Logs);
    }

    #[test]
    fn the_status_bar_shows_no_task() {
        for outcome in [Ok(String::new()), Err(String::new())] {
            let mut app = App {
                task: Some(Task::Backup("a".into())),
                page: Page::SetUp,
                popup_dismissed: true,
                ..App::default()
            };
            app.logs.outcome = Some(outcome);
            let shown = texts(&render_frames(&mut app, WINDOW, 2));
            assert!(!shown.iter().any(|t| t.starts_with("Back up NAND: ")), "{shown:?}");
        }
        let mut app =
            App { task: Some(Task::Backup("a".into())), page: Page::SetUp, popup_dismissed: true, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(5));
            Ok(String::new())
        }));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(!shown.iter().any(|t| t == "Backing up"), "{shown:?}");
    }

    #[test]
    fn long_outcome_wraps_within_the_logs_page() {
        let message = "the volume has too little free space: 22626304 bytes available, 23236503 bytes required \
                       including staging and reserve; free space on the unit or set up without nestlocal";
        let mut app = App { task: Some(Task::SetUp), page: Page::Logs, logged: true, ..App::default() };
        app.logs.outcome = Some(Err(message.into()));
        let output = render(&mut app, WINDOW);
        let galley = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) if text.galley.job.text == message => Some(&text.galley),
                _ => None,
            })
            .expect("error text is rendered");
        assert!(galley.rows.len() > 1);
        assert!(galley.rect.width() < WINDOW[0] - SIDEBAR_WIDTH);
    }

    #[test]
    fn transfer_texts_add_rate_and_time_once_bytes_move() {
        let mib = 1u64 << 20;
        let texts = |done, next, total, rate| {
            let (size, speed, left) = transfer_texts(done, next, total, rate);
            [size, speed, left]
        };
        assert_eq!(texts(0, 5 * mib, 300 * mib, None), ["0.0 / 300.0 MiB, 5.0 MiB under way", "", ""]);
        assert_eq!(
            texts(60 * mib, 5 * mib, 300 * mib, Some(2.0 * mib as f64)),
            ["60.0 / 300.0 MiB", "2.0 MiB/s", "2m 00s left"],
            "the speed replaces the piece under way"
        );
        assert_eq!(
            texts(290 * mib, 0, 300 * mib, Some(2.0 * mib as f64)),
            ["290.0 / 300.0 MiB", "2.0 MiB/s", "5s left"]
        );
    }

    #[test]
    fn a_new_stage_restarts_the_rate() {
        let mut app = App::default();
        app.on_transfer(0, 10, 100);
        app.on_transfer(50, 10, 100);
        assert_eq!(app.logs.transfer.as_ref().map(|t| (t.done, t.since_done)), Some((50, 0)));
        app.on_transfer(0, 10, 100);
        assert_eq!(app.logs.transfer.as_ref().map(|t| (t.done, t.since_done)), Some((0, 0)));
        app.on_transfer(5, 1, 20);
        assert_eq!(app.logs.transfer.as_ref().map(|t| (t.done, t.total, t.since_done)), Some((5, 20, 5)));
    }

    #[test]
    fn the_bar_advances_through_the_piece_under_way_but_not_past_it() {
        let now = Instant::now();
        let ago = |secs| now - Duration::from_secs(secs);
        // 20 bytes confirmed over the 10 s to the last report: 2 bytes/s.
        let transfer = Transfer { done: 20, next: 8, total: 100, at: ago(2), since: ago(12), since_done: 0 };
        assert_eq!(transfer.rate(), Some(2.0));
        let shown = transfer.shown();
        assert!((24..=25).contains(&shown), "{shown}");
        let stalled = Transfer { at: ago(60), since: ago(70), ..transfer };
        assert_eq!(stalled.shown(), 28, "held at the end of the piece until it is confirmed");
        let first = Transfer { done: 0, next: 8, total: 100, at: ago(5), since: ago(5), since_done: 0 };
        assert_eq!((first.rate(), first.shown()), (None, 0), "no rate yet, nothing to advance by");
    }

    #[test]
    fn the_speed_falls_once_the_piece_under_way_outlasts_it() {
        let now = Instant::now();
        let ago = |secs| now - Duration::from_secs(secs);
        let on_time = Transfer { done: 20, next: 8, total: 100, at: ago(2), since: ago(12), since_done: 0 };
        assert_eq!(on_time.speed(), Some(2.0), "the average while the piece can still make it");
        let stalled = Transfer { at: ago(60), since: ago(70), ..on_time };
        assert!((stalled.speed().unwrap() - 0.4).abs() < 0.01, "{:?}", stalled.speed());
        let finished = Transfer { next: 0, at: ago(60), since: ago(70), ..on_time };
        assert_eq!(finished.speed(), Some(2.0), "later stages leave the last speed alone");
        let first = Transfer { done: 0, at: ago(5), since: ago(5), ..on_time };
        assert_eq!(first.speed(), None);
    }

    #[test]
    fn the_texts_under_the_progress_bar_follow_the_bar_between_reports_in_three_columns() {
        const MIB: u64 = 1 << 20;
        let ago = |secs| Instant::now() - Duration::from_secs(secs);
        let mut app = App { task: Some(Task::Backup("a".into())), page: Page::SetUp, ..App::default() };
        app.run = Some(Run::task(|_| {
            std::thread::sleep(Duration::from_secs(600));
            Ok(String::new())
        }));
        app.on_event(Event::Begin("Back up NAND".into()));
        // 2 MiB/s over the last piece, its report 4 s ago: 8 MiB past the 64.
        app.logs.transfer = Some(Transfer {
            done: 64 * MIB,
            next: 64 * MIB,
            total: 512 * MIB,
            at: ago(4),
            since: ago(36),
            since_done: 0,
        });
        let shapes = render_frames(&mut app, WINDOW, 2).shapes;
        let at = |wanted: &dyn Fn(&str) -> bool| {
            shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Text(t) if wanted(&t.galley.job.text) => {
                        Some((t.galley.job.text.clone(), t.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .unwrap()
        };
        let (size, size_at) = at(&|t| t.contains("/ 512.0 MiB"));
        let (_, speed_at) = at(&|t| t == "2.0 MiB/s");
        let (left, left_at) = at(&|t| t.ends_with(" left"));
        assert!(size.starts_with("72.") && !size.contains("under way"), "{size}");
        assert!(left.starts_with("3m "), "{left}");
        let progress_at = shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Text(t) if t.galley.job.text.ends_with('%') => Some(t.visual_bounding_rect()),
                _ => None,
            })
            .unwrap();
        assert!((speed_at.center().x - progress_at.center().x).abs() < 1.0, "centred under the bar");
        assert!(
            size_at.right() < speed_at.left() && speed_at.right() < left_at.left(),
            "{size_at:?} {speed_at:?} {left_at:?}"
        );
        // A failed run stands at what it reported, with the bar.
        app.run = None;
        app.logs.outcome = Some(Err("no unit".into()));
        let shown = texts(&render_frames(&mut app, WINDOW, 2));
        assert!(shown.iter().any(|t| t == "64.0 / 512.0 MiB"), "{shown:?}");
    }

    #[test]
    fn the_wait_for_sdp_mode_is_a_popup_and_only_a_failure_is_listed() {
        let mut app = App::default();
        app.on_event(Event::Waiting("Hold the button".into()));
        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        assert!(app.sdp_wait.is_some() && app.logs.rows.is_empty());
        assert_eq!(app.logs.waiting.as_deref(), Some("Hold the button"), "the popup shows the prompt");
        app.on_event(Event::End { label: WAIT_USB_BOOT_STAGE.into(), elapsed: Duration::from_secs(3), ok: true });
        assert!(app.sdp_wait.is_none() && app.logs.rows.is_empty() && app.logs.waiting.is_none());

        app.on_event(Event::Begin(WAIT_USB_BOOT_STAGE.into()));
        app.on_event(Event::End { label: WAIT_USB_BOOT_STAGE.into(), elapsed: Duration::from_secs(120), ok: false });
        assert!(app.sdp_wait.is_none());
        assert_eq!(
            app.logs.rows.iter().map(|r| (r.label.as_str(), r.done.map(|d| d.1))).collect::<Vec<_>>(),
            [(WAIT_USB_BOOT_STAGE, Some(false))]
        );
    }

    #[test]
    fn the_device_stays_for_the_run_and_its_silicon_replaces_it() {
        let mut app = App::default();
        app.on_event(Event::Device("Nest gen 3 (diamond3)".into()));
        app.on_event(Event::Begin("Connect to recovery console".into()));
        app.on_event(Event::Device("Nest gen 3 (diamond3): i.MX6SoloX rev 1.2".into()));
        app.on_event(Event::End { label: "Connect to recovery console".into(), elapsed: Duration::ZERO, ok: true });
        assert_eq!(app.logs.device.as_deref(), Some("Nest gen 3 (diamond3): i.MX6SoloX rev 1.2"));
        assert_eq!(app.logs.current(), None);
    }

    #[test]
    fn status_lines_last_until_the_next_step_and_prompts_until_theirs_ends() {
        let mut app = App::default();
        app.on_event(Event::Status("Detected app mode".into()));
        app.on_event(Event::Waiting("Plug it in".into()));
        app.on_event(Event::Begin("Load recovery U-Boot".into()));
        assert!(app.logs.notes.is_empty() && app.logs.waiting.is_some());
        assert_eq!(app.logs.current(), Some("Load recovery U-Boot"));
        app.on_event(Event::End { label: "Load recovery U-Boot".into(), elapsed: Duration::ZERO, ok: true });
        assert!(app.logs.waiting.is_none());
        app.on_event(Event::Status("Matter pairing code: 1234".into()));
        app.on_event(Event::Done(Ok("done".into())));
        assert_eq!(app.logs.notes, ["Matter pairing code: 1234"], "a line after the last step stays");
    }
}
