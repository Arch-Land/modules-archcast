//! The window. It does not reimplement anything: it runs this same program as
//! `archcast connect --gui-child ...`, reads its `@status` lines and log, sends it commands
//! through its stdin, and stops it by closing its stdin.
//!
//! Pages: Home (connect and status), Chat, Settings, Logs, Tools, About.
//! Privacy: the log lives only in encrypted memory (`seclog`) and is wiped when a connection
//! ends and when the window closes; the chat is wiped with the connection.

use crate::chatui::ChatUi;
use crate::config::{self, Settings};
use crate::link::{FLAG_SHARE, FLAG_STREAMING, FLAG_VIEW};
use crate::perf;
use crate::seclog::{Level, SecLog};
use crate::tailscale;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke};
use std::env;
use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::{Zeroize, Zeroizing};

const ACCENT: Color32 = Color32::from_rgb(61, 184, 168);
const GREEN: Color32 = Color32::from_rgb(70, 190, 110);
const AMBER: Color32 = Color32::from_rgb(230, 170, 50);
const RED: Color32 = Color32::from_rgb(230, 80, 80);
const MUTED: Color32 = Color32::from_rgb(140, 146, 156);

pub fn run() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("archcast")
            .with_app_id("archcast")
            .with_inner_size([1000.0, 720.0])
            .with_min_inner_size([780.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native("archcast", options, Box::new(|_cc| Ok(Box::new(App::load())))).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------------------------
// The background process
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
    /// My clock vs trusted time: "offset_ms uncertainty_ms" or "unknown".
    clock: String,
    /// Friend's clock vs mine: "offset_ms rtt_ms".
    peerclock: String,
    /// Friend's hardware summary (hex of perf::Caps text).
    peerinfo: String,
    /// Last speed test: "asked got loss" or "error ...".
    speed: String,
    /// `archcast check` progress lines ("profile KEY ENC DEC LABEL", "caps HEX", ...).
    perf: Vec<String>,
    /// How many `perf` lines arrived in total (for the progress display).
    perf_done: usize,
    /// Tailnet key handover: "waiting IP", "code CODE IP NAME", "saved CODE", "cancelled", "error ...".
    tailkey: String,
    /// Voice chat: "on|off MUTED HEARING" or "error ...".
    voice: String,
    chat: ChatQueue,
}

/// `@chat` lines not yet shown. Cloning `Live` (for the status view) leaves them behind.
#[derive(Default)]
struct ChatQueue(Vec<Zeroizing<String>>);

impl Clone for ChatQueue {
    fn clone(&self) -> Self {
        ChatQueue(Vec::new())
    }
}

type Log = Arc<Mutex<SecLog>>;

struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    live: Arc<Mutex<Live>>,
    stopping: bool,
    ended: Option<bool>,
}

impl Session {
    fn start(args: Vec<String>, key: &str, log: Log, ctx: egui::Context) -> io::Result<Self> {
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
            && let Ok(Some(st)) = self.child.try_wait()
        {
            self.ended = Some(st.success() || self.stopping);
        }
        self.ended
    }

    fn running(&mut self) -> bool {
        self.poll().is_none()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stdin = None;
    }
}

/// Splits child output on \n and \r (ffmpeg progress uses \r); status lines update `live`,
/// progress lines are shown separately, the rest goes to the encrypted log.
fn pump_lines(mut r: Box<dyn Read + Send>, live: Arc<Mutex<Live>>, log: Log, ctx: egui::Context) {
    let mut buf = Zeroizing::new([0u8; 4096]);
    let mut line = Vec::new();
    loop {
        let n = match r.read(&mut buf[..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &b in &buf[..n] {
            if b != b'\n' && b != b'\r' {
                line.push(b);
                continue;
            }
            let text = Zeroizing::new(String::from_utf8_lossy(&line).trim().to_string());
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
                    "clock" => l.clock = value.into(),
                    "peerclock" => l.peerclock = value.into(),
                    "peerinfo" if value.len() <= 4096 => l.peerinfo = value.into(),
                    "speed" => l.speed = value.into(),
                    "tailkey" => l.tailkey = value.into(),
                    "voice" => l.voice = value.into(),
                    "perf" if l.perf.len() < 100 => {
                        l.perf.push(value.into());
                        l.perf_done += 1;
                    }
                    "chat" if l.chat.0.len() < 1000 => l.chat.0.push(Zeroizing::new(value.into())),
                    _ => {}
                }
                continue;
            }
            if text.starts_with("frame=") || text.starts_with("size=") {
                live.lock().unwrap().progress = text.to_string();
                continue;
            }
            log.lock().unwrap().push(&text);
        }
        ctx.request_repaint();
    }
    line.zeroize();
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------------------------
// Tailscale (checked in the background)
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Ts {
    status: Option<tailscale::Status>,
    checked: Option<Instant>,
    busy: bool,
    message: String,
}

type TsState = Arc<Mutex<Ts>>;

fn ts_refresh(ts: &TsState, ctx: &egui::Context) {
    {
        let mut t = ts.lock().unwrap();
        if t.busy {
            return;
        }
        t.busy = true;
    }
    let (ts, ctx) = (ts.clone(), ctx.clone());
    thread::spawn(move || {
        let s = tailscale::status();
        let mut t = ts.lock().unwrap();
        t.status = Some(s);
        t.checked = Some(Instant::now());
        t.busy = false;
        ctx.request_repaint();
    });
}

fn ts_action(ts: &TsState, ctx: &egui::Context, install: bool) {
    {
        let mut t = ts.lock().unwrap();
        if t.busy {
            return;
        }
        t.busy = true;
        t.message = if install { "Setting up Tailscale…".into() } else { "Opening the Tailscale login…".into() };
    }
    let (ts, ctx) = (ts.clone(), ctx.clone());
    thread::spawn(move || {
        let r = if install { tailscale::install().and_then(|m| tailscale::login().map(|l| format!("{m}; {l}"))) } else { tailscale::login() };
        let s = tailscale::status();
        let mut t = ts.lock().unwrap();
        t.message = match r {
            Ok(m) => format!("Done: {m}."),
            Err(e) => format!("Problem: {e}"),
        };
        t.status = Some(s);
        t.checked = Some(Instant::now());
        t.busy = false;
        ctx.request_repaint();
    });
}

// ---------------------------------------------------------------------------------------------
// Look
// ---------------------------------------------------------------------------------------------

fn apply_theme(ctx: &egui::Context, theme: &str, scale: u32) {
    let dark = match theme {
        "light" => false,
        "system" => ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark),
        _ => true,
    };
    let mut v = if dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    if dark {
        v.panel_fill = Color32::from_rgb(20, 23, 28);
        v.window_fill = Color32::from_rgb(26, 30, 36);
        v.extreme_bg_color = Color32::from_rgb(13, 15, 19);
        v.faint_bg_color = Color32::from_rgb(30, 34, 41);
    } else {
        v.panel_fill = Color32::from_rgb(244, 246, 248);
        v.window_fill = Color32::WHITE;
        v.faint_bg_color = Color32::from_rgb(235, 238, 242);
    }
    v.selection.bg_fill = ACCENT.gamma_multiply(if dark { 0.55 } else { 0.35 });
    v.hyperlink_color = ACCENT;
    v.window_corner_radius = CornerRadius::same(12);
    for w in [&mut v.widgets.noninteractive, &mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
        w.corner_radius = CornerRadius::same(7);
    }
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.gamma_multiply(0.8));
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 7.0);
        s.spacing.button_padding = egui::vec2(12.0, 5.0);
        s.spacing.interact_size.y = 26.0;
    });
    ctx.set_zoom_factor(scale as f32 / 100.0);
}

/// A rounded section with a title.
fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !title.is_empty() {
                ui.label(RichText::new(title).size(15.0).strong());
                ui.add_space(4.0);
            }
            add(ui)
        })
        .inner
}

/// A small coloured badge.
fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.6)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(12.5));
        });
}

fn big_button(ui: &mut egui::Ui, text: &str, fill: Color32, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(16.0).strong().color(Color32::WHITE))
            .fill(fill)
            .corner_radius(CornerRadius::same(10))
            .min_size(egui::vec2(220.0, 42.0)),
    )
}

/// "This PC: in sync · friend: 1.2 s ahead" from the clock events.
fn clock_text(l: &Live) -> Option<(String, Color32)> {
    let mut parts = Vec::new();
    let mut color = GREEN;
    let mine: Vec<i64> = l.clock.split(' ').filter_map(|x| x.parse().ok()).collect();
    match mine.as_slice() {
        [off, _] => {
            parts.push(format!("this PC {}", crate::timesync::describe(*off)));
            if off.abs() >= crate::timesync::IGNORE_MS {
                parts.push("corrected by archcast".into());
            }
        }
        _ if l.clock == "unknown" => {
            parts.push("this PC not checked (offline?)".into());
            color = MUTED;
        }
        _ => {}
    }
    let peer: Vec<i64> = l.peerclock.split(' ').filter_map(|x| x.parse().ok()).collect();
    if let [off, _] = peer.as_slice() {
        let d = crate::timesync::describe(-*off);
        parts.push(if d == "in sync" { "friend in sync".into() } else { format!("friend {d} of this PC") });
        if off.abs() >= 3000 {
            color = AMBER;
        }
    }
    (!parts.is_empty()).then(|| (parts.join(" · "), color))
}

fn width_label(w: u32) -> String {
    match w {
        1280 => "1280 px (720p)".into(),
        1920 => "1920 px (1080p)".into(),
        2560 => "2560 px (1440p)".into(),
        3440 => "3440 px (ultrawide)".into(),
        3840 => "3840 px (4K)".into(),
        w => format!("{w} px"),
    }
}

fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(RichText::new(text.into()).color(MUTED).size(12.5));
}

fn utc(t: u64) -> String {
    format!("{:02}:{:02}:{:02}", (t / 3600) % 24, (t / 60) % 60, t % 60)
}

fn clock() -> String {
    utc(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
}

// ---------------------------------------------------------------------------------------------
// The app
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Chat,
    Settings,
    Logs,
    Tools,
    About,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    General,
    Connection,
    Video,
    Audio,
    Security,
    Plugins,
    Logging,
}

const TABS: &[(Tab, &str)] = &[
    (Tab::General, "General"),
    (Tab::Connection, "Connection"),
    (Tab::Video, "Video"),
    (Tab::Audio, "Sound"),
    (Tab::Security, "Privacy & security"),
    (Tab::Plugins, "Plugins"),
    (Tab::Logging, "Logging"),
];

const ENCODERS: &[(&str, &str)] = if cfg!(windows) {
    &[("auto", "Automatic (GPU if available)"), ("nvenc", "NVIDIA (NVENC)"), ("qsv", "Intel (Quick Sync)"), ("amf", "AMD (AMF)"), ("cpu", "CPU (x264)")]
} else {
    &[("auto", "Automatic (GPU if available)"), ("vaapi", "Intel/AMD (VAAPI)"), ("nvenc", "NVIDIA (NVENC)"), ("cpu", "CPU (x264)")]
};

const TTLS: &[(u32, &str)] = &[(0, "Off (kept until disconnect)"), (30, "30 seconds"), (300, "5 minutes"), (3600, "1 hour")];

struct App {
    s: Settings,
    saved: Settings,
    page: Page,
    tab: Tab,
    show_key: bool,
    key_copied: bool,
    confirm_key_replace: bool,
    confirm_reset: bool,
    session: Option<Session>,
    /// The connection was running last frame (to notice its end).
    was_running: bool,
    doctor: Option<Session>,
    nat_test: Option<Session>,
    updater: Option<Session>,
    /// Connection log (wiped when the connection ends).
    log: Log,
    /// Output of the tools page (wiped on each run and when the window closes).
    tools_log: Log,
    error: Option<String>,
    sources: Vec<crate::source::Choice>,
    chat: ChatUi,
    ts: TsState,
    log_search: String,
    look: (String, u32),
    /// Performance check of this PC (kept while the window is open).
    perf_run: Option<Session>,
    caps: Option<perf::Caps>,
    /// Friend's results and the measured connection, for this connection only.
    peer_caps: Option<perf::Caps>,
    link_mbit: Option<f64>,
    /// My hardware summary went to the friend on this connection.
    info_sent: bool,
    sound_choices: Vec<crate::sound::Pick>,
    /// Settings > Sound: the "apps kept out" field while it is being typed in.
    exclude_edit: Option<String>,
    plugins: Option<Vec<Result<crate::plugin::Plugin, (String, String)>>>,
    plugin_job: Option<(String, Session)>,
    plugin_msg: String,
    tailkey: Option<Session>,
    /// Voice chat (never saved: off at every start, for privacy).
    voice_on: bool,
    voice_muted: bool,
}

impl App {
    fn load() -> Self {
        // Portable build: unpack the embedded ffmpeg in the background right away.
        if cfg!(feature = "bundle-ffmpeg") {
            thread::spawn(|| crate::tool("ffmpeg"));
        }
        let s = Settings::load();
        let log = Arc::new(Mutex::new(SecLog::new(s.log_max as usize)));
        Self {
            saved: s.clone(),
            s,
            page: Page::Home,
            tab: Tab::General,
            show_key: false,
            key_copied: false,
            confirm_key_replace: false,
            confirm_reset: false,
            session: None,
            was_running: false,
            doctor: None,
            nat_test: None,
            updater: None,
            log,
            tools_log: Arc::new(Mutex::new(SecLog::new(2000))),
            error: None,
            sources: Vec::new(),
            chat: ChatUi::default(),
            ts: Arc::new(Mutex::new(Ts::default())),
            log_search: String::new(),
            look: (String::new(), 0),
            perf_run: None,
            caps: None,
            peer_caps: None,
            link_mbit: None,
            info_sent: false,
            sound_choices: Vec::new(),
            exclude_edit: None,
            plugins: None,
            plugin_job: None,
            plugin_msg: String::new(),
            tailkey: None,
            voice_on: false,
            voice_muted: false,
        }
    }

    fn persist(&mut self) {
        if self.s != self.saved {
            match self.s.save() {
                Ok(_) => self.saved = self.s.clone(),
                Err(e) => self.log.lock().unwrap().push_level(Level::Error, &format!("[gui] could not save settings: {e}")),
            }
        }
    }

    fn running(&mut self) -> bool {
        self.session.as_mut().is_some_and(Session::running)
    }

    fn live(&self) -> Option<Live> {
        self.session.as_ref().filter(|s| s.ended.is_none()).map(|s| s.live.lock().unwrap().clone())
    }

    fn problem(&self) -> Option<String> {
        if self.s.peer.trim().is_empty() {
            return Some("Enter your friend's address.".into());
        }
        if let Err(e) = config::check_key(&self.s.key) {
            return Some(format!("Shared key: {e}"));
        }
        if !self.s.share && !self.s.view {
            return Some("Turn on sharing or watching.".into());
        }
        None
    }

    fn connect(&mut self, ctx: &egui::Context) {
        self.persist();
        self.error = None;
        self.log.lock().unwrap().wipe();
        let s = &self.s;
        let mut a: Vec<String> = vec![
            "connect".into(),
            "--gui-child".into(),
            s.peer.trim().into(),
            "--port".into(),
            s.port.to_string(),
            "--fps".into(),
            s.fps.to_string(),
            "--bitrate".into(),
            format!("{}M", s.bitrate_mbit),
            "--max-width".into(),
            s.max_width.to_string(),
            "--encoder".into(),
            s.encoder.clone(),
            "--codec".into(),
            s.codec.clone(),
            "--latency".into(),
            if s.latency_ms == 0 { "auto".into() } else { s.latency_ms.to_string() },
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
        if !s.audio_from.is_empty() {
            a.extend(["--audio-from".into(), s.audio_from.clone()]);
        }
        if s.audio_isolate {
            a.extend(["--audio-exclude".into(), s.audio_exclude.clone()]);
        } else {
            a.push("--no-audio-isolation".into());
        }
        if self.voice_on && !self.voice_muted {
            a.push("--voice".into());
        }
        if s.upnp {
            a.push("--upnp".into());
        }
        if !s.time_sync {
            a.push("--no-time-check".into());
        }
        match Session::start(a, s.key.trim(), self.log.clone(), ctx.clone()) {
            Ok(j) => self.session = Some(j),
            Err(e) => self.error = Some(format!("Could not start: {e}")),
        }
    }

    /// Notices the end of a connection: the chat and the log are destroyed with it. The last
    /// error (if any) stays on screen, outside the log.
    fn track_end(&mut self) {
        let running = self.running();
        if self.was_running && !running {
            let failed = self.session.as_ref().is_some_and(|s| s.ended == Some(false));
            if failed && self.error.is_none() {
                let last = self.log.lock().unwrap().read(Level::Error).pop();
                self.error = Some(match last {
                    Some(e) => format!("Stopped with an error: {}", e.text.as_str()),
                    None => "Stopped with an error.".into(),
                });
            }
            self.log.lock().unwrap().wipe();
            self.chat.reset();
            self.peer_caps = None;
            self.link_mbit = None;
            self.info_sent = false;
        }
        self.was_running = running;
    }

    /// Performance results in, my summary out to the friend, the friend's summary in.
    fn feed_perf(&mut self) {
        if let Some(run) = self.perf_run.as_mut() {
            let lines = std::mem::take(&mut run.live.lock().unwrap().perf);
            for l in lines {
                if let Some(h) = l.strip_prefix("caps ")
                    && let Some(t) = crate::chat::unhex(h).and_then(|b| String::from_utf8(b).ok()) {
                    self.caps = Some(perf::Caps::parse(&t));
                    self.info_sent = false;
                }
            }
        }
        let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) else { return };
        let (info, speed, secure) = {
            let l = sess.live.lock().unwrap();
            (l.peerinfo.clone(), l.speed.clone(), l.link == "open")
        };
        if !info.is_empty() {
            self.peer_caps = crate::chat::unhex(&info).and_then(|b| String::from_utf8(b).ok()).map(|t| perf::Caps::parse(&t));
        }
        let w: Vec<&str> = speed.split(' ').collect();
        if w.len() == 3 && w[0] != "error" {
            self.link_mbit = w[1].parse().ok();
        }
        if secure && !self.info_sent && let Some(c) = &self.caps {
            sess.send(&format!("ctl info {}", crate::chat::hex(c.to_text().as_bytes())));
            self.info_sent = true;
        }
    }

    fn generate_key(&mut self) {
        match config::new_key() {
            Ok(k) => {
                self.s.key.zeroize();
                self.s.key = k;
                self.show_key = true;
                self.key_copied = false;
                self.confirm_key_replace = false;
            }
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    // ----- navigation

    fn nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.label(RichText::new("archcast").size(22.0).strong().color(ACCENT));
        });
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            hint(ui, "private screen sharing");
        });
        ui.add_space(14.0);
        let unread = self.chat.unread(self.page == Page::Chat);
        let asks = self.chat.friend_asks();
        let items = [
            (Page::Home, "Home".to_string()),
            (Page::Chat, if unread > 0 || asks { format!("Chat  ({})", unread.max(1)) } else { "Chat".into() }),
            (Page::Settings, "Settings".into()),
            (Page::Logs, "Logs".into()),
            (Page::Tools, "Tools".into()),
            (Page::About, "About".into()),
        ];
        for (p, label) in items {
            let selected = self.page == p;
            let text = if selected { RichText::new(label).strong().color(ACCENT) } else { RichText::new(label) };
            let b = egui::Button::new(text)
                .fill(if selected { ACCENT.gamma_multiply(0.15) } else { Color32::TRANSPARENT })
                .stroke(Stroke::NONE)
                .min_size(egui::vec2(ui.available_width(), 34.0));
            if ui.add(b).clicked() {
                self.page = p;
            }
        }
        let (text, color) = self.state_word();
        let sec = self.chat.security().map(|(e, _)| e);
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                pill(ui, &text, color);
            });
            if let Some(epoch) = sec {
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    hint(ui, format!("E2EE · keys #{epoch}"));
                });
            }
        });
    }

    fn state_word(&self) -> (String, Color32) {
        let Some(l) = self.live() else {
            return ("Offline".into(), MUTED);
        };
        match l.link.as_str() {
            "open" if self.chat.security().is_some() => ("Connected · encrypted".into(), GREEN),
            "open" => ("Securing…".into(), AMBER),
            "badkey" | "oldversion" => ("Can't connect".into(), RED),
            "lost" => ("Reconnecting…".into(), AMBER),
            _ => ("Searching…".into(), AMBER),
        }
    }

    // ----- Home

    fn home(&mut self, ui: &mut egui::Ui, busy: bool) {
        ui.heading(RichText::new("Home").size(24.0));
        hint(ui, "Connect directly to your friend. Video, sound and chat are end-to-end encrypted.");
        ui.add_space(10.0);

        card(ui, "Friend", |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                ui.label("Address");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.s.peer)
                            .hint_text("Public IP, local IP, or Tailscale 100.x address")
                            .desired_width((ui.available_width() - 170.0).max(160.0)),
                    );
                    self.tailscale_picker(ui);
                });
                ui.add_space(6.0);
                match config::check_key(&self.s.key) {
                    Ok(k) => {
                        ui.horizontal(|ui| {
                            ui.label("Shared key:");
                            pill(ui, "set", GREEN);
                            ui.label("check code");
                            ui.monospace(config::fingerprint(&k)).on_hover_text("Your friend must see the same code.");
                            if ui.small_button("Manage…").clicked() {
                                self.page = Page::Settings;
                                self.tab = Tab::Security;
                            }
                        });
                    }
                    Err(_) => {
                        ui.horizontal(|ui| {
                            ui.label("Shared key:");
                            pill(ui, "missing", AMBER);
                            if ui.button("Set up the shared key").clicked() {
                                self.page = Page::Settings;
                                self.tab = Tab::Security;
                            }
                        });
                        hint(ui, "Both computers need the same key. One of you creates it and sends it privately.");
                    }
                }
            });
        });
        ui.add_space(8.0);

        card(ui, "What to do", |ui| {
            ui.horizontal_wrapped(|ui| {
                let share = ui
                    .toggle_value(&mut self.s.share, "Share my screen")
                    .on_hover_text("Your screen is captured only after you allow it, and only while your friend watches.")
                    .changed();
                let view = ui.toggle_value(&mut self.s.view, "Watch my friend's screen").changed();
                ui.add_enabled(!busy, egui::Checkbox::new(&mut self.s.audio, "Include my computer's sound"))
                    .on_disabled_hover_text("Disconnect to change this");
                if let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) {
                    if share {
                        sess.send(if self.s.share { "share on" } else { "share off" });
                    }
                    if view {
                        sess.send(if self.s.view { "view on" } else { "view off" });
                        sess.live.lock().unwrap().view_closed = false;
                    }
                }
            });
            self.source_ui(ui);
        });
        ui.add_space(8.0);
        self.voice_card(ui);
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            let stopping = self.session.as_ref().is_some_and(|s| s.stopping && s.ended.is_none());
            if stopping {
                big_button(ui, "Disconnecting…", MUTED, false);
            } else if busy {
                if big_button(ui, "Disconnect", RED, true).clicked()
                    && let Some(s) = self.session.as_mut()
                {
                    s.stop();
                }
            } else {
                let problem = self.problem();
                let b = big_button(ui, "Connect", ACCENT, problem.is_none());
                if let Some(p) = &problem {
                    hint(ui, p.clone());
                } else if b.clicked() {
                    let ctx = ui.ctx().clone();
                    self.connect(&ctx);
                }
            }
        });
        if let Some(e) = self.error.clone() {
            ui.add_space(6.0);
            ui.colored_label(RED, e);
        }
        ui.add_space(12.0);
        self.status_card(ui);
    }

    fn tailscale_picker(&mut self, ui: &mut egui::Ui) {
        let (status, stale) = {
            let t = self.ts.lock().unwrap();
            (t.status.clone(), t.checked.is_none_or(|c| c.elapsed() > Duration::from_secs(30)))
        };
        if stale {
            ts_refresh(&self.ts, ui.ctx());
        }
        let peers = status.as_ref().filter(|s| s.running()).map(|s| s.peers.clone()).unwrap_or_default();
        if peers.is_empty() {
            if ui.small_button("Tailscale…").on_hover_text("Reach your friend through Tailscale when a direct connection is blocked").clicked() {
                self.page = Page::Settings;
                self.tab = Tab::Connection;
            }
            return;
        }
        egui::ComboBox::from_id_salt("ts-peer").selected_text("From Tailscale").width(150.0).show_ui(ui, |ui| {
            for p in &peers {
                let os = if p.os.is_empty() { String::new() } else { format!(" · {}", p.os) };
                let label = format!("{} ({}){os}{}", p.name, p.ip, if p.online { "" } else { " · offline" });
                if ui.selectable_label(self.s.peer.trim() == p.ip, label).clicked() {
                    self.s.peer = p.ip.clone();
                }
            }
        });        if self.plugin_on("tailscale") {
            let busy = self.running();
            self.tailkey_ui(ui, busy, &peers);
        }
    }

    /// Picker: monitor, workspace, app, browser tab, window, or follow the mouse / focus.
    /// Works while connected too.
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
            egui::ComboBox::from_id_salt("source").width(420.0).height(460.0).selected_text(label).show_ui(ui, |ui| {
                let mut group = "";
                for c in &self.sources {
                    let g = match c.spec.split(':').next().unwrap_or("") {
                        "monitor" | "auto" | "follow-cursor" | "follow-focus" => "Screens",
                        "workspace" => "Workspaces",
                        "app" => "Apps",
                        "tab" => "Browser tabs (the tab in front of each browser window)",
                        _ => "Windows",
                    };
                    if g != group {
                        group = g;
                        ui.add_space(4.0);
                        ui.label(RichText::new(g).color(MUTED).size(12.0));
                    }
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

    fn voice_card(&mut self, ui: &mut egui::Ui) {
        let state = self.live().map(|l| l.voice).unwrap_or_default();
        card(ui, "Voice chat", |ui| {
            ui.horizontal_wrapped(|ui| {
                let label = if self.voice_on { "Voice chat on" } else { "Voice chat" };
                let on = ui
                    .toggle_value(&mut self.voice_on, label)
                    .on_hover_text("Talk with your friend (end-to-end encrypted). Your microphone is used only while this is on and you are not muted.")
                    .changed();
                let mute = ui.add_enabled(self.voice_on, egui::Button::new(if self.voice_muted { "Unmute" } else { "Mute" }).selected(self.voice_muted)).clicked();
                if mute {
                    self.voice_muted = !self.voice_muted;
                }
                if let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) {
                    if on {
                        sess.send(if self.voice_on { "voice on" } else { "voice off" });
                        if self.voice_on {
                            sess.send(if self.voice_muted { "voice mute" } else { "voice unmute" });
                        }
                    }
                    if mute {
                        sess.send(if self.voice_muted { "voice mute" } else { "voice unmute" });
                    }
                }
                let mut w = state.split(' ');
                match (w.next(), w.next(), w.next()) {
                    (Some("error"), _, _) => {
                        ui.colored_label(AMBER, state.trim_start_matches("error ").to_string());
                    }
                    (Some("on"), Some(m), Some(h)) => {
                        ui.label(if m == "1" { "mic off" } else { "mic live" });
                        if h == "1" {
                            pill(ui, "friend talking", GREEN);
                        }
                    }
                    _ if self.voice_on && self.session.is_none() => {
                        ui.label("starts when you connect");
                    }
                    _ => {}
                }
            });
            hint(ui, "Your friend hears you only when they have voice chat on too. Nothing is recorded.");
        });
    }

    fn status_card(&mut self, ui: &mut egui::Ui) {
        let Some(l) = self.live() else { return };
        if l.view_closed && self.s.view {
            self.s.view = false; // the user closed the video window
        }
        let security = self.chat.security().map(|(e, c)| (e, c.to_string()));
        card(ui, "Status", |ui| {
            let (text, color) = match l.link.as_str() {
                "open" if !l.rtt.is_empty() => (format!("Connected directly to {} · round trip {} ms", l.remote, l.rtt), GREEN),
                "open" => (format!("Connected directly to {}", l.remote), GREEN),
                "badkey" => ("Your friend answers with a DIFFERENT key: compare the check codes.".into(), RED),
                "oldversion" => ("Your friend runs an older archcast: both need 0.5 or newer.".into(), RED),
                "lost" => ("Connection lost, reconnecting…".into(), AMBER),
                "left" => ("Your friend disconnected. Waiting for them…".into(), AMBER),
                _ => ("Looking for your friend… (usually 5-30 s; they must click Connect too)".into(), AMBER),
            };
            egui::Grid::new("status").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                ui.label(RichText::new("Connection").color(MUTED));
                ui.colored_label(color, text);
                ui.end_row();
                ui.label(RichText::new("Encryption").color(MUTED));
                match &security {
                    Some((e, code)) => {
                        ui.horizontal(|ui| {
                            ui.colored_label(GREEN, "end-to-end (X25519 + ML-KEM-1024, ChaCha20-Poly1305)");
                            ui.label(format!("keys #{e} · safety code"));
                            ui.monospace(code).on_hover_text("Your friend sees the same code. If not, disconnect.");
                        });
                    }
                    None if l.link == "open" => {
                        ui.colored_label(AMBER, "exchanging keys… nothing is sent before this is done");
                    }
                    None => hint(ui, "starts when your friend is found"),
                }
                ui.end_row();
                if let Some((text, color)) = clock_text(&l) {
                    ui.label(RichText::new("Clocks").color(MUTED));
                    ui.colored_label(color, text);
                    ui.end_row();
                }
                if l.link == "open" {
                    ui.label(RichText::new("Friend").color(MUTED));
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
                ui.label(RichText::new("Your screen").color(MUTED));
                ui.label(match l.share.as_str() {
                    "streaming" if !l.source.is_empty() => format!("sent: {} ({})", l.source, l.encoder),
                    "streaming" => format!("sent ({})", l.encoder),
                    "ask" => "your friend wants to watch: answer the question".into(),
                    "waiting" => "will be sent when your friend watches".into(),
                    "error" => "cannot capture what you picked (see Logs): pick something else".into(),
                    _ => "not shared".into(),
                });
                ui.end_row();
                ui.label(RichText::new("Friend's screen").color(MUTED));
                ui.label(match l.view.as_str() {
                    "playing" => "open in its own window",
                    "waiting" => "opens when your friend shares",
                    "closed" => "window closed (turn Watch on to reopen)",
                    "error" => "could not open the player (see Logs)",
                    _ => "not watching",
                });
                ui.end_row();
            });
            if !l.progress.is_empty() {
                hint(ui, l.progress.clone());
            }
        });
    }

    /// Asked once per connection, before anything of this screen is sent.
    fn consent(&mut self, ctx: &egui::Context) {
        let asking = self.session.as_ref().is_some_and(|s| s.ended.is_none() && s.live.lock().unwrap().share == "ask");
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
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if big_button(ui, "Share", ACCENT, true).clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Don't share").clicked() {
                        answer = Some(false);
                    }
                });
                hint(ui, "You can stop any time with 'Share my screen' on the Home page.");
            });
        if let Some(yes) = answer
            && let Some(sess) = self.session.as_mut()
        {
            sess.send(if yes { "share allow" } else { "share deny" });
            sess.live.lock().unwrap().share = if yes { "waiting".into() } else { "off".into() };
            if !yes {
                self.s.share = false;
            }
        }
    }

    // ----- Chat

    fn feed_chat(&mut self) {
        self.chat.configure(self.s.chat_ttl, self.s.clip_clear_s);
        let Some(sess) = self.session.as_mut().filter(|s| s.ended.is_none()) else { return };
        let events = std::mem::take(&mut sess.live.lock().unwrap().chat.0);
        for e in events {
            self.chat.feed(&e);
        }
    }

    fn chat_page(&mut self, ui: &mut egui::Ui, busy: bool) {
        let open = self.live().is_some_and(|l| l.link == "open");
        if !busy {
            ui.heading(RichText::new("Chat").size(24.0));
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                                ui.label("The chat opens when you are connected.");
                hint(ui, "Messages and secrets are end-to-end encrypted and never stored. Everything is destroyed when you disconnect.");
            });
            return;
        }
        let Some(sess) = self.session.as_mut() else { return };
        let mut send = |line: &str| sess.send(&Zeroizing::new(format!("chat {line}")));
        self.chat.ui(ui, open, &mut send);
    }

    // ----- Settings

    fn settings(&mut self, ui: &mut egui::Ui, busy: bool) {
        ui.heading(RichText::new("Settings").size(24.0));
        hint(ui, "Saved automatically. Connection, video and sound settings apply at the next Connect.");
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            for (t, name) in TABS {
                let sel = self.tab == *t;
                let text = if sel { RichText::new(*name).strong().color(ACCENT) } else { RichText::new(*name) };
                if ui.add(egui::Button::new(text).fill(if sel { ACCENT.gamma_multiply(0.15) } else { Color32::TRANSPARENT })).clicked() {
                    self.tab = *t;
                }
            }
        });
        ui.separator();
        ui.add_space(4.0);
        match self.tab {
            Tab::General => self.settings_general(ui),
            Tab::Connection => self.settings_connection(ui, busy),
            Tab::Video => self.settings_video(ui, busy),
            Tab::Audio => self.settings_sound(ui, busy),
            Tab::Security => self.settings_security(ui, busy),
            Tab::Plugins => self.settings_plugins(ui, busy),
            Tab::Logging => self.settings_logging(ui),
        }
    }

    fn plugin_on(&mut self, feature: &str) -> bool {
        let on: Vec<String> = self.s.plugins.split('|').map(String::from).collect();
        self.plugins
            .get_or_insert_with(crate::plugin::installed)
            .iter()
            .flatten()
            .any(|p| on.contains(&p.name) && p.features.iter().any(|f| f == feature))
    }

    fn settings_plugins(&mut self, ui: &mut egui::Ui, busy: bool) {
        use crate::plugin;
        if let Some((name, job)) = self.plugin_job.as_mut()
            && let Some(ok) = job.poll() {
            self.plugin_msg = if ok { format!("{name}: installed and verified (off until you turn it on)") } else { format!("{name}: not installed (see Logging for why)") };
            self.plugin_job = None;
            self.plugins = None;
        }
        let list = self.plugins.get_or_insert_with(plugin::installed).clone();
        card(ui, "Plugins (opt-in)", |ui| {
            hint(ui, "Plugins switch on extra features that are off by default. They are small settings files signed with \
                      the archcast release key (checked like updates, and again at every start), installed for your user \
                      only, no admin. Installed plugins stay off until you tick them. End-to-end encryption always stays on.");
            ui.add_space(6.0);
            for (name, what) in [
                ("gamemode", "Game mode: lowest delay (smaller video buffer, fastest encoder settings)"),
                ("tailscale", "Tailscale contacts: connect to tailnet devices in one click, hand over a new shared key inside archcast"),
            ] {
                let inst = list.iter().find(|r| match r {
                    Ok(p) => p.name == name,
                    Err((n, _)) => n == name,
                });
                ui.horizontal(|ui| {
                    match inst {
                        Some(Ok(_)) => {
                            let mut on = self.s.plugins.split('|').any(|x| x == name);
                            if ui.add_enabled(!busy, egui::Checkbox::new(&mut on, what)).changed() {
                                self.s.plugins = plugin::toggle(&self.s.plugins, name, on);
                            }
                        }
                        Some(Err((_, e))) => {
                            ui.label(what);
                            ui.colored_label(AMBER, format!("not trusted: {e}"));
                        }
                        None => {
                            ui.label(what);
                        }
                    }
                    let label = if inst.is_some() { "Update" } else { "Install" };
                    let running = self.plugin_job.is_some();
                    if ui.add_enabled(!running, egui::Button::new(label)).on_hover_text("Downloads it from the latest archcast release and checks its signature").clicked() {
                        self.plugin_msg = format!("{name}: downloading and checking the signature...");
                        let args = vec!["plugins".into(), "install".into(), name.into()];
                        if let Ok(j) = Session::start(args, "", self.tools_log.clone(), ui.ctx().clone()) {
                            self.plugin_job = Some((name.to_string(), j));
                        }
                    }
                    if inst.is_some() && ui.add_enabled(!busy && !running, egui::Button::new("Remove")).clicked() {
                        let _ = plugin::remove(name);
                        self.s.plugins = plugin::toggle(&self.s.plugins, name, false);
                        self.plugins = None;
                    }
                });
            }
            if !self.plugin_msg.is_empty() {
                ui.add_space(4.0);
                hint(ui, &self.plugin_msg);
            }
            if busy {
                hint(ui, "Turning a plugin on or off applies to the next connection.");
            }
        });
    }

    /// Tailscale plugin: hand over a new shared key to a tailnet device.
    fn tailkey_ui(&mut self, ui: &mut egui::Ui, busy: bool, peers: &[tailscale::Peer]) {
        let state = self.tailkey.as_ref().map(|t| t.live.lock().unwrap().tailkey.clone());
        let ended = self.tailkey.as_mut().and_then(Session::poll);
        ui.horizontal_wrapped(|ui| match state.as_deref() {
            None => {
                let target = peers.iter().find(|p| p.ip == self.s.peer.trim());
                let tip = "Creates a NEW shared key with this tailnet device (X25519 + ML-KEM-1024 inside Tailscale). \
                           Your friend clicks \"Receive a key\" first; you both compare a check code before it is saved.";
                if ui.add_enabled(!busy && target.is_some(), egui::Button::new("Send a new key")).on_hover_text(tip).clicked()
                    && let Some(p) = target {
                    self.tailkey = Session::start(vec!["tailnet-key".into(), "send".into(), p.ip.clone(), "--gui-child".into()], "", self.tools_log.clone(), ui.ctx().clone()).ok();
                }
                if ui.add_enabled(!busy, egui::Button::new("Receive a key")).on_hover_text("Waits up to 2 minutes for a device of your tailnet to send a new key").clicked() {
                    self.tailkey = Session::start(vec!["tailnet-key".into(), "receive".into(), "--gui-child".into()], "", self.tools_log.clone(), ui.ctx().clone()).ok();
                }
            }
            Some(st) => {
                let mut close = false;
                if let Some(rest) = st.strip_prefix("code ") {
                    let mut it = rest.splitn(3, ' ');
                    let (code, _ip, name) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
                    ui.label(format!("New key with {name}. Check code:"));
                    ui.monospace(egui::RichText::new(code).strong());
                    ui.label("Does your friend see the same?");
                    if ui.button("Yes, save it").clicked()
                        && let Some(t) = self.tailkey.as_mut() {
                            t.send("yes");
                        }
                    if ui.button("No").clicked()
                        && let Some(t) = self.tailkey.as_mut() {
                            t.send("no");
                        }
                } else if let Some(code) = st.strip_prefix("saved ") {
                    let saved = config::Settings::load();
                    self.s.key = saved.key;
                    self.s.peer = saved.peer;
                    ui.colored_label(GREEN, format!("New shared key saved (check code {code})."));
                    close = ui.button("OK").clicked();
                } else if let Some(e) = st.strip_prefix("error ") {
                    ui.colored_label(AMBER, e);
                    close = ui.button("OK").clicked();
                } else if st == "cancelled" {
                    ui.label("Not saved.");
                    close = ui.button("OK").clicked();
                } else if ended.is_some() {
                    ui.label("Stopped.");
                    close = ui.button("OK").clicked();
                } else {
                    ui.spinner();
                    ui.label(if st.starts_with("waiting") { "Waiting for your friend to send the key…" } else { "Exchanging keys…" });
                    if ui.button("Cancel").clicked() {
                        if let Some(t) = self.tailkey.as_mut() {
                            let _ = t.child.kill();
                        }
                        close = true;
                    }
                }
                if close
                    && let Some(mut t) = self.tailkey.take() {
                        let _ = t.child.kill();
                    }
            }
        });
    }

    fn settings_sound(&mut self, ui: &mut egui::Ui, busy: bool) {
        use crate::sound::{self, Pick};
        let mut picked = if self.s.audio { sound::parse_list(&self.s.audio_from) } else { Vec::new() };
        if self.sound_choices.is_empty() {
            self.sound_choices = sound::choices();
        }
        let mut all = self.sound_choices.clone();
        for p in &picked {
            if !all.contains(p) {
                all.push(p.clone());
            }
        }
        let before = picked.clone();
        card(ui, "Sounds to share", |ui| {
            hint(ui, "Tick none, one or several. Each one is mixed into what your friend hears, in sync with the picture.");
            ui.add_enabled_ui(!busy, |ui| {
                let mut head = "";
                for p in &all {
                    let h = match p {
                        Pick::System | Pick::Mic => "This PC",
                        Pick::App(_) => "Apps",
                        Pick::Stream { .. } => "Single streams (e.g. one browser tab)",
                    };
                    if h != head {
                        ui.add_space(4.0);
                        ui.strong(h);
                        head = h;
                    }
                    let mut on = picked.contains(p);
                    if ui.checkbox(&mut on, p.label()).changed() {
                        if on {
                            picked.push(p.clone());
                        } else {
                            picked.retain(|x| x != p);
                        }
                    }
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Refresh list").clicked() {
                        self.sound_choices = sound::choices();
                    }
                    if ui.button("None").clicked() {
                        picked.clear();
                    }
                });
            });
            hint(ui, "A tab's sound can be shared without its picture: pick another video source, or \"No picture\".");
            if busy {
                hint(ui, "Disconnect to change this.");
            }
        });
        if picked != before {
            self.s.audio = !picked.is_empty();
            if self.s.audio {
                self.s.audio_from = sound::to_text(&picked);
            }
        }
        card(ui, "Voice calls: don't send my friend's voice back", |ui| {
            hint(
                ui,
                "If you two talk on Discord (or another voice app) while you share, your friend's voice comes out of \
                 your PC: without this, \"Everything I hear\" would send it straight back and they would hear themselves.",
            );
            ui.add_enabled_ui(!busy, |ui| {
                ui.checkbox(&mut self.s.audio_isolate, "Keep voice chat apps and archcast's own players out of \"Everything I hear\"");
                ui.add_enabled_ui(self.s.audio_isolate, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Apps kept out");
                        let shown = self.s.audio_exclude.replace('|', ", ");
                        let text = self.exclude_edit.get_or_insert(shown);
                        let r = ui.add(egui::TextEdit::singleline(text).desired_width(360.0))
                            .on_hover_text("Parts of program names, separated by commas. \"discord\" also covers Discord PTB and Canary.");
                        if r.changed() {
                            self.s.audio_exclude = crate::audio::exclude_list(text).join("|");
                        }
                        if !r.has_focus() {
                            self.exclude_edit = None; // shown tidied up from the setting again
                        }
                        if ui.button("Default").clicked() {
                            self.s.audio_exclude = crate::audio::DEFAULT_EXCLUDE.into();
                            self.exclude_edit = None;
                        }
                    });
                });
            });
            hint(
                ui,
                "archcast's own players (the friend's video and voice) are always left out then. Apps you tick above by \
                 name are always shared. In a browser, a call and a video are the same app: use the desktop app for the call.",
            );
        });
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        card(ui, "Appearance", |ui| {
            ui.horizontal(|ui| {
                ui.label("Theme");
                for (v, l) in [("dark", "Dark"), ("light", "Light"), ("system", "Follow the system")] {
                    ui.radio_value(&mut self.s.theme, v.to_string(), l);
                }
            });
            ui.horizontal(|ui| {
                ui.label("Size");
                ui.add(egui::Slider::new(&mut self.s.ui_scale, 70..=200).suffix(" %"));
            });
        });
        ui.add_space(8.0);
        card(ui, "Reset", |ui| {
            if !self.confirm_reset {
                if ui.button("Reset all settings…").clicked() {
                    self.confirm_reset = true;
                }
            } else {
                ui.colored_label(AMBER, "Back to the defaults? Your shared key and friend's address are kept.");
                ui.horizontal(|ui| {
                    if ui.button("Reset").clicked() {
                        let (key, peer) = (std::mem::take(&mut self.s.key), std::mem::take(&mut self.s.peer));
                        self.s = Settings { key, peer, ..Settings::default() };
                        self.confirm_reset = false;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_reset = false;
                    }
                });
            }
        });
    }

    fn settings_connection(&mut self, ui: &mut egui::Ui, busy: bool) {
        card(ui, "Direct connection", |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    ui.label("UDP port");
                    ui.add(egui::DragValue::new(&mut self.s.port).range(1024..=65000));
                    hint(ui, format!("uses {}-{}; must be the same on both PCs", self.s.port, self.s.port + 7));
                });
                ui.checkbox(&mut self.s.upnp, "Open the ports on my router automatically (UPnP)").on_hover_text(
                    "Only if connecting fails. While connected, asks your router to forward the UDP ports above to this PC. \
                     Removed when you disconnect. Does not help behind your provider's NAT (CGNAT): use Tools > Test my connection.",
                );
                ui.checkbox(&mut self.s.time_sync, "Check my clock before connecting").on_hover_text(
                    "Both PCs' clocks must agree within a few seconds to find each other. Before connecting, archcast reads the time \
                     from GitHub over HTTPS (the same server it uses for signed updates; nothing about you is sent) and, if this PC's \
                     clock is off, uses the corrected time itself. The Windows/Linux clock is never changed and no admin rights are needed.",
                );
            });
        });
        ui.add_space(8.0);
        let (status, busy_ts, msg) = {
            let t = self.ts.lock().unwrap();
            (t.status.clone(), t.busy, t.message.clone())
        };
        if status.is_none() && !busy_ts {
            ts_refresh(&self.ts, ui.ctx());
        }
        card(ui, "Tailscale", |ui| {
            hint(
                ui,
                "When the routers block a direct connection, Tailscale gives each PC a reachable 100.x address. \
                 archcast's own end-to-end encryption stays on inside it.",
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label("Status:");
                match &status {
                    None => {
                        ui.spinner();
                    }
                    Some(s) => {
                        let color = if s.running() { GREEN } else if s.installed { AMBER } else { MUTED };
                        pill(ui, &s.summary(), color);
                    }
                }
                if busy_ts {
                    ui.spinner();
                } else if ui.small_button("Check again").clicked() {
                    ts_refresh(&self.ts, ui.ctx());
                }
            });
            if let Some(s) = &status {
                if !s.problem.is_empty() {
                    hint(ui, s.problem.clone());
                }
                let needs_setup = !s.installed || s.state.is_empty();
                ui.horizontal_wrapped(|ui| {
                    if needs_setup {
                        let label = if s.installed { "Start Tailscale" } else { "Install Tailscale" };
                        if ui.add_enabled(!busy_ts, egui::Button::new(label)).on_hover_text(tailscale::setup_plan().join("\n")).clicked() {
                            ts_action(&self.ts, ui.ctx(), true);
                        }
                    } else if !s.running() && ui.add_enabled(!busy_ts, egui::Button::new("Log in")).clicked() {
                        ts_action(&self.ts, ui.ctx(), false);
                    }
                    ui.hyperlink_to("Tailscale help", "https://tailscale.com/kb/1017/install");
                });
                if needs_setup {
                    ui.collapsing("What the setup does", |ui| {
                        for step in tailscale::setup_plan() {
                            hint(ui, format!("- {step}"));
                        }
                        hint(
                            ui,
                            if cfg!(windows) {
                                "Windows asks once for permission to install. archcast itself never runs as administrator."
                            } else {
                                "One password prompt (polkit) to install the package, start the service and make you its operator. \
                                 After that, nothing about Tailscale or archcast needs root."
                            },
                        );
                    });
                }
                if s.running() {
                    ui.add_space(4.0);
                    ui.label(format!("This PC: {}", s.my_ips.join(", ")));
                    if s.peers.is_empty() {
                        hint(ui, "No other devices yet. Invite your friend to your tailnet, or share this device with them (Tailscale admin console).");
                    }
                    egui::Grid::new("ts-peers").num_columns(4).spacing([14.0, 4.0]).show(ui, |ui| {
                        for p in &s.peers {
                            ui.colored_label(if p.online { GREEN } else { MUTED }, if p.online { "online" } else { "offline" });
                            ui.label(&p.name);
                            ui.monospace(&p.ip);
                            if ui.add_enabled(!busy, egui::Button::new("Use as friend")).clicked() {
                                self.s.peer = p.ip.clone();
                                self.page = Page::Home;
                            }
                            ui.end_row();
                        }
                    });
                }
            }
            if !msg.is_empty() {
                ui.label(msg);
            }
        });
    }

    fn settings_video(&mut self, ui: &mut egui::Ui, busy: bool) {
        self.profiles_card(ui, busy);
        ui.add_space(10.0);
        card(ui, "Video", |ui| {
            if busy {
                hint(ui, "Disconnect to change these.");
            }
            ui.add_enabled_ui(!busy, |ui| {
                egui::Grid::new("video").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                    ui.label("Encoder");
                    let cur = ENCODERS.iter().find(|(k, _)| *k == self.s.encoder).map(|(_, v)| *v).unwrap_or("Automatic");
                    egui::ComboBox::from_id_salt("encoder").selected_text(cur).width(260.0).show_ui(ui, |ui| {
                        for (k, v) in ENCODERS {
                            ui.selectable_value(&mut self.s.encoder, k.to_string(), *v);
                        }
                    });
                    ui.end_row();
                    ui.label("Format");
                    let codec = crate::media::Codec::parse(&self.s.codec);
                    egui::ComboBox::from_id_salt("codec").selected_text(codec.label()).width(260.0).show_ui(ui, |ui| {
                        for c in [crate::media::Codec::H264, crate::media::Codec::Hevc, crate::media::Codec::Av1] {
                            ui.selectable_value(&mut self.s.codec, c.key().to_string(), c.label());
                        }
                    })
                    .response
                    .on_hover_text("HEVC and AV1 need about half the bitrate of H.264 for the same picture. AV1 encoding needs RTX 40, Intel Arc or RX 7000.");
                    ui.end_row();
                    ui.label("Frames per second");
                    ui.add(egui::Slider::new(&mut self.s.fps, 5..=crate::media::MAX_FPS));
                    ui.end_row();
                    ui.label("Bitrate");
                    ui.add(egui::Slider::new(&mut self.s.bitrate_mbit, 1..=crate::media::MAX_MBIT).suffix(" Mbit/s").logarithmic(true))
                        .on_hover_text("Your upload must carry this. Use Test connection speed while connected.");
                    ui.end_row();
                    ui.label("Max width");
                    egui::ComboBox::from_id_salt("width").selected_text(width_label(self.s.max_width)).show_ui(ui, |ui| {
                        for w in [1280, 1600, 1920, 2560, 3440, 3840] {
                            ui.selectable_value(&mut self.s.max_width, w, width_label(w));
                        }
                    });
                    ui.end_row();
                    ui.label("Video buffer");
                    ui.horizontal(|ui| {
                        let mut auto = self.s.latency_ms == 0;
                        if ui.checkbox(&mut auto, "automatic")
                            .on_hover_text("Room to resend lost packets: about 4x the measured round trip + 160 ms (min 240 ms). \
                                            Smaller stutters with fast-moving pictures; game mode makes it as small as it can.")
                            .changed()
                        {
                            self.s.latency_ms = if auto { 0 } else { 400 };
                        }
                        if !auto {
                            ui.add(egui::DragValue::new(&mut self.s.latency_ms).range(40..=3000).suffix(" ms"));
                        }
                    });
                    ui.end_row();
                    if cfg!(windows) {
                        ui.label("Region");
                        ui.add(egui::TextEdit::singleline(&mut self.s.region).hint_text("optional: 1920x1080+0+0").desired_width(200.0));
                        ui.end_row();
                    }
                });
                ui.checkbox(&mut self.s.test_source, "Send a test pattern instead of my screen");
            });
        });
    }

    /// The profile that matches the current video settings, if any.
    fn current_profile(&self) -> Option<&'static perf::Profile> {
        perf::PROFILES.iter().find(|p| {
            p.fps == self.s.fps && p.width == self.s.max_width && p.codec.key() == self.s.codec && p.mbit == self.s.bitrate_mbit
        })
    }

    fn profiles_card(&mut self, ui: &mut egui::Ui, busy: bool) {
        card(ui, "Quality profiles", |ui| {
            hint(ui, "Each profile is a resolution, frame rate, format and bitrate that work well together. \
                      Run the performance check on both PCs, then connect: each side sees which profiles this pair of PCs and this connection can carry.");
            ui.add_space(6.0);
            let me = self.caps.clone().unwrap_or_default();
            let friend = self.peer_caps.clone();
            let best = self.caps.as_ref().and_then(|c| perf::recommend(c, friend.as_ref(), self.link_mbit));
            let current = self.current_profile().map(|p| p.key);
            egui::Grid::new("profiles").num_columns(4).spacing([12.0, 6.0]).striped(true).show(ui, |ui| {
                for p in perf::PROFILES {
                    let picked = current == Some(p.key);
                    let label = if picked { RichText::new(p.name).strong() } else { RichText::new(p.name) };
                    if ui.add_enabled(!busy, egui::RadioButton::new(picked, label)).on_hover_text(p.note).clicked() {
                        self.s.fps = p.fps;
                        self.s.max_width = p.width;
                        self.s.codec = p.codec.key().into();
                        self.s.bitrate_mbit = p.mbit;
                    }
                    ui.label(RichText::new(format!("{} · {} Mbit/s", p.codec.label(), p.mbit)).color(MUTED).size(12.5));
                    match perf::fit(p, &me, friend.as_ref(), self.link_mbit) {
                        perf::Fit::Unknown => pill(ui, "not checked", MUTED),
                        perf::Fit::Good if best.is_some_and(|b| b.key == p.key) => pill(ui, "recommended", GREEN),
                        perf::Fit::Good => pill(ui, "runs well", GREEN),
                        perf::Fit::Limited(why) => {
                            ui.horizontal(|ui| pill(ui, "limited", AMBER)).response.on_hover_text(why.join("\n"));
                        }
                    }
                    let detail = match (me.enc(p.key), friend.as_ref().and_then(|f| f.dec(p.key))) {
                        (Some(e), Some(d)) => format!("encode {e:.0} fps, friend decodes {d:.0} fps"),
                        (Some(e), None) => format!("encode {e:.0} fps, decode {:.0} fps here", me.dec(p.key).unwrap_or(0.0)),
                        _ => String::new(),
                    };
                    ui.label(RichText::new(detail).color(MUTED).size(12.0));
                    ui.end_row();
                }
            });
            if let Some(p) = self.current_profile()
                && let perf::Fit::Limited(why) = perf::fit(p, &me, friend.as_ref(), self.link_mbit) {
                ui.add_space(4.0);
                for w in why {
                    ui.label(RichText::new(format!("Possible bottleneck: {w}.")).color(AMBER));
                }
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let running = self.perf_run.as_mut().is_some_and(Session::running);
                if ui.add_enabled(!running, egui::Button::new("Run performance check")).on_hover_text(
                    "Measures each profile on this PC: encoder and decoder speed and the display's refresh rate. Takes one to three minutes.",
                ).clicked() {
                    self.perf_run = Session::start(vec!["check".into(), "--gui-child".into()], "", self.tools_log.clone(), ui.ctx().clone()).ok();
                }
                if running {
                    ui.spinner();
                    let done = self.perf_run.as_ref().map(|r| r.live.lock().unwrap().perf_done).unwrap_or(0);
                    hint(ui, format!("Measuring… {done} of {} steps", perf::PROFILES.len() + 1));
                }
                let connected = self.live().is_some_and(|l| l.link == "open");
                let mbit = ((self.s.bitrate_mbit as f64 * 1.3).ceil() as u32).min(crate::control::PROBE_MAX_MBIT);
                if ui
                    .add_enabled(connected, egui::Button::new(format!("Test connection speed ({mbit} Mbit/s)")))
                    .on_hover_text("Sends encrypted test data to your friend for 3 seconds and measures what arrives.")
                    .clicked()
                    && let Some(sess) = self.session.as_mut() {
                    sess.live.lock().unwrap().speed = "running".into();
                    sess.send(&format!("ctl speedtest {mbit}"));
                }
            });
            if let Some(l) = self.live() {
                let w: Vec<&str> = l.speed.split(' ').collect();
                match w.as_slice() {
                    ["running"] => hint(ui, "Testing the connection…"),
                    ["error", rest @ ..] => {
                        ui.label(RichText::new(format!("Speed test: {}", rest.join(" "))).color(AMBER));
                    }
                    [asked, got, loss] => {
                        let ok = got.parse::<f64>().unwrap_or(0.0) >= asked.parse::<f64>().unwrap_or(1.0) * 0.9;
                        ui.label(RichText::new(format!("Sent {asked} Mbit/s, {got} Mbit/s arrived, {loss}% lost.")).color(if ok { GREEN } else { AMBER }));
                    }
                    _ => {}
                }
                if let Some(f) = &self.peer_caps {
                    hint(ui, format!(
                        "Friend's PC ({}): display {}.",
                        if f.os.is_empty() { "unknown system" } else { &f.os },
                        f.refresh.map(|r| format!("{r} Hz")).unwrap_or_else(|| "refresh unknown".into())
                    ));
                } else if l.link == "open" {
                    hint(ui, "Your friend has not shared performance results yet (they appear once they run the check).");
                }
            }
        });
    }

    fn settings_security(&mut self, ui: &mut egui::Ui, busy: bool) {
        card(ui, "Shared key", |ui| {
            hint(ui, "The same key on both computers. It proves who is who; the encryption keys are new for every connection.");
            ui.add_enabled_ui(!busy, |ui| {
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.s.key)
                            .password(!self.show_key)
                            .hint_text("Paste the key from your friend, or create one")
                            .desired_width(ui.available_width()),
                    )
                    .changed();
                if changed {
                    self.key_copied = false;
                    self.confirm_key_replace = false;
                }
                let key_ok = config::check_key(&self.s.key);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.show_key, "Show");
                    if key_ok.is_ok() {
                        if ui.button("Replace…").clicked() {
                            self.confirm_key_replace = true;
                        }
                        if ui.button("Copy").on_hover_text("Kept out of clipboard history").clicked() {
                            match crate::clipboard::copy_secret(self.s.key.trim()) {
                                Ok(()) => self.key_copied = true,
                                Err(e) => self.error = Some(e),
                            }
                        }
                    } else if ui.button("Create a key").clicked() {
                        self.generate_key();
                    }
                });
                if self.confirm_key_replace {
                    ui.colored_label(AMBER, "Your friend must use the new key too. Replace it?");
                    ui.horizontal(|ui| {
                        if ui.button("Create and replace").clicked() {
                            self.generate_key();
                        }
                        if ui.button("Keep the current key").clicked() {
                            self.confirm_key_replace = false;
                        }
                    });
                }
                if self.key_copied {
                    hint(ui, "Copied. Send it only through a private, encrypted channel, then clear your clipboard.");
                }
                match key_ok {
                    Ok(k) => {
                        ui.horizontal(|ui| {
                            ui.label("Check code");
                            ui.monospace(config::fingerprint(&k));
                            hint(ui, "compare it with your friend's");
                        });
                    }
                    Err(e) if !self.s.key.trim().is_empty() => {
                        ui.colored_label(RED, e);
                    }
                    Err(_) => {}
                }
            });
        });
        ui.add_space(8.0);
        card(ui, "Chat and secrets", |ui| {
            ui.horizontal(|ui| {
                ui.label("Self-destruct new messages");
                egui::ComboBox::from_id_salt("ttl")
                    .selected_text(TTLS.iter().find(|t| t.0 == self.s.chat_ttl).map_or("Off", |t| t.1))
                    .show_ui(ui, |ui| {
                        for (v, l) in TTLS {
                            ui.selectable_value(&mut self.s.chat_ttl, *v, *l);
                        }
                    });
            });
            ui.horizontal(|ui| {
                ui.label("Copied secrets leave the clipboard after");
                ui.add(egui::DragValue::new(&mut self.s.clip_clear_s).range(5..=600).suffix(" s"));
            });
            hint(
                ui,
                if cfg!(windows) {
                    "Copies are kept out of the Windows clipboard history and cloud clipboard."
                } else {
                    "Copies go through wl-clipboard (marked sensitive where supported) and are removed from cliphist when cleared."
                },
            );
        });
        ui.add_space(8.0);
        card(ui, "How your data is protected", |ui| {
            for line in [
                "Every connection starts a new key exchange: X25519 + ML-KEM-1024 (post-quantum), authenticated with your shared key.",
                "Video, sound and chat are encrypted end to end by archcast (ChaCha20-Poly1305) before they leave this PC; the video also keeps SRT's AES-256 inside.",
                "Nothing is sent before the keys exist. Rotating keys (Chat page) replaces them on both sides and destroys all messages.",
                "No servers in the middle. Tailscale, if you use it, only carries packets that are already encrypted.",
                "Logs live only in encrypted memory and are destroyed on disconnect and when archcast closes.",
                "archcast never needs administrator rights to run.",
            ] {
                hint(ui, line);
            }
        });
    }

    fn settings_logging(&mut self, ui: &mut egui::Ui) {
        card(ui, "Logging", |ui| {
            hint(
                ui,
                "The log is never written to disk. Each line is encrypted in memory with a key that exists only while \
                 archcast runs, and everything is destroyed when a connection ends, when you close archcast, and at \
                 shutdown or restart.",
            );
            ui.horizontal(|ui| {
                ui.label("Show from level");
                egui::ComboBox::from_id_salt("loglevel").selected_text(Level::parse(&self.s.log_level).name()).show_ui(ui, |ui| {
                    for l in Level::ALL {
                        ui.selectable_value(&mut self.s.log_level, l.name().to_string(), l.name());
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Lines kept in memory");
                if ui.add(egui::DragValue::new(&mut self.s.log_max).range(100..=20000)).changed() {
                    self.log.lock().unwrap().set_max(self.s.log_max as usize);
                }
            });
            if ui.button("Destroy the log now").clicked() {
                self.log.lock().unwrap().wipe();
                self.tools_log.lock().unwrap().wipe();
            }
        });
    }

    // ----- Logs

    fn logs(&mut self, ui: &mut egui::Ui) {
        ui.heading(RichText::new("Logs").size(24.0));
        hint(ui, "Encrypted in memory only; destroyed when the connection ends or archcast closes.");
        ui.add_space(6.0);
        let level = Level::parse(&self.s.log_level);
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("logview").selected_text(level.name()).show_ui(ui, |ui| {
                for l in Level::ALL {
                    ui.selectable_value(&mut self.s.log_level, l.name().to_string(), l.name());
                }
            });
            ui.add(egui::TextEdit::singleline(&mut self.log_search).hint_text("search").desired_width(200.0));
            if ui.button("Copy").on_hover_text("Copies the shown lines as plain text to the clipboard").clicked() {
                let q = self.log_search.to_lowercase();
                let all: Vec<String> = self
                    .log
                    .lock()
                    .unwrap()
                    .read(level)
                    .iter()
                    .filter(|e| q.is_empty() || e.text.to_lowercase().contains(&q))
                    .map(|e| format!("{} {:<7} {}", utc(e.at), e.level.name(), e.text.as_str()))
                    .collect();
                ui.ctx().copy_text(all.join("\n"));
            }
            if ui.button("Clear").clicked() {
                self.log.lock().unwrap().wipe();
            }
        });
        ui.add_space(4.0);
        let entries = self.log.lock().unwrap().read(level);
        let q = self.log_search.to_lowercase();
        egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                    if entries.is_empty() {
                        hint(ui, "Nothing yet. Lines appear here while you are connected.");
                    }
                    for e in entries.iter().filter(|e| q.is_empty() || e.text.to_lowercase().contains(&q)) {
                        let color = match e.level {
                            Level::Error => RED,
                            Level::Warn => AMBER,
                            Level::Info => ui.visuals().text_color(),
                            Level::Debug => MUTED,
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.monospace(RichText::new(utc(e.at)).color(MUTED));
                            ui.monospace(RichText::new(e.text.as_str()).color(color));
                        });
                    }
                });
            });
    }

    // ----- Tools

    fn tools(&mut self, ui: &mut egui::Ui) {
        ui.heading(RichText::new("Tools").size(24.0));
        ui.add_space(6.0);
        card(ui, "Checks", |ui| {
            ui.horizontal_wrapped(|ui| {
                let doctor_running = self.doctor.as_mut().is_some_and(Session::running);
                if ui
                    .add_enabled(!doctor_running, egui::Button::new("Check this PC"))
                    .on_hover_text("ffmpeg, screen capture, sound and which GPU encoders work")
                    .clicked()
                {
                    self.tools_log.lock().unwrap().wipe();
                    self.doctor = Session::start(vec!["doctor".into()], "", self.tools_log.clone(), ui.ctx().clone()).ok();
                }
                let nat_running = self.nat_test.as_mut().is_some_and(Session::running);
                if ui
                    .add_enabled(!nat_running, egui::Button::new("Test my connection"))
                    .on_hover_text("Whether your router allows a direct connection (asks public STUN servers which address they see; they only learn your public IP)")
                    .clicked()
                {
                    self.tools_log.lock().unwrap().wipe();
                    let args = vec!["nat-test".into(), "--port".into(), self.s.port.to_string()];
                    self.nat_test = Session::start(args, "", self.tools_log.clone(), ui.ctx().clone()).ok();
                }
                if doctor_running || nat_running {
                    ui.spinner();
                }
                if cfg!(windows) && !crate::ffmpeg_shipped() && ui.button("Install ffmpeg (winget)").clicked() {
                    let r = Command::new("cmd")
                        .args(["/C", "start", "winget", "install", "-e", "--id", "Gyan.FFmpeg", "--accept-source-agreements", "--accept-package-agreements"])
                        .spawn();
                    self.tools_log.lock().unwrap().push(&match r {
                        Ok(_) => "winget opened in a new window; click 'Check this PC' when it finishes".to_string(),
                        Err(e) => format!("could not start winget: {e}"),
                    });
                }
            });
            let entries = self.tools_log.lock().unwrap().read(Level::Debug);
            if !entries.is_empty() {
                egui::Frame::new()
                    .fill(ui.visuals().extreme_bg_color)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(320.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                            for e in &entries {
                                ui.monospace(e.text.as_str());
                            }
                        });
                    });
            }
        });
        ui.add_space(8.0);
        card(ui, "World clock", |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(clock()).monospace().size(20.0));
                hint(
                    ui,
                    "UTC, the same on every PC whatever its time zone. Your friend's archcast must show the same time \
                     within about 2 seconds; if not, turn on automatic time sync.",
                );
            });
            ui.hyperlink_to("Find my public IP", "https://ifconfig.me");
        });
    }

    // ----- About

    fn about(&mut self, ui: &mut egui::Ui) {
        ui.heading(RichText::new("About").size(24.0));
        ui.add_space(6.0);
        card(ui, "", |ui| {
            ui.label(RichText::new(format!("archcast {}", env!("CARGO_PKG_VERSION"))).size(18.0).strong());
            hint(ui, "Direct, end-to-end encrypted screen sharing, sound and chat between two computers. No accounts, no servers in the middle.");
            ui.add_space(6.0);
            self.update_ui(ui);
            ui.add_space(6.0);
            ui.hyperlink_to("Source code and documentation", "https://github.com/Arch-Land/modules-archcast");
        });
    }

    fn update_ui(&mut self, ui: &mut egui::Ui) {
        let running = self.updater.as_mut().is_some_and(Session::running);
        let state = self.updater.as_ref().map(|u| u.live.lock().unwrap().update.clone()).unwrap_or_default();
        ui.horizontal(|ui| {
            if running {
                ui.add_enabled(false, egui::Button::new("Checking…"));
                ui.spinner();
            } else if ui
                .button("Check for updates")
                .on_hover_text("Asks GitHub for the newest release; installed only if it carries the archcast release signature")
                .clicked()
            {
                self.start_updater(ui.ctx(), false);
            }
            let (word, rest) = state.split_once(' ').unwrap_or((state.as_str(), ""));
            match word {
                "uptodate" => pill(ui, "up to date", GREEN),
                "available" if !running => {
                    ui.label(format!("version {rest} is available"));
                    if ui.button("Install update").clicked() {
                        self.start_updater(ui.ctx(), true);
                    }
                }
                "installer" => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close), // the MSI replaces this exe
                "done" => pill(ui, "updated: restart archcast", GREEN),
                "manual" => {
                    ui.label("downloaded and verified: see Logs for the install command");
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
            Err(e) => self.error = Some(format!("Could not start the updater: {e}")),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(500));
        if self.look != (self.s.theme.clone(), self.s.ui_scale) {
            apply_theme(&ctx, &self.s.theme, self.s.ui_scale);
            self.look = (self.s.theme.clone(), self.s.ui_scale);
        }
        self.track_end();
        self.feed_chat();
        self.feed_perf();
        let busy = self.running();

        egui::Panel::left("nav").exact_size(190.0).resizable(false).show(ui, |ui| self.nav(ui));
        self.consent(&ctx);
        egui::CentralPanel::default().show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::symmetric(18, 12)).show(ui, |ui| match self.page {
                Page::Chat => self.chat_page(ui, busy),
                Page::Logs => self.logs(ui),
                page => {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match page {
                        Page::Home => self.home(ui, busy),
                        Page::Settings => self.settings(ui, busy),
                        Page::Tools => self.tools(ui),
                        _ => self.about(ui),
                    });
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
        // closing (also at shutdown, restart or logout): destroy everything kept in memory
        self.chat.reset();
        self.log.lock().unwrap().wipe();
        self.tools_log.lock().unwrap().wipe();
    }
}
