// Desktop UI: egui window + tray icon. All actions go through the same local
// daemon HTTP API the CLI uses, so behaviour stays identical.

use crate::daemon::ClipboardDecision;
use crate::hotkey::{self, Shortcut};
use crate::update::{self, Staged};
use crate::{
    clean_key, clean_name, clip, file_notice, focus_poll, inbox_get, inbox_seq, load_name,
    offer_clipboard_to, peers_list, pull_from, save_key, save_name, send_file_to, show_existing,
    start_daemon, startup, Action, InboxView, PeerView,
};
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, StrokeKind, Vec2};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use crate::tray_linux::Tray;
#[cfg(windows)]
use crate::tray_win::Tray;

const REFRESH_EVERY: Duration = Duration::from_millis(800);

// Palette
const BG: Color32 = Color32::from_rgb(15, 17, 22);
const CARD: Color32 = Color32::from_rgb(24, 27, 35);
const CARD_HI: Color32 = Color32::from_rgb(33, 37, 48);
const BORDER: Color32 = Color32::from_rgb(43, 48, 62);
const TEXT: Color32 = Color32::from_rgb(232, 235, 242);
const MUTED: Color32 = Color32::from_rgb(139, 147, 167);
pub(crate) const ACCENT: Color32 = Color32::from_rgb(45, 212, 191);
const ACCENT_LIGHT: Color32 = Color32::from_rgb(94, 234, 212);
const ACCENT_DARK: Color32 = Color32::from_rgb(20, 184, 166);
const ON_ACCENT: Color32 = Color32::from_rgb(8, 20, 19);
const OK: Color32 = Color32::from_rgb(52, 211, 153);
const WARN: Color32 = Color32::from_rgb(251, 191, 36);
const ERR: Color32 = Color32::from_rgb(248, 113, 113);

pub fn run(name: Option<String>, at_login: bool) -> Result<(), String> {
    std::panic::set_hook(Box::new(|info| {
        crate::report_fatal(&format!("copypaste crashed: {info}"));
    }));
    crate::log_line("window starting");
    let initial = name.or_else(load_name);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("copypaste")
            .with_app_id("copypaste")
            .with_icon(app_icon())
            .with_inner_size([620.0, 540.0])
            .with_min_inner_size([480.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "copypaste",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            let wake_ctx = cc.egui_ctx.clone();
            let shortcut = Shortcut::load();
            let (change_shortcut, hotkey_events) =
                hotkey::spawn(shortcut.clone(), move || wake_ctx.request_repaint());
            let updates = update::watch(cc.egui_ctx.clone(), Duration::ZERO);
            let mut app = App::new(initial, shortcut, change_shortcut, hotkey_events, updates);
            if at_login && app.tray.is_some() {
                app.in_tray = true;
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            crate::signal_ready();
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

fn setup_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = Color32::from_rgb(11, 13, 17);
    v.faint_bg_color = CARD;
    v.hyperlink_color = ACCENT;
    v.warn_fg_color = WARN;
    v.error_fg_color = ERR;
    v.selection.bg_fill = Color32::from_rgb(18, 78, 72);
    v.selection.stroke = Stroke::new(1.0, ACCENT);

    let r = CornerRadius::same(8);
    v.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: CARD,
        weak_bg_fill: CARD,
        bg_stroke: Stroke::new(1.0, BORDER),
        corner_radius: CornerRadius::same(10),
        fg_stroke: Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    v.widgets.inactive = egui::style::WidgetVisuals {
        bg_fill: CARD_HI,
        weak_bg_fill: CARD_HI,
        bg_stroke: Stroke::new(1.0, BORDER),
        corner_radius: r,
        fg_stroke: Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    v.widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: Color32::from_rgb(42, 47, 61),
        weak_bg_fill: Color32::from_rgb(42, 47, 61),
        bg_stroke: Stroke::new(1.0, ACCENT),
        corner_radius: r,
        fg_stroke: Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    v.widgets.active = egui::style::WidgetVisuals {
        bg_fill: Color32::from_rgb(30, 34, 44),
        weak_bg_fill: Color32::from_rgb(30, 34, 44),
        bg_stroke: Stroke::new(1.0, ACCENT),
        corner_radius: r,
        fg_stroke: Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    v.widgets.open = v.widgets.active;
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(10.0, 8.0);
        s.spacing.button_padding = Vec2::new(14.0, 7.0);
        s.spacing.interact_size.y = 32.0;
        s.spacing.window_margin = Margin::same(16);
    });
}

struct App {
    ctx: Option<Arc<crate::Ctx>>,
    name_input: String,
    start_error: String,
    peers: Vec<PeerView>,
    last_refresh: Option<Instant>,
    status: String,
    status_err: bool,
    quitting: bool,
    tray: Option<Tray>,
    tray_error: String,
    show_settings: bool,
    startup_enabled: Option<bool>,
    startup_error: Option<String>,
    key_input: String,
    key_msg: String,
    key_err: bool,
    confirm_key_removal: bool,
    name_edit: String,
    name_msg: String,
    name_err: bool,
    inbox_seq: u64,
    shown_clipboard_offer: Option<String>,
    file_seq: u64,
    task_results: Arc<Mutex<Vec<TaskResult>>>,
    active_tasks: Arc<AtomicUsize>,
    updates: Receiver<Staged>,
    staged_update: Option<Staged>,
    update_ready: bool,
    in_tray: bool,
    env_key: bool,
    popup: Option<Popup>,
    popup_drawn_in_logic: bool,
    shortcut: Shortcut,
    change_shortcut: Sender<Shortcut>,
    hotkey_events: Receiver<hotkey::Event>,
    shortcut_input: String,
    shortcut_pending: bool,
    shortcut_message: Option<Result<String, String>>,
    hotkey_err: Option<String>,
    screen: crate::screen_ui::ScreenUi,
}

struct TaskResult {
    result: Result<String, String>,
    show_window: bool,
}

/// Small frameless menu shown at the mouse cursor by the Quick paste shortcut.
struct Popup {
    /// Window that had focus before the menu opened; after choosing we paste
    /// into it. None when opened from the in-window Quick paste button.
    target: Option<usize>,
    /// Cursor x, y and screen width, height in physical pixels.
    place: Option<(f32, f32, f32, f32)>,
    focused: bool,
    peers: Vec<PeerView>,
    selected: usize,
}

impl App {
    fn new(
        initial_name: Option<String>,
        shortcut: Shortcut,
        change_shortcut: Sender<Shortcut>,
        hotkey_events: Receiver<hotkey::Event>,
        updates: Receiver<Staged>,
    ) -> Self {
        let env_key = std::env::var("COPYPASTE_KEY")
            .ok()
            .filter(|k| !k.is_empty())
            .is_some();
        let mut app = App {
            ctx: None,
            name_input: String::new(),
            start_error: String::new(),
            peers: Vec::new(),
            last_refresh: None,
            status: String::new(),
            status_err: false,
            quitting: false,
            tray: None,
            tray_error: String::new(),
            show_settings: false,
            startup_enabled: None,
            startup_error: None,
            key_input: String::new(),
            key_msg: String::new(),
            key_err: false,
            confirm_key_removal: false,
            name_edit: String::new(),
            name_msg: String::new(),
            name_err: false,
            inbox_seq: 0,
            shown_clipboard_offer: None,
            file_seq: 0,
            task_results: Arc::new(Mutex::new(Vec::new())),
            active_tasks: Arc::new(AtomicUsize::new(0)),
            updates,
            staged_update: None,
            update_ready: false,
            in_tray: false,
            env_key,
            popup: None,
            popup_drawn_in_logic: false,
            shortcut_input: shortcut.to_string(),
            shortcut,
            change_shortcut,
            hotkey_events,
            shortcut_pending: false,
            shortcut_message: None,
            hotkey_err: None,
            screen: crate::screen_ui::ScreenUi::default(),
        };
        if let Some(n) = initial_name {
            app.start(&n);
        }
        app
    }

    fn start(&mut self, raw_name: &str) {
        match start_daemon(raw_name) {
            Ok(ctx) => {
                let name = ctx.name();
                save_name(&name);
                self.name_input = name.clone();
                self.name_edit = name;
                ctx.gui_attached
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.inbox_seq = inbox_seq().unwrap_or(0);
                self.file_seq = file_notice().map(|n| n.seq).unwrap_or(0);
                self.ctx = Some(ctx);
                self.start_error.clear();
                self.last_refresh = None;
                self.show_settings = false;
                let queue = Arc::new(Mutex::new(Vec::new()));
                match Tray::new(queue) {
                    Ok(t) => self.tray = Some(t),
                    Err(e) => self.tray_error = e,
                }
                self.set_ok("You are online. Pick a teammate below to share your clipboard.".into());
            }
            Err(e) => {
                self.name_input = raw_name.trim().to_string();
                self.start_error = match show_existing() {
                    Some(false) => "copypaste is already running headless on this computer (`copypaste serve`). Stop that first.".into(),
                    _ => e,
                };
            }
        }
    }

    fn show_window(&mut self, egui_ctx: &egui::Context) {
        self.in_tray = false;
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn mark_detached(&mut self) {
        if let Some(c) = &self.ctx {
            c.gui_attached
                .store(false, std::sync::atomic::Ordering::Relaxed);
            c.cancel_clipboard_offer();
            c.consent.cancel_all();
            c.screen.stop();
        }
        self.quitting = true;
    }

    fn install_update_if_idle(&mut self, egui_ctx: &egui::Context) {
        if self.staged_update.is_none() {
            self.staged_update = self.updates.try_recv().ok();
        }
        if self.staged_update.is_none()
            || self.quitting
            || self.active_tasks.load(Ordering::Acquire) != 0
            || self.popup.is_some()
        {
            return;
        }
        let daemon = self.ctx.clone();
        let _idle = if let Some(daemon) = &daemon {
            let Ok(guard) = daemon.transfer_gate.try_write() else { return };
            if daemon.screen.current().is_some() || daemon.consent.file_expected() {
                return;
            }
            Some(guard)
        } else {
            None
        };
        let update = self.staged_update.take().expect("staged update");
        match update::schedule(update, self.in_tray) {
            Ok(()) => {
                if let Some(daemon) = &daemon {
                    daemon.updating.store(true, Ordering::Relaxed);
                }
                self.handle(Action::Quit, egui_ctx);
            }
            Err(error) => {
                crate::log_line(&format!("Could not schedule update: {error}"));
                self.set_err(format!("Could not schedule update: {error}"));
                self.updates = update::watch(egui_ctx.clone(), update::CHECK_INTERVAL);
            }
        }
    }

    fn toggle_settings(&mut self, daemon: &crate::Ctx) {
        self.show_settings = !self.show_settings;
        self.key_msg.clear();
        self.key_input.clear();
        self.name_msg.clear();
        if self.show_settings {
            self.name_edit = daemon.name();
            match startup::is_enabled() {
                Ok(enabled) => {
                    self.startup_enabled = Some(enabled);
                    self.startup_error = None;
                }
                Err(error) => {
                    self.startup_enabled = None;
                    self.startup_error = Some(format!("Could not read startup setting: {error}"));
                }
            }
            if !self.shortcut_pending {
                self.shortcut_input = self.shortcut.to_string();
                self.shortcut_message = None;
            }
        }
    }

    fn save_shortcut(&mut self, shortcut: Result<Shortcut, String>) {
        match shortcut.and_then(|shortcut| {
            self.change_shortcut
                .send(shortcut)
                .map_err(|_| "The shortcut listener has stopped.".into())
        }) {
            Ok(()) => {
                self.shortcut_pending = true;
                self.shortcut_message = None;
            }
            Err(e) => self.shortcut_message = Some(Err(e)),
        }
    }

    fn save_name_from_input(&mut self, daemon: &crate::Ctx) {
        match clean_name(&self.name_edit) {
            Ok(n) => {
                let changed = n != daemon.name();
                daemon.set_name(&n);
                save_name(&n);
                self.name_edit = n.clone();
                self.name_msg = if changed {
                    format!("You are now \"{n}\". Teammates see it within a few seconds.")
                } else {
                    "Name unchanged.".into()
                };
                self.name_err = false;
            }
            Err(e) => {
                self.name_msg = e;
                self.name_err = true;
            }
        }
    }

    fn set_ok(&mut self, msg: String) {
        self.status = msg;
        self.status_err = false;
    }

    fn set_err(&mut self, msg: String) {
        self.status = msg;
        self.status_err = true;
    }

    fn handle(&mut self, action: Action, egui_ctx: &egui::Context) {
        match action {
            Action::Show => self.show_window(egui_ctx),
            Action::Quit => {
                self.mark_detached();
                egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            // Network calls run off the UI thread: a slow or offline peer used
            // to freeze the window until the HTTP timeouts expired.
            Action::Send(peer) => {
                let label = self.peer_label(&peer);
                self.set_ok(format!("Waiting for {label} to accept your clipboard…"));
                self.spawn_task(move || offer_clipboard_to(&peer));
            }
            Action::SendFile(peer) => self.send_file(&peer),
            Action::StopScreen => {
                if let Some(daemon) = &self.ctx {
                    daemon.screen.stop();
                }
            }
            Action::Pull(peer) => {
                let label = self.peer_label(&peer);
                self.set_ok(format!("Waiting for {label} to share their clipboard…"));
                self.spawn_task(move || {
                    let text = pull_from(&peer)?;
                    let chars = text.chars().count();
                    clip::write(&text)?;
                    Ok(format!("Copied {label}'s clipboard ({chars} chars). Press Ctrl+V to paste."))
                });
            }
            Action::PasteInbox => match inbox_get() {
                Ok(InboxView { from, text }) => {
                    self.put_clipboard(&text, format!("clipboard from {from}"))
                }
                Err(e) => self.set_err(e),
            },
            Action::SetPaused(paused) => {
                let Some(daemon) = self.ctx.clone() else {
                    return;
                };
                daemon.paused.store(paused, Ordering::Relaxed);
                if let Some(tray) = &mut self.tray {
                    tray.set_paused(paused);
                }
                if paused {
                    daemon.cancel_clipboard_offer();
                    daemon.consent.cancel_all();
                    daemon.screen.stop();
                    self.status.clear();
                    self.status_err = false;
                } else {
                    self.set_ok("You are back online. Teammates see you within a few seconds.".into());
                }
            }
        }
    }

    fn peer_label(&self, peer: &str) -> String {
        self.peers
            .iter()
            .find(|p| p.id == peer)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| peer.to_string())
    }

    fn spawn_task<F>(&self, f: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        self.spawn_visible_task(false, f);
    }

    fn spawn_visible_task<F>(&self, show_window: bool, f: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        let results = Arc::clone(&self.task_results);
        let active = Arc::clone(&self.active_tasks);
        active.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let result = f();
            results.lock().unwrap().push(TaskResult { result, show_window });
            active.fetch_sub(1, Ordering::Release);
        });
    }

    fn send_file(&mut self, peer_id: &str) {
        let Some(peer) = self.peers.iter().find(|p| p.id == peer_id).cloned() else {
            return;
        };
        let path = match pick_file() {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                self.set_err(e);
                return;
            }
        };
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.set_ok(format!("Waiting for {} to accept {fname}…", peer.name));
        self.spawn_task(move || send_file_to(&peer.id, &path));
    }

    fn put_clipboard(&mut self, text: &str, source: String) {
        match clip::write(text) {
            Ok(()) => self.set_ok(format!("Pasted {source} ({} chars)", text.chars().count())),
            Err(e) => self.set_err(e),
        }
    }

    fn draw_clipboard_offer(&mut self, egui_ctx: &egui::Context) -> bool {
        let Some(daemon) = self.ctx.clone() else {
            return false;
        };
        let offer = daemon
            .clipboard_offer
            .lock()
            .unwrap()
            .as_ref()
            .filter(|offer| offer.awaits_decision())
            .map(|offer| (offer.id.clone(), offer.from.clone(), offer.chars));
        let Some((id, from, chars)) = offer else {
            return false;
        };
        let decision = confirm(
            egui_ctx,
            egui::Id::unique(("clipboard offer", &id)),
            "Incoming clipboard",
            Some((&from, &format!("{chars} characters"))),
            "Copy this text to replace the contents of your clipboard.",
            ("Decline", "Copy to clipboard"),
        );
        if decision == Some(true) {
            self.set_ok(format!("Copying clipboard from {from}…"));
            self.spawn_task(move || {
                let (result, response) = std::sync::mpsc::channel();
                daemon.decide_clipboard_offer(&id, ClipboardDecision::Accept(result))?;
                response
                    .recv()
                    .map_err(|_| "Clipboard request ended before copying.".to_string())?
            });
        } else if decision == Some(false) {
            match daemon.decide_clipboard_offer(&id, ClipboardDecision::Decline) {
                Ok(()) => self.set_ok(format!("Declined clipboard from {from}.")),
                Err(e) => self.set_err(e),
            }
        }
        true
    }

    fn draw_approval_request(&mut self, egui_ctx: &egui::Context) -> bool {
        let Some(daemon) = self.ctx.clone() else {
            return false;
        };
        let Some(request) = daemon.consent.pending().into_iter().next() else {
            return false;
        };
        let (heading, message, allow_label) = match &request.kind {
            crate::consent::Kind::Clipboard => (
                "Clipboard request",
                "Share the current text on your clipboard with this device.".into(),
                "Share clipboard",
            ),
            crate::consent::Kind::File { name, size } => (
                "Incoming file",
                format!("Save “{name}” ({size} bytes) to Downloads/copypaste."),
                "Accept file",
            ),
        };
        if let Some(allow) = confirm(
            egui_ctx,
            egui::Id::unique(("approval request", request.id)),
            heading,
            Some((&request.from, &request.ip.to_string())),
            &message,
            ("Decline", allow_label),
        ) {
            if daemon.consent.decide(request.id, allow) {
                let message = if allow { "Request approved." } else { "Request declined." };
                self.set_ok(message.into());
            } else {
                self.set_err("Request expired or already answered.".into());
            }
        }
        true
    }

    fn draw_key_removal(&mut self, egui_ctx: &egui::Context) -> bool {
        if !self.confirm_key_removal {
            return false;
        }
        let Some(daemon) = self.ctx.clone().filter(|daemon| daemon.key_is_set()) else {
            self.confirm_key_removal = false;
            return false;
        };
        if let Some(remove) = confirm(
            egui_ctx,
            egui::Id::unique("remove team key"),
            "Remove team key?",
            None,
            "Devices on your local network will be able to contact copypaste without a team key. Pending requests and screen sharing will end.",
            ("Cancel", "Remove key"),
        ) {
            self.confirm_key_removal = false;
            if remove {
                self.remove_key(&daemon);
            }
        }
        true
    }

    fn save_key_from_input(&mut self, daemon: &crate::Ctx) {
        match clean_key(&self.key_input) {
            Ok(Some(k)) => {
                daemon.set_key(Some(k.clone()));
                let persist = save_key(&Some(k));
                self.key_input.clear();
                match persist {
                    Ok(()) => {
                        self.key_msg =
                            "Team key saved. Everyone on the team must use the same key.".into();
                        self.key_err = false;
                    }
                    Err(e) => {
                        self.key_msg = format!("Key active for this session, but {e}");
                        self.key_err = true;
                    }
                }
            }
            Ok(None) => {
                self.key_msg = "Type a key first, or use Remove key.".into();
                self.key_err = true;
            }
            Err(e) => {
                self.key_msg = e;
                self.key_err = true;
            }
        }
    }

    fn remove_key(&mut self, daemon: &crate::Ctx) {
        daemon.set_key(None);
        match save_key(&None) {
            Ok(()) => {
                self.key_msg =
                    "Team key removed. Devices on this LAN can contact copypaste without a key."
                        .into();
                self.key_err = false;
            }
            Err(e) => {
                self.key_msg = format!("Key disabled for this session, but {e}");
                self.key_err = true;
            }
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, daemon: &crate::Ctx, egui_ctx: &egui::Context) {
        let name = daemon.name();
        ui.horizontal(|ui| {
            logo(ui, 36.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("copypaste").size(18.0).strong());
                ui.label(
                    RichText::new("clipboard across your LAN")
                        .size(11.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let paused = daemon.paused.load(Ordering::Relaxed);
                let (state_label, state_color) = if paused {
                    ("Off", WARN)
                } else {
                    ("Online", OK)
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(state_label).size(12.0).color(state_color))
                            .min_size(Vec2::new(0.0, 30.0)),
                    )
                    .on_hover_text(if paused {
                        "Sharing is off — click to turn on"
                    } else {
                        "Sharing is on — click to turn off"
                    })
                    .clicked()
                {
                    self.handle(Action::SetPaused(!paused), egui_ctx);
                }
                let (label, color) = if daemon.key_is_set() {
                    ("Team key: set", OK)
                } else {
                    ("Team key: not set", WARN)
                };
                if ui
                    .add(
                        egui::Button::new(RichText::new(label).size(12.0).color(color))
                            .min_size(Vec2::new(0.0, 30.0)),
                    )
                    .on_hover_text("Open settings")
                    .clicked()
                {
                    self.toggle_settings(daemon);
                }
                let chip_resp = chip_frame(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    avatar(ui, &name, 22.0);
                    ui.label(RichText::new(&name).size(13.0).strong());
                    ui.label(RichText::new("you").size(11.0).color(MUTED));
                });
                let click = ui.interact(
                    chip_resp.response.rect,
                    egui::Id::unique("you-chip"),
                    egui::Sense::click(),
                );
                if click
                    .on_hover_text("Change your name")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.toggle_settings(daemon);
                }
            });
        });
    }

    fn name_screen(&mut self, ui: &mut egui::Ui) {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            logo(ui, 56.0);
            ui.add_space(6.0);
            ui.label(RichText::new("copypaste").size(26.0).strong());
            ui.label(
                RichText::new("Share your clipboard with people on this LAN.")
                    .size(13.0)
                    .color(MUTED),
            );
            ui.add_space(22.0);
            ui.label(RichText::new("What should people call you?").size(13.0).strong());
            ui.add_space(2.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.name_input)
                    .hint_text("e.g. ali")
                    .desired_width(300.0)
                    .margin(Margin::symmetric(10, 8)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(8.0);
            if primary_button(ui, "Start").clicked() || enter {
                let name = self.name_input.clone();
                self.start(&name);
            }
            if !self.start_error.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new(&self.start_error).size(12.5).color(ERR));
            }
            ui.add_space(18.0);
            ui.label(
                RichText::new(
                    "After starting, copypaste lives in the tray. Closing the window only hides it.",
                )
                .size(11.5)
                .color(MUTED),
            );
        });
    }

    fn main_screen(&mut self, ui: &mut egui::Ui, egui_ctx: &egui::Context) {
        let daemon = self.ctx.clone().expect("daemon running");
        self.header(ui, &daemon, egui_ctx);
        self.screen.banner(ui);
        ui.add_space(10.0);

        if self.show_settings {
            self.settings_panel(ui, &daemon);
            return;
        }

        if daemon.paused.load(Ordering::Relaxed) {
            warn_banner(
                ui,
                "Sharing is off — you are hidden from the LAN and cannot send or receive. Click Off above to turn it on.",
            );
            ui.add_space(8.0);
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new("People on this LAN").size(15.0).strong());
            chip(ui, &self.peers.len().to_string(), MUTED, CARD_HI);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new("auto-refresh").size(11.0).color(MUTED));
            });
        });
        ui.add_space(2.0);

        let mut pending: Option<Action> = None;
        let mut screen_action = None;
        if self.peers.is_empty() {
            empty_state(ui);
        }
        let online = !daemon.paused.load(Ordering::Relaxed);
        for p in &self.peers {
            ui.push_id(&p.id, |ui| {
                card().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        avatar(ui, &p.name, 40.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                egui::Label::new(RichText::new(&p.name).size(15.5).strong())
                                    .truncate(),
                            );
                            ui.label(RichText::new(&p.host).size(11.5).color(MUTED).monospace());
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if primary_button(ui, "Send clipboard").clicked() {
                            pending = Some(Action::Send(p.id.clone()));
                        }
                        if secondary_button(ui, "Request clipboard").clicked() {
                            pending = Some(Action::Pull(p.id.clone()));
                        }
                        if secondary_button(ui, "Send file").clicked() {
                            pending = Some(Action::SendFile(p.id.clone()));
                        }
                        ui.add_enabled_ui(online, |ui| {
                            let chevron = egui::Atom::paint(Vec2::new(8.0, 5.0), |ui, args| {
                                let rect = args.rect.shrink(0.5);
                                ui.painter().add(egui::Shape::line(
                                    vec![rect.left_top(), rect.center_bottom(), rect.right_top()],
                                    Stroke::new(1.25, ui.visuals().text_color()),
                                ));
                            });
                            let button =
                                egui::Button::new((RichText::new("Screen").size(13.0), chevron))
                                    .min_size(Vec2::new(0.0, 34.0));
                            egui::containers::menu::MenuButton::from_button(button).ui(ui, |ui| {
                                if ui.button("Share screen area").clicked() {
                                    screen_action = Some((p.id.clone(), true));
                                    ui.close();
                                }
                                if ui.button("Request screen area").clicked() {
                                    screen_action = Some((p.id.clone(), false));
                                    ui.close();
                                }
                            });
                        });
                    });
                });
            });
        }

        if let Some((peer, sharing)) = screen_action {
            if let Err(error) = daemon.screen.begin(&daemon, &peer, sharing) {
                self.set_err(error);
            }
            egui_ctx.request_repaint();
        }

        ui.add_space(6.0);
        card().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new("Received clipboard").size(14.0).strong());
                    ui.label(
                        RichText::new("Copy the last received text to your clipboard again.")
                            .size(11.5)
                            .color(MUTED),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "Paste last received").clicked() {
                        pending = Some(Action::PasteInbox);
                    }
                });
            });
        });

        if !self.tray_error.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Tray icon unavailable: {}", self.tray_error))
                    .size(11.5)
                    .color(WARN),
            );
        }
        if let Some(e) = &self.hotkey_err {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "Global hotkey {} unavailable: {e} — use the Quick paste button.",
                    self.shortcut
                ))
                .size(11.5)
                .color(WARN),
            );
        }
        if !self.status.is_empty() {
            ui.add_space(8.0);
            status_banner(ui, &self.status, self.status_err);
        }

        ui.add_space(10.0);
        let footer_hint = if self.tray_error.is_empty() {
            "UDP 45678 | TCP 45679 | closing the window hides to tray"
        } else {
            "UDP 45678 | TCP 45679 | closing the window quits"
        };
        let mut quick = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new(footer_hint).size(11.0).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost_button(ui, "Quit").clicked() {
                    pending = Some(Action::Quit);
                }
                if ghost_button(ui, &format!("Quick paste ({})", self.shortcut)).clicked() {
                    quick = true;
                }
            });
        });
        if quick {
            self.open_popup(None);
        }

        if let Some(a) = pending {
            self.handle(a, egui_ctx);
        }
    }

    fn open_popup(&mut self, target: Option<usize>) {
        self.popup = Some(Popup {
            target,
            place: hotkey::cursor_place(),
            focused: false,
            peers: self.peers.clone(),
            selected: 0,
        });
    }

    fn handle_popup_choice(&mut self, choice: Option<String>, target: Option<usize>) {
        match choice {
            None => {
                if let Some(t) = target {
                    hotkey::paste_into(t);
                    self.set_ok("Pasted your clipboard.".into());
                } else {
                    self.set_ok("Your clipboard is ready — press Ctrl+V where you want it.".into());
                }
            }
            Some(peer) => {
                let label = self.peer_label(&peer);
                self.set_ok(format!("Waiting for {label} to share their clipboard…"));
                self.spawn_visible_task(target.is_some(), move || {
                    let text = pull_from(&peer)?;
                    let chars = text.chars().count();
                    clip::write(&text)?;
                    if target.is_some_and(hotkey::paste_if_active) {
                        return Ok(format!("Pasted {label}'s clipboard ({chars} chars)"));
                    }
                    let msg = format!("Copied {label}'s clipboard ({chars} chars). Press Ctrl+V to paste.");
                    if target.is_some() {
                        notify(&msg);
                    }
                    Ok(msg)
                });
            }
        }
    }

    fn draw_popup(&mut self, egui_ctx: &egui::Context) {
        let Some(mut popup) = self.popup.take() else {
            return;
        };
        let peers = &popup.peers;
        let me = self.ctx.as_ref().map(|c| c.name()).unwrap_or_default();
        let paused = self
            .ctx
            .as_ref()
            .is_some_and(|c| c.paused.load(Ordering::Relaxed));
        let rows = 1 + peers.len();
        let width = 320.0_f32;
        let height = (58.0 + rows as f32 * 54.0 + if paused { 22.0 } else { 0.0 }).min(480.0);
        let ppp = egui_ctx.native_pixels_per_point().unwrap_or(1.0).max(0.5);
        let mut builder = egui::ViewportBuilder::default()
            .with_title("copypaste")
            .with_inner_size([width, height])
            .with_min_inner_size([width, height])
            .with_max_inner_size([width, height])
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false);
        if let Some((cx, cy, sw, sh)) = popup.place {
            let x = ((cx - 10.0) / ppp).clamp(0.0, (sw / ppp - width).max(0.0));
            let y = ((cy - 10.0) / ppp).clamp(0.0, (sh / ppp - height).max(0.0));
            builder = builder.with_position([x, y]);
        }

        let mut picked = None;
        let mut close = false;
        let viewport = egui::ViewportId::from_hash_of("quick-paste");
        egui_ctx.show_viewport_immediate(
            viewport,
            builder,
            |ui, _| {
                let focused = ui.input(|i| i.viewport().focused);
                if focused == Some(true) {
                    popup.focused = true;
                } else if focused == Some(false) && popup.focused {
                    close = true; // clicked outside the menu
                }
                let previous = popup.selected;
                ui.input_mut(|input| {
                    let none = egui::Modifiers::NONE;
                    close |= input.viewport().close_requested()
                        || input.consume_key(none, egui::Key::Escape);
                    let up = input.count_and_consume_key(none, egui::Key::ArrowUp);
                    let down = input.count_and_consume_key(none, egui::Key::ArrowDown);
                    popup.selected = (popup.selected + down).saturating_sub(up).min(rows - 1);
                    if input.consume_key(none, egui::Key::Enter) {
                        picked = Some(popup.selected);
                    }
                });
                let moved = previous != popup.selected;
                let rect = ui.max_rect();
                let p = ui.painter();
                p.rect_filled(rect, 0.0, BG);
                p.rect_stroke(
                    rect.shrink(0.5),
                    0.0,
                    Stroke::new(1.0, BORDER),
                    StrokeKind::Inside,
                );
                egui::Frame::default()
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(ui.available_height());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Quick paste").size(13.0).strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("↑ ↓ Select    Enter Paste").size(10.5).color(MUTED),
                                    );
                                },
                            );
                        });
                        if paused {
                            ui.label(
                                RichText::new("Sharing is off — turn it on to paste from others.")
                                    .size(11.0)
                                    .color(WARN),
                            );
                        }
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let mut draw_row = |index, id, avatar_name, title, sub| {
                                    let selected = popup.selected == index;
                                    let row = menu_row(ui, id, avatar_name, title, sub, selected);
                                    if selected && moved {
                                        ui.scroll_to_rect(row.rect, None);
                                    }
                                    if row.clicked() {
                                        picked = Some(index);
                                    }
                                };
                                draw_row(
                                    0,
                                    egui::Id::unique("quick-myself"),
                                    &me,
                                    "Myself",
                                    "your clipboard as it is",
                                );
                                for (index, peer) in peers.iter().enumerate() {
                                    draw_row(
                                        index + 1,
                                        egui::Id::unique(("quick-peer", &peer.id)),
                                        &peer.name,
                                        &peer.name,
                                        &peer.host,
                                    );
                                }
                                if peers.is_empty() {
                                    ui.label(
                                        RichText::new("No one else is online right now.")
                                            .size(11.5)
                                            .color(MUTED),
                                    );
                                }
                            });
                    });
            },
        );
        if close || picked.is_some() {
            egui_ctx.send_viewport_cmd_to(viewport, egui::ViewportCommand::Close);
            egui_ctx.request_repaint();
            if !close {
                if let Some(index) = picked {
                    let choice = index.checked_sub(1).map(|i| popup.peers[i].id.clone());
                    self.handle_popup_choice(choice, popup.target);
                }
            }
        } else {
            self.popup = Some(popup);
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui, daemon: &crate::Ctx) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Settings").size(17.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, "Done").clicked() {
                    self.show_settings = false;
                }
            });
        });
        ui.add_space(2.0);

        card().show(ui, |ui| {
            let mut enabled = self.startup_enabled.unwrap_or(false);
            let response = ui.add_enabled(
                self.startup_enabled.is_some(),
                egui::Checkbox::new(&mut enabled, "Run at startup"),
            );
            if response.changed() {
                match startup::set_enabled(enabled) {
                    Ok(()) => {
                        self.startup_enabled = Some(enabled);
                        self.startup_error = None;
                    }
                    Err(error) => {
                        self.startup_error =
                            Some(format!("Could not change startup setting: {error}"));
                    }
                }
            }
        });
        if let Some(error) = &self.startup_error {
            status_banner(ui, error, true);
        }
        ui.add_space(12.0);

        ui.label(RichText::new("Quick paste shortcut").size(13.5).strong());
        ui.label(
            RichText::new("Use + between keys, for example Ctrl+Shift+V or Alt+F8.")
                .size(12.0)
                .color(MUTED),
        );
        card().show(ui, |ui| {
            let response = ui.add_enabled(
                !self.shortcut_pending,
                egui::TextEdit::singleline(&mut self.shortcut_input)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 8)),
            );
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_enabled_ui(!self.shortcut_pending, |ui| {
                ui.horizontal(|ui| {
                    if primary_button(ui, "Save shortcut").clicked() || enter {
                        self.save_shortcut(self.shortcut_input.parse());
                    }
                    if secondary_button(ui, "Restore default").clicked() {
                        self.save_shortcut(Ok(Shortcut::default()));
                    }
                });
            });
        });
        if let Some(message) = &self.shortcut_message {
            match message {
                Ok(text) => status_banner(ui, text, false),
                Err(text) => status_banner(ui, text, true),
            }
        }
        if let Some(error) = &self.hotkey_err {
            warn_banner(ui, &format!("Global shortcut {} unavailable: {error}", self.shortcut));
        }

        ui.add_space(12.0);
        ui.label(RichText::new("Your name").size(13.5).strong());
        ui.label(
            RichText::new("Teammates see this name. Changing it updates their list within a few seconds.")
                .size(12.0)
                .color(MUTED),
        );
        ui.add_space(2.0);
        card().show(ui, |ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.name_edit)
                    .hint_text("your name")
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 8)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(6.0);
            if primary_button(ui, "Save name").clicked() || enter {
                self.save_name_from_input(daemon);
            }
        });
        if !self.name_msg.is_empty() {
            ui.add_space(8.0);
            status_banner(ui, &self.name_msg, self.name_err);
        }

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Team key").size(13.5).strong());
            if daemon.key_is_set() {
                chip(ui, "active", OK, Color32::from_rgb(17, 46, 37));
            } else {
                chip(ui, "not set", WARN, Color32::from_rgb(52, 42, 14));
            }
        });
        ui.label(
            RichText::new(
                "A shared secret that every teammate must set to the same value. It limits who can contact your app. Clipboard access and incoming files still require your approval.",
            )
            .size(12.5)
            .color(MUTED),
        );
        ui.add_space(4.0);
        card().show(ui, |ui| {
            ui.label(
                RichText::new(if daemon.key_is_set() {
                    "A key is set. Type a new one to replace it."
                } else {
                    "No key yet. Set one and share it with your team."
                })
                .size(12.5)
                .color(MUTED),
            );
            ui.add_space(2.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.key_input)
                    .password(true)
                    .hint_text("team secret")
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(10, 8)),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if primary_button(ui, "Save key").clicked() || enter {
                    self.save_key_from_input(daemon);
                }
                if daemon.key_is_set() && secondary_button(ui, "Remove key").clicked() {
                        self.confirm_key_removal = true;
                }
            });
            if self.env_key {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "COPYPASTE_KEY is set in the environment; it takes over on the next launch.",
                    )
                    .size(11.5)
                    .color(WARN),
                );
            }
        });
        if !self.key_msg.is_empty() {
            ui.add_space(8.0);
            status_banner(ui, &self.key_msg, self.key_err);
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "The key is saved in your user config folder.",
            )
            .size(11.0)
            .color(MUTED),
        );
    }
}

impl eframe::App for App {
    // Runs every pass, including while the window is hidden in the tray.
    fn logic(&mut self, egui_ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.update_ready && self.start_error.is_empty() {
            self.update_ready = true;
            update::signal_ready();
        }
        if egui_ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            self.confirm_key_removal = false;
            if self.tray.is_some() {
                if let Some(daemon) = &self.ctx {
                    daemon.cancel_clipboard_offer();
                    daemon.screen.stop();
                    self.screen.window_closed();
                }
                // Hide to the tray; the app keeps running there.
                self.in_tray = true;
                egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                egui_ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                // No tray to come back from: closing the window must really quit.
                self.mark_detached();
            }
        }

        while let Ok(event) = self.hotkey_events.try_recv() {
            match event {
                hotkey::Event::Unavailable(error) => self.hotkey_err = Some(error),
                hotkey::Event::Changed(result) => {
                    self.shortcut_pending = false;
                    self.shortcut_message = Some(result.map(|shortcut| {
                        self.shortcut_input = shortcut.to_string();
                        self.shortcut = shortcut;
                        self.hotkey_err = None;
                        format!("Shortcut saved as {}.", self.shortcut)
                    }));
                }
                hotkey::Event::Pressed(target) if self.ctx.is_some() => {
                    if self.popup.is_some() {
                        self.popup = None;
                        egui_ctx.send_viewport_cmd_to(
                            egui::ViewportId::from_hash_of("quick-paste"),
                            egui::ViewportCommand::Close,
                        );
                    } else {
                        self.open_popup(target);
                        self.draw_popup(egui_ctx);
                        self.popup_drawn_in_logic = true;
                        egui_ctx.send_viewport_cmd_to(
                            egui::ViewportId::from_hash_of("quick-paste"),
                            egui::ViewportCommand::Focus,
                        );
                    }
                    egui_ctx.request_repaint();
                }
                hotkey::Event::Pressed(_) => {}
            }
        }
        if self.ctx.is_some() {
            let due = self
                .last_refresh
                .is_none_or(|t| t.elapsed() >= REFRESH_EVERY);
            if due {
                self.last_refresh = Some(Instant::now());
                if let Some(daemon) = &self.ctx {
                    let offer = daemon
                        .clipboard_offer
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|offer| offer.awaits_decision())
                        .map(|offer| offer.id.clone());
                    if offer.is_some() && offer != self.shown_clipboard_offer {
                        self.popup = None;
                        self.show_window(egui_ctx);
                    }
                    self.shown_clipboard_offer = offer;
                }
                if let Ok(p) = peers_list() {
                    self.peers = p;
                    let paused = self
                        .ctx
                        .as_ref()
                        .is_some_and(|c| c.paused.load(Ordering::Relaxed));
                    if let Some(tray) = &mut self.tray {
                        tray.set_paused(paused);
                        tray.set_peers(&self.peers);
                    }
                }
                if focus_poll() {
                    self.popup = None;
                    self.show_window(egui_ctx);
                }
                if let Some(seq) = inbox_seq() {
                    if seq != self.inbox_seq {
                        self.inbox_seq = seq;
                        if let Ok(InboxView { from, text }) = inbox_get() {
                            let chars = text.chars().count();
                            self.set_ok(format!(
                                "New clipboard from {from} ({chars} chars) — press Paste last received."
                            ));
                            notify(&format!("New clipboard from {from} ({chars} chars)"));
                        }
                    }
                }
                if let Some(n) = file_notice() {
                    if n.seq > self.file_seq {
                        self.file_seq = n.seq;
                        let msg = format!("File from {}: {} saved to {}", n.from, n.name, n.path);
                        self.set_ok(msg.clone());
                        notify(&msg);
                    }
                }
                let results = std::mem::take(&mut *self.task_results.lock().unwrap());
                for task in results {
                    if task.show_window && task.result.is_err() {
                        self.show_window(egui_ctx);
                    }
                    match task.result {
                        Ok(msg) => self.set_ok(msg),
                        Err(e) => self.set_err(e),
                    }
                }
            }
            let actions = match &mut self.tray {
                Some(tray) => tray.poll(),
                None => Vec::new(),
            };
            for a in actions {
                self.handle(a, egui_ctx);
            }
        }
        if let Some(daemon) = &self.ctx {
            if let Some(message) = self.screen.tick(egui_ctx, daemon) {
                self.set_ok(message);
            }
            self.screen.update_indicator(egui_ctx);
            if let Some(tray) = &mut self.tray {
                tray.set_screen_active(self.screen.active());
            }
        }
        self.install_update_if_idle(egui_ctx);
        egui_ctx.request_repaint_after(REFRESH_EVERY);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let egui_ctx = ui.ctx().clone();
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.ctx.is_none() {
                        self.name_screen(ui);
                    } else {
                        self.main_screen(ui, &egui_ctx);
                    }
                });
        });
        let modal_open = self
            .ctx
            .as_ref()
            .is_some_and(|daemon| self.screen.draw(&egui_ctx, daemon))
            || self.draw_clipboard_offer(&egui_ctx)
            || self.draw_approval_request(&egui_ctx)
            || self.draw_key_removal(&egui_ctx);
        if !modal_open && self.popup.is_some() && !self.popup_drawn_in_logic {
            self.draw_popup(&egui_ctx);
        }
        self.popup_drawn_in_logic = false;
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(c) = &self.ctx {
            c.gui_attached
                .store(false, std::sync::atomic::Ordering::Relaxed);
            c.cancel_clipboard_offer();
            c.consent.cancel_all();
            c.screen.stop();
        }
    }
}

// Opens the desktop's own file picker. On Linux rfd's xdg-portal backend
// (hand-written libdbus FFI) crashed the whole app, so call zenity/kdialog.
fn pick_file() -> Result<Option<std::path::PathBuf>, String> {
    #[cfg(target_os = "linux")]
    {
        for (cmd, args) in [
            ("zenity", &["--file-selection"][..]),
            ("kdialog", &["--getopenfilename"][..]),
        ] {
            match std::process::Command::new(cmd)
                .args(args)
                .stderr(std::process::Stdio::null())
                .output()
            {
                Ok(o) if o.status.success() => {
                    let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
                    return Ok(if p.is_empty() { None } else { Some(p.into()) });
                }
                Ok(_) => return Ok(None), // cancelled
                Err(_) => continue,       // not installed
            }
        }
        Err("no file picker found — install zenity or kdialog, or run `copypaste sendfile <peer> <file>`".into())
    }
    #[cfg(windows)]
    {
        Ok(rfd::FileDialog::new().pick_file())
    }
}

// Desktop notification for a newly received clipboard while the window is hidden.
#[cfg(target_os = "linux")]
fn notify(msg: &str) {
    let msg = msg.to_string();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("notify-send")
            .arg("copypaste")
            .arg(msg)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

#[cfg(windows)]
fn notify(_msg: &str) {}

// ---- visual helpers ----

fn card() -> egui::Frame {
    egui::Frame::default()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(Margin::same(12))
}

pub(crate) fn confirmation_modal(id: egui::Id) -> egui::Modal {
    egui::Modal::new(id)
        .backdrop_color(Color32::from_black_alpha(165))
        .frame(
            card()
                .corner_radius(16)
                .inner_margin(Margin::same(20))
                .shadow(egui::Shadow {
                    offset: [0, 10],
                    blur: 24,
                    spread: 0,
                    color: Color32::from_black_alpha(140),
                }),
        )
}

pub(crate) fn confirm(
    ctx: &egui::Context,
    id: egui::Id,
    title: &str,
    peer: Option<(&str, &str)>,
    message: &str,
    actions: (&str, &str),
) -> Option<bool> {
    let modal = confirmation_modal(id).show(ctx, |ui| {
        ui.set_width((ctx.content_rect().width() - 64.0).clamp(0.0, 360.0));
        ui.label(RichText::new(title).size(21.0).strong());
        ui.add_space(4.0);
        if let Some((name, detail)) = peer {
            card().fill(CARD_HI).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    avatar(ui, name, 34.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(name).size(14.0).strong());
                        ui.label(RichText::new(detail).size(12.0).color(MUTED));
                    });
                });
            });
        }
        ui.label(RichText::new(message).size(14.0).color(MUTED));
        confirmation_buttons(ui, actions, true)
    });
    modal.inner.or_else(|| modal.should_close().then_some(false))
}

pub(crate) fn confirmation_buttons(
    ui: &mut egui::Ui,
    (cancel, accept): (&str, &str),
    can_accept: bool,
) -> Option<bool> {
    ui.add_space(4.0);
    ui.separator();
    ui.add_space(4.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let accepted = ui
            .add_enabled_ui(can_accept, |ui| primary_button(ui, accept).clicked())
            .inner;
        let cancelled = secondary_button(ui, cancel).clicked();
        if accepted || cancelled {
            Some(accepted)
        } else {
            None
        }
    })
    .inner
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        w.inactive.bg_fill = ACCENT;
        w.inactive.weak_bg_fill = ACCENT;
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0, ON_ACCENT);
        w.hovered.bg_fill = ACCENT_LIGHT;
        w.hovered.weak_bg_fill = ACCENT_LIGHT;
        w.hovered.bg_stroke = Stroke::NONE;
        w.hovered.fg_stroke = Stroke::new(1.0, ON_ACCENT);
        w.active.bg_fill = ACCENT_DARK;
        w.active.weak_bg_fill = ACCENT_DARK;
        w.active.bg_stroke = Stroke::NONE;
        w.active.fg_stroke = Stroke::new(1.0, ON_ACCENT);
        w.open = w.active;
        ui.add(
            egui::Button::new(
                RichText::new(text)
                    .size(13.5)
                    .strong()
                    .color(ON_ACCENT),
            )
            .min_size(Vec2::new(0.0, 34.0)),
        )
    })
    .inner
}

fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(13.0).color(TEXT))
            .min_size(Vec2::new(0.0, 34.0)),
    )
}

fn ghost_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        w.inactive.bg_fill = Color32::TRANSPARENT;
        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
        w.inactive.bg_stroke = Stroke::NONE;
        w.hovered.bg_fill = CARD_HI;
        w.hovered.weak_bg_fill = CARD_HI;
        w.hovered.bg_stroke = Stroke::NONE;
        w.active.bg_fill = CARD_HI;
        w.active.weak_bg_fill = CARD_HI;
        ui.add(egui::Button::new(
            RichText::new(text).size(12.5).color(MUTED),
        ))
    })
    .inner
}

fn chip_frame<R>(
    ui: &mut egui::Ui,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    egui::Frame::default()
        .fill(CARD_HI)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(18)
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, add)
}

fn chip(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::default()
        .fill(bg)
        .corner_radius(20)
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).color(fg));
        });
}

fn menu_row(
    ui: &mut egui::Ui,
    id: egui::Id,
    avatar_name: &str,
    title: &str,
    sub: &str,
    selected: bool,
) -> egui::Response {
    let resp = egui::Frame::default()
        .fill(if selected { CARD_HI } else { CARD })
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(8, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                avatar(ui, avatar_name, 28.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(RichText::new(title).size(13.0).strong());
                    ui.label(RichText::new(sub).size(10.5).color(MUTED));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    chip(ui, "Paste", ON_ACCENT, ACCENT);
                });
            });
        });
    let click = ui
        .interact(resp.response.rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if selected || click.hovered() {
        ui.painter().rect_stroke(
            resp.response.rect,
            CornerRadius::same(10),
            Stroke::new(1.0, ACCENT),
            StrokeKind::Inside,
        );
    }
    click
}

fn warn_banner(ui: &mut egui::Ui, text: &str) {
    egui::Frame::default()
        .fill(Color32::from_rgb(44, 36, 16))
        .stroke(Stroke::new(1.0, WARN.gamma_multiply(0.5)))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, WARN);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new(text).size(13.0).color(TEXT));
            });
        });
}

fn status_banner(ui: &mut egui::Ui, text: &str, err: bool) {
    let (edge, tint) = if err {
        (ERR, Color32::from_rgb(42, 22, 24))
    } else {
        (OK, Color32::from_rgb(16, 38, 32))
    };
    egui::Frame::default()
        .fill(tint)
        .stroke(Stroke::new(1.0, edge.gamma_multiply(0.5)))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 4.0, edge);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(RichText::new(text).size(13.0).color(TEXT));
            });
        });
}

fn empty_state(ui: &mut egui::Ui) {
    egui::Frame::default()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(Margin::same(22))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No one else online yet").size(15.0).strong());
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "Open copypaste on your teammates' computers on the same network.\nThey show up here automatically within a few seconds.",
                    )
                    .size(12.0)
                    .color(MUTED),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("LAN discovery on UDP 45678")
                        .size(11.0)
                        .color(MUTED),
                );
            });
        });
}

fn avatar(ui: &mut egui::Ui, name: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let palette = [
        Color32::from_rgb(45, 212, 191),
        Color32::from_rgb(96, 165, 250),
        Color32::from_rgb(167, 139, 250),
        Color32::from_rgb(251, 146, 60),
        Color32::from_rgb(244, 114, 182),
        Color32::from_rgb(163, 230, 53),
    ];
    let mut h: u64 = 5381;
    for b in name.bytes() {
        h = h.wrapping_mul(33).wrapping_add(b as u64);
    }
    let color = palette[(h % palette.len() as u64) as usize];
    let letter = name
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('?')
        .to_uppercase()
        .next()
        .unwrap_or('?');
    let p = ui.painter();
    p.circle_filled(rect.center(), size / 2.0, CARD_HI);
    p.circle_stroke(rect.center(), size / 2.0 - 0.75, Stroke::new(1.5, color));
    p.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        letter,
        egui::FontId::proportional(size * 0.44),
        color,
    );
}

fn logo(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(9), ACCENT);
    let o = rect.min;
    let s = rect.width();
    let sheet1 = egui::Rect::from_min_size(o + Vec2::new(s * 0.17, s * 0.22), Vec2::new(s * 0.38, s * 0.48));
    let sheet2 = egui::Rect::from_min_size(o + Vec2::new(s * 0.42, s * 0.32), Vec2::new(s * 0.38, s * 0.48));
    let pen = Stroke::new((s * 0.045).max(1.5), ON_ACCENT);
    p.rect_stroke(sheet1, CornerRadius::same(3), pen, StrokeKind::Middle);
    p.rect_filled(sheet2, CornerRadius::same(3), ACCENT);
    p.rect_stroke(sheet2, CornerRadius::same(3), pen, StrokeKind::Middle);
}

// 64x64 app icon: teal rounded square with the two-sheets mark.
fn app_icon() -> egui::IconData {
    const S: u32 = 64;
    let bg = [45u8, 212, 191, 255];
    let white = [255u8, 255, 255, 255];
    let mut rgba = vec![0u8; (S * S * 4) as usize];
    {
        let mut put = |x: u32, y: u32, c: [u8; 4]| {
            let i = ((y * S + x) * 4) as usize;
            rgba[i..i + 4].copy_from_slice(&c);
        };
        let half = S as f32 / 2.0 - 2.0;
        let rad = 15.0_f32;
        for y in 0..S {
            for x in 0..S {
                let dx = (x as f32 + 0.5 - S as f32 / 2.0).abs() - (half - rad);
                let dy = (y as f32 + 0.5 - S as f32 / 2.0).abs() - (half - rad);
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad;
                if dist <= 0.0 {
                    put(x, y, bg);
                }
            }
        }
        for y in 16..=43 {
            for x in 13..=36 {
                if x <= 16 || x >= 33 || y <= 19 || y >= 40 {
                    put(x, y, white);
                }
            }
        }
        for y in 25..=52 {
            for x in 27..=50 {
                if x <= 30 || x >= 47 || y <= 28 || y >= 49 {
                    put(x, y, white);
                } else {
                    put(x, y, bg);
                }
            }
        }
    }
    egui::IconData {
        rgba,
        width: S,
        height: S,
    }
}
