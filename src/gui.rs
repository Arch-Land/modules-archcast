//! egui front-end. It does not reimplement anything: it runs this same program as
//! `archcast connect --gui-child ...`, reads its log and `@status` lines, toggles sharing and
//! watching through its stdin, and stops it by closing its stdin.

use crate::config::{self, Settings};
use crate::link::{FLAG_SHARE, FLAG_STREAMING, FLAG_VIEW};
use eframe::egui;
use std::collections::VecDeque;
use std::env;
use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

const LOG_LINES: usize = 500;
const GREEN: egui::Color32 = egui::Color32::from_rgb(60, 180, 90);
const AMBER: egui::Color32 = egui::Color32::from_rgb(220, 170, 40);
const RED: egui::Color32 = egui::Color32::from_rgb(220, 70, 70);

pub fn run() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("archcast {}", env!("CARGO_PKG_VERSION")))
            .with_app_id("archcast")
            .with_inner_size([640.0, 760.0])
            .with_min_inner_size([500.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("archcast", options, Box::new(|_cc| Ok(Box::new(App::load())))).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------------------------
// The child session
// ---------------------------------------------------------------------------------------------

/// What the child reported through its `@what value` lines.
#[derive(Clone, Default)]
struct Live {
    link: String,
    remote: String,
    peer: u8,
    share: String,
    view: String,
    encoder: String,
    progress: String,
    view_closed: bool,
    update: String,
    rtt: String,
    source: String,
    chat: ChatQueue,
}

/// `@chat` lines not yet shown. Cloning `Live` (for the status view) leaves them behind.
#[derive(Default)]
struct ChatQueue(Vec<zeroize::Zeroizing<String>>);

impl Clone for ChatQueue {
    fn clone(&self) -> Self {
        ChatQueue(Vec::new())
    }
}

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    live: Arc<Mutex<Live>>,
    stopping: bool,
    ended: Option<bool>,
}

impl Session {
    fn start(args: Vec<String>, key: &str, log: Arc<Mutex<VecDeque<String>>>, ctx: egui::Context) -> io::Result<Self> {
        let mut child = crate::hidden_cmd(env::current_exe()?)
            .args(&args)
            .env("ARCHCAST_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let live = Arc::new(Mutex::new(Live { link: "starting".into(), ..Live::default() }));
        let out: Box<dyn Read + Send> = Box::new(child.stdout.take().expect("piped"));
        let err: Box<dyn Read + Send> = Box::new(child.stderr.take().expect("piped"));
        for stream in [out, err] {
            let (live, log, ctx) = (live.clone(), log.clone(), ctx.clone());
            thread::spawn(move || pump_lines(stream, live, log, ctx));
        }
        Ok(Self { stdin: child.stdin.take(), child, live, stopping: false, ended: None })
    }

    fn send(&mut self, line: &str) {
        if let Some(s) = self.stdin.as_mut() {
            let _ = writeln!(s, "{line}");
        }
    }

    fn stop(&mut self) {
        self.stdin = None; // closing stdin = graceful stop in the child
        self.stopping = true;
    }

    /// None while running; Some(ok) once ended.
    fn poll(&mut self) -> Option<bool> {
        if self.ended.is_none()
            && let Ok(Some(st)) = self.child.try_wait() {
                self.ended = Some(st.success() || self.stopping);
            }
        self.ended
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stdin = None;
    }
}

/// Splits child output on \n and \r (ffmpeg progress uses \r); status lines update `live`,
/// progress lines are shown separately, the rest goes to the log.
fn pump_lines(mut r: Box<dyn Read + Send>, live: Arc<Mutex<Live>>, log: Arc<Mutex<VecDeque<String>>>, ctx: egui::Context) {
    let mut buf = [0u8; 4096];
    let mut line = Vec::new();
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b != b'\n' && b != b'\r' {
                line.push(b);
                continue;
            }
            let text = zeroize::Zeroizing::new(String::from_utf8_lossy(&line).trim().to_string());
            line.zeroize(); // chat lines can carry secrets
            if text.is_empty() {
                continue;
            }
            if let Some(ev) = text.strip_prefix('@') {
                let (what, value) = ev.split_once(' ').unwrap_or((ev, ""));
                let mut l = live.lock().unwrap();
                match what {
                    "link" => {
                        let (state, addr) = value.split_once(' ').unwrap_or((value, ""));
                        l.link = state.into();
                        l.remote = addr.into();
                    }
                    "peer" => l.peer = value.parse().unwrap_or(0),
                    "share" => l.share = value.into(),
                    "view" => {
                        l.view = value.into();
                        if value == "closed" {
                            l.view_closed = true;
                        }
                    }
                    "encoder" => l.encoder = value.into(),
                    "update" => l.update = value.into(),
                    "rtt" => l.rtt = value.into(),
                    "source" => l.source = value.into(),
                    "chat" if l.chat.0.len() < 1000 => l.chat.0.push(zeroize::Zeroizing::new(value.into())),
                    _ => {}
                }
                continue;
            }
            if text.starts_with("frame=") || text.starts_with("size=") {
                live.lock().unwrap().progress = text.to_string();
                continue;
            }
            let mut l = log.lock().unwrap();
            l.push_back(text.to_string());
            while l.len() > LOG_LINES {
                l.pop_front();
            }
        }
        ctx.request_repaint();
    }
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------------------------

struct App {
    s: Settings,
    saved: Settings,
    show_key: bool,
    key_copied: bool,
    confirm_key_replace: bool,
    advanced_view: bool,
    session: Option<Session>,
    doctor: Option<Session>,
    nat_test: Option<Session>,
    updater: Option<Session>,
    log: Arc<Mutex<VecDeque<String>>>,
    error: Option<String>,
    sources: Vec<crate::source::Choice>,
    chat: crate::chatui::ChatUi,
}

const ENCODERS: &[(&str, &str)] = if cfg!(windows) {
    &[("auto", "Automatic (GPU if available)"), ("nvenc", "NVIDIA (NVENC)"), ("qsv", "Intel (Quick Sync)"), ("amf", "AMD (AMF)"), ("cpu", "CPU (x264)")]
} else {
    &[("auto", "Automatic (GPU if available)"), ("vaapi", "Intel/AMD (VAAPI)"), ("nvenc", "NVIDIA (NVENC)"), ("cpu", "CPU (x264)")]
};

impl App {
    fn load() -> Self {
        // Portable build: unpack the embedded ffmpeg in the background right away.
        if cfg!(feature = "bundle-ffmpeg") {
            thread::spawn(|| crate::tool("ffmpeg"));
        }
        let s = Settings::load();
        Self {
            saved: s.clone(),
            s,
            show_key: false,
            key_copied: false,
            confirm_key_replace: false,
            advanced_view: false,
            session: None,
            doctor: None,
            nat_test: None,
            updater: None,
            log: Arc::new(Mutex::new(VecDeque::new())),
            error: None,
            sources: Vec::new(),
            chat: Default::default(),
        }
    }

    fn note(&self, text: impl Into<String>) {
        self.log.lock().unwrap().push_back(text.into());
    }

    fn persist(&mut self) {
        if self.s != self.saved {
            match self.s.save() {
                Ok(_) => self.saved = self.s.clone(),
                Err(e) => self.note(format!("[gui] could not save settings: {e}")),
            }
        }
    }

    fn generate_key(&mut self) {
        match config::new_key() {
            Ok(k) => {
                self.s.key = k;
                self.show_key = true;
                self.key_copied = false;
                self.confirm_key_replace = false;
                self.error = None;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn problem(&self) -> Option<String> {
        if self.s.peer.trim().is_empty() {
            return Some("Enter your friend's IP address.".into());
        }
        if let Err(e) = config::check_key(&self.s.key) {
            return Some(format!("Shared key: {e}"));
        }
        if !self.s.share && !self.s.view {
            return Some("Tick 'Share my screen' and/or 'Watch friend's screen'.".into());
        }
        None
    }

    fn running(&mut self) -> bool {
        self.session.as_mut().is_some_and(|s| s.poll().is_none())
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.persist();
        self.error = None;
        let s = &self.s;
        let mut a: Vec<String> = vec![
            "connect".into(),
            "--gui-child".into(),
            s.peer.trim().into(),
            "--port".into(), s.port.to_string(),
            "--fps".into(), s.fps.to_string(),
            "--bitrate".into(), format!("{}M", s.bitrate_mbit),
            "--max-width".into(), s.max_width.to_string(),
            "--encoder".into(), s.encoder.clone(),
            "--latency".into(), if s.latency_ms == 0 { "auto".into() } else { s.latency_ms.to_string() },
        ];
        if !s.share {
            a.push("--no-share".into());
        }
        if !s.view {
            a.push("--no-view".into());
        }
        if !s.monitor.trim().is_empty() {
            a.extend(["--monitor".into(), s.monitor.trim().into()]);
        }
        if cfg!(windows) && !s.region.trim().is_empty() {
            a.extend(["--region".into(), s.region.trim().into()]);
        }
        if s.test_source {
            a.push("--test-source".into());
        }
        if !s.audio {
            a.push("--no-audio".into());
        }
        if s.upnp {
            a.push("--upnp".into());
        }
        match Session::start(a, s.key.trim(), self.log.clone(), ctx.clone()) {
            Ok(j) => self.session = Some(j),
            Err(e) => self.error = Some(format!("could not start: {e}")),
        }
    }

    fn connection_ui(&mut self, ui: &mut egui::Ui, busy: bool) {
        ui.group(|ui| {
            ui.heading("Connect with a friend");
            ui.label("Enter your friend's address and use the same shared key on both computers.");
            ui.add_space(8.0);
            ui.add_enabled_ui(!busy, |ui| {
                ui.label("Friend's IP address");
                ui.add(
                    egui::TextEdit::singleline(&mut self.s.peer)
                        .hint_text("Public, local network, or Tailscale IP")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(8.0);

                ui.label("Shared key");
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.s.key)
                            .password(!self.show_key)
                            .hint_text("Paste the same key used by your friend")
                            .desired_width(ui.available_width()),
                    )
                    .changed();
                if changed {
                    self.key_copied = false;
                    self.confirm_key_replace = false;
                }
                let key_is_set = config::check_key(&self.s.key).is_ok();
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.show_key, "Show");
                    let create_label = if key_is_set { "Replace key..." } else { "Create key" };
                    let create_hint = if key_is_set {
                        "Replacing this key disconnects you from anyone using the old key."
                    } else {
                        "Generate a random key to exchange privately with your friend."
                    };
                    if ui.button(create_label).on_hover_text(create_hint).clicked() {
                        if key_is_set {
                            self.confirm_key_replace = true;
                        } else {
                            self.generate_key();
                        }
                    }
                    let can_copy = config::check_key(&self.s.key).is_ok();
                    if ui.add_enabled(can_copy, egui::Button::new("Copy")).clicked() {
                        ui.ctx().copy_text(self.s.key.trim().to_string());
                        self.key_copied = true;
                    }
                });
                if self.confirm_key_replace {
                    ui.colored_label(
                        AMBER,
                        "Your friend must use the new key too. Replace the current shared key?",
                    );
                    ui.horizontal(|ui| {
                        if ui.button("Generate and replace").clicked() {
                            self.generate_key();
                        }
                        if ui.button("Keep current key").clicked() {
                            self.confirm_key_replace = false;
                        }
                    });
                }
                if self.key_copied {
                    ui.small("Key copied. Share it only through a private, encrypted channel.");
                }

                ui.add_space(8.0);
                ui.small("First time? Each person creates a key and sends it privately. Choose one key, enter it on both PCs, then compare the check codes below.");
                if let Ok(k) = config::check_key(&self.s.key) {
                    ui.horizontal(|ui| {
                        ui.strong("Check code");
                        ui.monospace(config::fingerprint(&k));
                        ui.label("Ask your friend to compare; both codes must match.");
                    });
                } else {
                    ui.small("The check code appears once you enter a valid shared key.");
                }
            });
        });
    }

    fn toggles_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let share_changed = ui
                .checkbox(&mut self.s.share, "Share my screen")
                .on_hover_text("Your screen is only captured while your friend is watching.")
                .changed();
            let view_changed = ui
                .checkbox(&mut self.s.view, "Watch friend's screen")
                .on_hover_text("Their video opens in a separate window when they share.")
                .changed();
            if let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) {
                if share_changed {
                    sess.send(if self.s.share { "share on" } else { "share off" });
                }
                if view_changed {
                    sess.send(if self.s.view { "view on" } else { "view off" });
                    sess.live.lock().unwrap().view_closed = false;
                }
            }
        });
        self.source_ui(ui);
        // takes effect at the next Connect (the sound is part of the stream's setup)
        let busy = self.running();
        ui.add_enabled(!busy, egui::Checkbox::new(&mut self.s.audio, "Share my computer's sound"))
            .on_hover_text("Send what you hear (all sound playing on this PC) with your screen")
            .on_disabled_hover_text("Disconnect to change this");
    }

    /// Picker: monitor / window / follow the mouse / follow the focus. Works while connected too.
    fn source_ui(&mut self, ui: &mut egui::Ui) {
        if self.sources.is_empty() {
            self.sources = crate::source::list();
        }
        let current = crate::source::Source::parse(&self.s.monitor).to_string();
        let label = self
            .sources
            .iter()
            .find(|c| c.spec == current)
            .map(|c| c.label.clone())
            .unwrap_or_else(|| crate::source::describe(&self.s.monitor));
        let mut picked: Option<String> = None;
        ui.horizontal(|ui| {
            ui.label("What to share:");
            egui::ComboBox::from_id_salt("source").width(330.0).selected_text(label).show_ui(ui, |ui| {
                for c in &self.sources {
                    if ui.selectable_label(c.spec == current, &c.label).clicked() {
                        picked = Some(c.spec.clone());
                    }
                }
            });
            if ui.small_button("Refresh").on_hover_text("List the monitors and open windows again").clicked() {
                self.sources = crate::source::list();
            }
        });
        if let Some(spec) = picked {
            self.s.monitor = if spec == "auto" { String::new() } else { spec.clone() };
            if let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) {
                sess.send(&format!("source {spec}"));
            }
        }
    }

    /// Asked once per connection, before anything of this screen is sent.
    fn consent_ui(&mut self, ctx: &egui::Context) {
        let asking = self
            .session
            .as_ref()
            .is_some_and(|s| s.ended.is_none() && s.live.lock().unwrap().share == "ask");
        if !asking {
            return;
        }
        let what = crate::source::describe(&self.s.monitor);
        let mut answer: Option<bool> = None;
        egui::Window::new("Share your screen?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("Your friend wants to watch your screen.");
                ui.label(format!("They will see: {what}"));
                if self.s.audio {
                    ui.label("and hear the sound playing on this computer.");
                }
                ui.add_space(6.0);
                self.source_ui(ui);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Share").clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Don't share").clicked() {
                        answer = Some(false);
                    }
                });
                ui.weak("You can stop any time by unticking 'Share my screen'.");
            });
        if let Some(yes) = answer
            && let Some(sess) = self.session.as_mut() {
                sess.send(if yes { "share allow" } else { "share deny" });
                sess.live.lock().unwrap().share = if yes { "waiting".into() } else { "off".into() };
                if !yes {
                    self.s.share = false;
                }
            }
    }

    /// The chat lives as long as the connection; it is wiped when it ends.
    fn chat_panel(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(sess) = self.session.as_mut().filter(|_| busy) else {
            self.chat.reset();
            return;
        };
        let (events, open) = {
            let mut l = sess.live.lock().unwrap();
            (std::mem::take(&mut l.chat.0), l.link == "open")
        };
        for e in events {
            self.chat.feed(&e);
        }
        egui::Panel::right("chat").resizable(true).default_size(340.0).show(ui, |ui| {
            let mut send = |line: &str| sess.send(&zeroize::Zeroizing::new(format!("chat {line}")));
            self.chat.ui(ui, open, &mut send);
        });
    }

    fn connect_button(&mut self, ui: &mut egui::Ui) {
        let running = self.running();
        let stopping = self.session.as_ref().is_some_and(|s| s.stopping && s.ended.is_none());
        ui.horizontal(|ui| {
            if stopping {
                ui.add_enabled(false, egui::Button::new("Disconnecting..."));
            } else if running {
                if ui.add(egui::Button::new("Disconnect").min_size([140.0, 30.0].into())).clicked()
                    && let Some(s) = self.session.as_mut() {
                        s.stop();
                    }
            } else {
                let problem = self.problem();
                let b = ui.add_enabled(problem.is_none(), egui::Button::new("Connect").min_size([180.0, 40.0].into()));
                if let Some(p) = problem {
                    b.on_disabled_hover_text(p.clone());
                    ui.weak(format!("To connect: {p}"));
                } else if b.clicked() {
                    let ctx = ui.ctx().clone();
                    self.connect(&ctx);
                }
            }
        });
    }

    fn status_ui(&mut self, ui: &mut egui::Ui) {
        let Some(sess) = self.session.as_mut() else {
            ui.colored_label(egui::Color32::GRAY, "Not connected yet. Select Connect when you're ready.");
            return;
        };
        let ended = sess.poll();
        let l = sess.live.lock().unwrap().clone();
        if l.view_closed && self.s.view {
            self.s.view = false; // the user closed the video window
        }
        if let Some(ok) = ended {
            if ok {
                ui.colored_label(egui::Color32::GRAY, "Disconnected.");
            } else {
                ui.colored_label(RED, "Stopped with an error. Open Advanced view to see the diagnostics log.");
            }
            return;
        }
        let (text, color) = match l.link.as_str() {
            "open" if !l.rtt.is_empty() => (format!("Connected directly to {} (encrypted), round trip {} ms", l.remote, l.rtt), GREEN),
            "open" => (format!("Connected directly to {} (encrypted)", l.remote), GREEN),
            "badkey" => ("Your friend answers, but with a DIFFERENT key: compare the check codes.".into(), RED),
            "oldversion" => ("Your friend runs an older archcast: both need the same version.".into(), RED),
            "lost" => ("Connection lost, reconnecting...".into(), AMBER),
            "left" => ("Your friend disconnected. Waiting for them...".into(), AMBER),
            _ => ("Looking for your friend... (usually 5-30 s; they must click Connect too)".into(), AMBER),
        };
        egui::Grid::new("status").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            ui.label("Connection");
            ui.colored_label(color, text);
            ui.end_row();
            if l.link == "open" {
                ui.label("Friend");
                let mut v = Vec::new();
                if l.peer & FLAG_STREAMING != 0 {
                    v.push("is sharing their screen");
                } else if l.peer & FLAG_SHARE != 0 {
                    v.push("will share when you watch");
                }
                if l.peer & FLAG_VIEW != 0 {
                    v.push("wants to watch yours");
                }
                ui.label(if v.is_empty() { "connected, not sharing or watching".into() } else { v.join(", ") });
                ui.end_row();
            }
            ui.label("Your screen");
            ui.label(match l.share.as_str() {
                "streaming" if !l.source.is_empty() => format!("sent to your friend: {} ({})", l.source, l.encoder),
                "streaming" => format!("sent to your friend ({})", l.encoder),
                "ask" => "your friend wants to watch: answer the question".into(),
                "waiting" => "will be sent when your friend watches".into(),
                "error" => "cannot capture what you picked (see Advanced view): pick something else".into(),
                _ => "not shared".into(),
            });
            ui.end_row();
            ui.label("Friend's screen");
            ui.label(match l.view.as_str() {
                "playing" => "open in its own window",
                "waiting" => "opens when your friend shares",
                "closed" => "window closed (tick 'Watch' to reopen)",
                "error" => "could not open the player (open Advanced view for details)",
                _ => "not watching",
            });
            ui.end_row();
        });
        if !l.progress.is_empty() {
            ui.small(l.progress);
        }
    }

    fn update_ui(&mut self, ui: &mut egui::Ui) {
        let running = self.updater.as_mut().is_some_and(|u| u.poll().is_none());
        let state = self.updater.as_ref().map(|u| u.live.lock().unwrap().update.clone()).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.weak(format!("archcast {}", env!("CARGO_PKG_VERSION")));
            if running {
                ui.add_enabled(false, egui::Button::new("Checking..."));
            } else if ui.button("Check for updates")
                .on_hover_text("Asks GitHub for the newest release; it is installed only if it carries the archcast release signature")
                .clicked()
            {
                self.start_updater(ui.ctx(), false);
            }
            let (word, rest) = state.split_once(' ').unwrap_or((state.as_str(), ""));
            match word {
                "uptodate" => {
                    ui.colored_label(GREEN, "up to date");
                }
                "available" if !running => {
                    ui.label(format!("version {rest} is available"));
                    if ui.button("Install update").clicked() {
                        self.start_updater(ui.ctx(), true);
                    }
                }
                "installer" => {
                    // the MSI replaces this exe: get out of its way
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                "done" => {
                    ui.colored_label(GREEN, "updated: close archcast and start it again");
                }
                "manual" => {
                    ui.label("downloaded and verified: open Advanced view for the install command");
                }
                "error" => {
                    ui.colored_label(RED, rest.to_string());
                }
                _ => {}
            }
        });
    }

    fn start_updater(&mut self, ctx: &egui::Context, install: bool) {
        let mut a = vec!["update".to_string(), "--gui-child".into()];
        if !install {
            a.push("--check".into());
        }
        match Session::start(a, "", self.log.clone(), ctx.clone()) {
            Ok(s) => self.updater = Some(s),
            Err(e) => self.error = Some(format!("could not start the updater: {e}")),
        }
    }

    fn advanced_ui(&mut self, ui: &mut egui::Ui, busy: bool) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.heading("Advanced settings");
            ui.label("Defaults work well for most people. Change these only if you need to.");
            ui.add_enabled_ui(!busy, |ui| {
                egui::Grid::new("adv").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Video encoder");
                    let cur = ENCODERS.iter().find(|(k, _)| *k == self.s.encoder).map(|(_, v)| *v).unwrap_or("Automatic");
                    egui::ComboBox::from_id_salt("encoder").selected_text(cur).show_ui(ui, |ui| {
                        for (k, v) in ENCODERS {
                            ui.selectable_value(&mut self.s.encoder, k.to_string(), *v);
                        }
                    });
                    ui.end_row();
                    ui.label("Frames per second");
                    ui.add(egui::DragValue::new(&mut self.s.fps).range(5..=60));
                    ui.end_row();
                    ui.label("Max bitrate");
                    ui.add(egui::DragValue::new(&mut self.s.bitrate_mbit).range(1..=50).suffix(" Mbit/s"))
                        .on_hover_text("Your upload must handle this (4 Mbit/s is fine for most connections)");
                    ui.end_row();
                    ui.label("Max width");
                    ui.add(egui::DragValue::new(&mut self.s.max_width).range(640..=3840).suffix(" px"));
                    ui.end_row();
                    if cfg!(windows) {
                        ui.label("Region");
                        ui.add(egui::TextEdit::singleline(&mut self.s.region).hint_text("optional: 1920x1080+0+0").desired_width(200.0));
                        ui.end_row();
                    }
                    ui.label("Video buffer");
                    ui.horizontal(|ui| {
                        let mut auto = self.s.latency_ms == 0;
                        if ui.checkbox(&mut auto, "automatic")
                            .on_hover_text("About 4x the measured round trip to your friend (min 80 ms): as little delay as the connection allows")
                            .changed()
                        {
                            self.s.latency_ms = if auto { 0 } else { 300 };
                        }
                        if !auto {
                            ui.add(egui::DragValue::new(&mut self.s.latency_ms).range(40..=3000).suffix(" ms"))
                                .on_hover_text("Higher = smoother on bad connections, more delay");
                        }
                    });
                    ui.end_row();
                    ui.label("UDP port");
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(&mut self.s.port).range(1024..=65000));
                        ui.weak(format!("uses {}-{}; same on both PCs", self.s.port, self.s.port + 7));
                    });
                    ui.end_row();
                });
                ui.checkbox(&mut self.s.upnp, "Open the ports on my router automatically (UPnP)").on_hover_text(
                    "Only if connecting fails. While connected, asks your router to forward the UDP ports \
                     above to this PC, so your friend can reach you even when their router is strict. Removed \
                     when you disconnect. Does not help if your internet provider puts its own NAT in front of \
                     your router: use 'Test my connection' to find out.",
                );
                ui.checkbox(&mut self.s.test_source, "Send a test pattern instead of my screen");
            });
        });
    }
}

fn clock() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    format!("{:02}:{:02}:{:02}", (t / 3600) % 24, (t / 60) % 60, t % 60)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.ctx().request_repaint_after(Duration::from_millis(500));
        let busy = self.running();

        if self.advanced_view {
            egui::Panel::bottom("log").resizable(true).default_size(190.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("Diagnostics log");
                    if ui.small_button("Clear").clicked() {
                        self.log.lock().unwrap().clear();
                    }
                    if ui.small_button("Copy").clicked() {
                        let all: Vec<String> = self.log.lock().unwrap().iter().cloned().collect();
                        ui.ctx().copy_text(all.join("\n"));
                    }
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    for l in self.log.lock().unwrap().iter() {
                        ui.monospace(l);
                    }
                });
            });
        }

        let ctx = ui.ctx().clone();
        self.consent_ui(&ctx);
        self.chat_panel(ui, busy);
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.heading("archcast");
                        ui.weak("Private screen sharing between two computers");
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let text = if self.advanced_view { "Simple view" } else { "Advanced view" };
                        if ui.selectable_label(self.advanced_view, text).clicked() {
                            self.advanced_view = !self.advanced_view;
                        }
                    });
                });
                ui.separator();
                self.connection_ui(ui, busy);
                ui.add_space(4.0);
                ui.group(|ui| {
                    ui.strong("When connected");
                    ui.label("Choose what you and your friend want to do.");
                    self.toggles_ui(ui);
                });
                ui.add_space(4.0);
                self.connect_button(ui);
                ui.separator();
                self.status_ui(ui);
                if self.advanced_view {
                    ui.separator();
                    self.advanced_ui(ui, busy);
                    ui.separator();
                    ui.horizontal(|ui| {
                        let doctor_running = self.doctor.as_mut().is_some_and(|j| j.poll().is_none());
                        if ui.add_enabled(!doctor_running, egui::Button::new("Check setup"))
                            .on_hover_text("Checks ffmpeg, screen capture, and available video encoders")
                            .clicked()
                        {
                            let ctx = ui.ctx().clone();
                            self.doctor = Session::start(vec!["doctor".into()], "", self.log.clone(), ctx).ok();
                        }
                        ui.weak("Clock (UTC):");
                        ui.monospace(clock());
                        ui.weak("Your clocks should be within about 2 seconds.");
                    });
                }
                self.update_ui(ui);
                ui.horizontal(|ui| {
                    let doctor_running = self.doctor.as_mut().is_some_and(|j| j.poll().is_none());
                    if ui.add_enabled(!doctor_running, egui::Button::new("Check this PC"))
                        .on_hover_text("Checks ffmpeg, screen capture and which GPU encoders work")
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        self.doctor = Session::start(vec!["doctor".into()], "", self.log.clone(), ctx).ok();
                    }
                    let nat_running = self.nat_test.as_mut().is_some_and(|j| j.poll().is_none());
                    if ui.add_enabled(!nat_running, egui::Button::new("Test my connection"))
                        .on_hover_text(
                            "Finds out whether your router allows a direct connection (asks public STUN \
                             servers which address they see; they only learn your public IP)",
                        )
                        .clicked()
                    {
                        let ctx = ui.ctx().clone();
                        let args = vec!["nat-test".into(), "--port".into(), self.s.port.to_string()];
                        self.nat_test = Session::start(args, "", self.log.clone(), ctx).ok();
                    }
                    ui.weak("World clock (UTC, not your local time):");
                    ui.monospace(clock()).on_hover_text(
                        "The same on every PC whatever its time zone. Your friend's window must show the same \
                         time, within about 2 seconds; if not, turn on automatic time sync.",
                    );
                });
                ui.horizontal(|ui| {
                    ui.hyperlink_to("Find my public IP", "https://ifconfig.me");
                    if cfg!(windows) && !crate::ffmpeg_shipped() && ui.button("Install ffmpeg (winget)").clicked() {
                        let r = Command::new("cmd")
                            .args(["/C", "start", "winget", "install", "-e", "--id", "Gyan.FFmpeg",
                                   "--accept-source-agreements", "--accept-package-agreements"])
                            .spawn();
                        self.note(match r {
                            Ok(_) => "[gui] winget opened in a new window; click 'Check this PC' when it finishes".to_string(),
                            Err(e) => format!("[gui] could not start winget: {e}"),
                        });
                    }
                });
                if let Some(e) = self.error.clone() {
                    ui.colored_label(RED, e);
                }
            });
        });
        if !busy {
            self.persist();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist();
        if let Some(s) = self.session.as_mut() {
            s.stop();
        }
    }
}
