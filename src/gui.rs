//! Small egui front-end. It does not reimplement anything: it starts this same executable in
//! CLI mode (`archcast share|view|doctor --gui-child ...`) as child processes, shows their
//! logs, and stops them by closing their stdin.

use eframe::egui;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOG_LINES: usize = 400;

pub fn run() -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("archcast (closed alpha)")
            .with_app_id("archcast")
            .with_inner_size([620.0, 700.0])
            .with_min_inner_size([480.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "archcast",
        options,
        Box::new(|_cc| Ok(Box::new(App::load()))),
    )
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------------------------
// Settings (plain key=value file in the user's config dir)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
struct Settings {
    peer: String,
    key: String,
    base_port: u16,
    role_a: bool,
    fps: u32,
    bitrate_mbit: u32,
    max_width: u32,
    region: String,
    output: String,
    test_source: bool,
    latency_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            peer: String::new(),
            key: String::new(),
            base_port: 7001,
            role_a: true,
            fps: 30,
            bitrate_mbit: 4,
            max_width: 1920,
            region: String::new(),
            output: String::new(),
            test_source: false,
            latency_ms: 300,
        }
    }
}

fn config_path() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?)
    } else if let Some(x) = env::var_os("XDG_CONFIG_HOME") {
        PathBuf::from(x)
    } else {
        PathBuf::from(env::var_os("HOME")?).join(".config")
    };
    Some(dir.join("archcast").join("settings.txt"))
}

impl Settings {
    fn load() -> Self {
        let mut s = Self::default();
        let Some(text) = config_path().and_then(|p| fs::read_to_string(p).ok()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.to_string();
            match k {
                "peer" => s.peer = v,
                "key" => s.key = v,
                "base_port" => s.base_port = v.parse().unwrap_or(s.base_port),
                "role" => s.role_a = v != "B",
                "fps" => s.fps = v.parse().unwrap_or(s.fps),
                "bitrate_mbit" => s.bitrate_mbit = v.parse().unwrap_or(s.bitrate_mbit),
                "max_width" => s.max_width = v.parse().unwrap_or(s.max_width),
                "region" => s.region = v,
                "output" => s.output = v,
                "test_source" => s.test_source = v == "1",
                "latency_ms" => s.latency_ms = v.parse().unwrap_or(s.latency_ms),
                _ => {}
            }
        }
        s
    }

    fn save(&self) -> io::Result<()> {
        let path = config_path().ok_or_else(|| io::Error::other("no config dir"))?;
        fs::create_dir_all(path.parent().unwrap())?;
        let text = format!(
            "peer={}\nkey={}\nbase_port={}\nrole={}\nfps={}\nbitrate_mbit={}\nmax_width={}\n\
             region={}\noutput={}\ntest_source={}\nlatency_ms={}\n",
            self.peer.trim(),
            self.key,
            self.base_port,
            if self.role_a { "A" } else { "B" },
            self.fps,
            self.bitrate_mbit,
            self.max_width,
            self.region.trim(),
            self.output.trim(),
            if self.test_source { "1" } else { "0" },
            self.latency_ms
        );
        let mut f = fs::File::create(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600)); // contains the key
        }
        f.write_all(text.as_bytes())
    }

    /// Role A shares on base and watches on base+100; role B the other way round.
    fn share_port(&self) -> u16 {
        if self.role_a { self.base_port } else { self.base_port + 100 }
    }
    fn watch_port(&self) -> u16 {
        if self.role_a { self.base_port + 100 } else { self.base_port }
    }

    fn problem(&self) -> Option<&'static str> {
        let n = self.key.chars().count();
        if self.peer.trim().is_empty() {
            Some("Enter your friend's IP address.")
        } else if !(10..=64).contains(&n) {
            Some("The shared key must be 10 to 64 characters (same on both PCs).")
        } else {
            None
        }
    }
}

/// 24 random characters from the OS-seeded hasher keys (no extra crates needed).
fn random_key() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut out = String::new();
    while out.len() < 24 {
        let mut h = RandomState::new().build_hasher();
        h.write_usize(out.len());
        let mut x = h.finish();
        for _ in 0..8 {
            out.push(CHARS[(x % CHARS.len() as u64) as usize] as char);
            x /= CHARS.len() as u64;
        }
    }
    out.truncate(24);
    out
}

// ---------------------------------------------------------------------------------------------
// Child jobs
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Idle,
    Connecting,
    Connected,
    Reconnecting,
    Stopping,
    Ended(bool),
}

struct Shared {
    progress: String,
    status: Status,
}

struct Job {
    child: Child,
    stdin: Option<ChildStdin>,
    shared: Arc<Mutex<Shared>>,
}

impl Job {
    fn start(args: Vec<String>, key: &str, log: Arc<Mutex<VecDeque<String>>>, tag: &'static str,
             ctx: egui::Context) -> io::Result<Self> {
        let exe = env::current_exe()?;
        let mut cmd = crate::hidden_cmd(exe);
        cmd.args(&args)
            .env("ARCHCAST_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let shared = Arc::new(Mutex::new(Shared {
            progress: String::new(),
            status: Status::Connecting,
        }));
        let out: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let err: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        for stream in [out, err] {
            let (shared, log, ctx) = (shared.clone(), log.clone(), ctx.clone());
            thread::spawn(move || pump_lines(stream, tag, shared, log, ctx));
        }
        Ok(Self { stdin: child.stdin.take(), child, shared })
    }

    fn stop(&mut self) {
        self.stdin = None; // closing stdin = graceful stop in the child
        let mut s = self.shared.lock().unwrap();
        if !matches!(s.status, Status::Ended(_)) {
            s.status = Status::Stopping;
        }
    }

    /// Refreshes exit state; returns the current status.
    fn poll(&mut self) -> Status {
        if let Ok(Some(st)) = self.child.try_wait() {
            let mut s = self.shared.lock().unwrap();
            if !matches!(s.status, Status::Ended(_)) {
                // a stop we asked for is not an error, whatever ffmpeg's exit code was
                s.status = Status::Ended(st.success() || s.status == Status::Stopping);
                s.progress.clear();
            }
        }
        self.shared.lock().unwrap().status
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stdin = None;
    }
}

/// Splits child output on \n and \r (ffmpeg progress uses \r), sorts progress vs. log lines and
/// updates the job status from the link messages.
fn pump_lines(mut r: Box<dyn Read + Send>, tag: &str, shared: Arc<Mutex<Shared>>,
              log: Arc<Mutex<VecDeque<String>>>, ctx: egui::Context) {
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
            let text = String::from_utf8_lossy(&line).trim().to_string();
            line.clear();
            if text.is_empty() {
                continue;
            }
            let mut s = shared.lock().unwrap();
            if text.starts_with("frame=") || text.starts_with("size=") {
                s.progress = text;
                continue;
            }
            if text.contains("direct path OPEN") {
                s.status = Status::Connected;
            } else if text.contains("link lost") {
                s.status = Status::Reconnecting;
            }
            drop(s);
            let mut l = log.lock().unwrap();
            l.push_back(if text.starts_with('[') { text } else { format!("[{tag}] {text}") });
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
    share: Option<Job>,
    watch: Option<Job>,
    doctor: Option<Job>,
    log: Arc<Mutex<VecDeque<String>>>,
    error: Option<String>,
}

impl App {
    fn load() -> Self {
        // Portable build: unpack the embedded ffmpeg in the background right away, so the first
        // Start click doesn't wait for it.
        if cfg!(feature = "bundle-ffmpeg") {
            thread::spawn(|| crate::tool("ffmpeg"));
        }
        let s = Settings::load();
        Self {
            saved: s.clone(),
            s,
            show_key: false,
            share: None,
            watch: None,
            doctor: None,
            log: Arc::new(Mutex::new(VecDeque::new())),
            error: None,
        }
    }

    fn note(&self, text: impl Into<String>) {
        self.log.lock().unwrap().push_back(text.into());
    }

    fn common_args(&self, port: u16) -> Vec<String> {
        vec![
            "--gui-child".into(),
            "--peer".into(), self.s.peer.trim().to_string(),
            "--port".into(), port.to_string(),
            "--latency".into(), self.s.latency_ms.to_string(),
        ]
    }

    fn start_share(&mut self, ctx: &egui::Context) {
        let mut a = vec!["share".to_string()];
        a.extend(self.common_args(self.s.share_port()));
        a.extend([
            "--fps".into(), self.s.fps.to_string(),
            "--bitrate".into(), format!("{}M", self.s.bitrate_mbit),
            "--max-width".into(), self.s.max_width.to_string(),
        ]);
        if self.s.test_source {
            a.push("--test-source".into());
        }
        if cfg!(windows) && !self.s.region.trim().is_empty() {
            a.extend(["--region".into(), self.s.region.trim().to_string()]);
        }
        if !cfg!(windows) && !self.s.output.trim().is_empty() {
            a.extend(["--output".into(), self.s.output.trim().to_string()]);
        }
        self.share = self.spawn(a, "share", ctx);
    }

    fn start_watch(&mut self, ctx: &egui::Context) {
        let mut a = vec!["view".to_string()];
        a.extend(self.common_args(self.s.watch_port()));
        self.watch = self.spawn(a, "watch", ctx);
    }

    fn spawn(&mut self, args: Vec<String>, tag: &'static str, ctx: &egui::Context) -> Option<Job> {
        self.persist();
        match Job::start(args, &self.s.key, self.log.clone(), tag, ctx.clone()) {
            Ok(j) => Some(j),
            Err(e) => {
                self.error = Some(format!("could not start {tag}: {e}"));
                None
            }
        }
    }

    fn persist(&mut self) {
        if self.s != self.saved {
            match self.s.save() {
                Ok(()) => self.saved = self.s.clone(),
                Err(e) => self.note(format!("[gui] could not save settings: {e}")),
            }
        }
    }

    fn connection_ui(&mut self, ui: &mut egui::Ui) {
        let busy = self.share.is_some() || self.watch.is_some();
        ui.add_enabled_ui(!busy, |ui| {
            egui::Grid::new("conn").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Friend's IP");
                ui.add(egui::TextEdit::singleline(&mut self.s.peer)
                    .hint_text("e.g. 203.0.113.7 (public IP, or Tailscale IP)")
                    .desired_width(f32::INFINITY));
                ui.end_row();

                ui.label("Shared key");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.s.key)
                        .password(!self.show_key)
                        .hint_text("10-64 chars, identical on both PCs")
                        .desired_width(260.0));
                    ui.checkbox(&mut self.show_key, "show");
                    if ui.button("Generate").on_hover_text("New random key: send it to your friend privately").clicked() {
                        self.s.key = random_key();
                        self.show_key = true;
                    }
                    if ui.button("Copy").clicked() {
                        ui.ctx().copy_text(self.s.key.clone());
                    }
                });
                ui.end_row();

                ui.label("Role");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.s.role_a, true, "A");
                    ui.radio_value(&mut self.s.role_a, false, "B");
                    ui.weak("one of you picks A, the other B");
                });
                ui.end_row();

                ui.label("Base port");
                ui.horizontal(|ui| {
                    ui.add(egui::DragValue::new(&mut self.s.base_port).range(1024..=65000));
                    ui.weak(format!(
                        "you send on UDP {}-{}, receive on {}-{}",
                        self.s.share_port(), self.s.share_port() + 7,
                        self.s.watch_port(), self.s.watch_port() + 7
                    ));
                });
                ui.end_row();
            });
        });
        ui.horizontal(|ui| {
            ui.weak("Your clock (UTC):");
            ui.monospace(clock());
            ui.weak("must match your friend's within ~2 s.");
            ui.hyperlink_to("Find my public IP", "https://ifconfig.me");
        });
    }

    fn share_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Share my screen");
        let running = self.share.is_some();
        ui.add_enabled_ui(!running, |ui| {
            egui::Grid::new("share").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                ui.label("FPS");
                ui.add(egui::DragValue::new(&mut self.s.fps).range(5..=60));
                ui.end_row();
                ui.label("Max bitrate");
                ui.add(egui::DragValue::new(&mut self.s.bitrate_mbit).range(1..=50).suffix(" Mbit/s"));
                ui.end_row();
                ui.label("Max width");
                ui.add(egui::DragValue::new(&mut self.s.max_width).range(640..=3840).suffix(" px"));
                ui.end_row();
                if cfg!(windows) {
                    ui.label("Region");
                    ui.add(egui::TextEdit::singleline(&mut self.s.region)
                        .hint_text("all monitors, or 1920x1080+0+0").desired_width(160.0));
                } else {
                    ui.label("Monitor");
                    ui.add(egui::TextEdit::singleline(&mut self.s.output)
                        .hint_text("e.g. DP-1 (hyprctl monitors)").desired_width(160.0));
                }
                ui.end_row();
            });
            ui.checkbox(&mut self.s.test_source, "Send test pattern instead of screen");
        });
        let ctx = ui.ctx().clone();
        if job_controls(ui, &mut self.share, "Start sharing", "Stop sharing", self.s.problem()) {
            self.start_share(&ctx);
        }
    }

    fn watch_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Watch friend's screen");
        ui.add_enabled_ui(self.watch.is_none(), |ui| {
            ui.horizontal(|ui| {
                ui.label("Buffer");
                ui.add(egui::DragValue::new(&mut self.s.latency_ms).range(80..=3000).suffix(" ms"))
                    .on_hover_text("Higher = smoother on bad connections, more delay");
            });
        });
        ui.weak("The video opens in its own window.");
        let ctx = ui.ctx().clone();
        if job_controls(ui, &mut self.watch, "Start watching", "Stop watching", self.s.problem()) {
            self.start_watch(&ctx);
        }
    }
}

/// Start/Stop button + status line. Returns true when "start" was clicked.
fn job_controls(ui: &mut egui::Ui, job: &mut Option<Job>, start: &str, stop: &str,
                problem: Option<&str>) -> bool {
    let mut start_clicked = false;
    let status = job.as_mut().map(|j| j.poll()).unwrap_or(Status::Idle);
    ui.horizontal(|ui| match status {
        Status::Idle | Status::Ended(_) => {
            let b = ui.add_enabled(problem.is_none(), egui::Button::new(start));
            if let Some(p) = problem {
                b.on_disabled_hover_text(p);
            } else if b.clicked() {
                start_clicked = true;
            }
        }
        Status::Stopping => {
            ui.add_enabled(false, egui::Button::new("Stopping..."));
        }
        _ => {
            if ui.button(stop).clicked() {
                if let Some(j) = job.as_mut() {
                    j.stop();
                }
            }
        }
    });
    let (text, color) = match status {
        Status::Idle => ("not running", egui::Color32::GRAY),
        Status::Connecting => ("connecting to friend... (can take up to 30 s)", egui::Color32::from_rgb(220, 170, 40)),
        Status::Connected => ("connected (direct P2P, encrypted)", egui::Color32::from_rgb(60, 180, 90)),
        Status::Reconnecting => ("connection lost, reconnecting...", egui::Color32::from_rgb(220, 120, 40)),
        Status::Stopping => ("stopping...", egui::Color32::GRAY),
        Status::Ended(true) => ("ended", egui::Color32::GRAY),
        Status::Ended(false) => ("stopped with an error (see log)", egui::Color32::from_rgb(220, 70, 70)),
    };
    ui.colored_label(color, text);
    if let Some(j) = job.as_ref() {
        let p = j.shared.lock().unwrap().progress.clone();
        if !p.is_empty() {
            ui.small(p);
        }
    }
    if start_clicked {
        *job = None;
    }
    start_clicked
}

fn clock() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    format!("{:02}:{:02}:{:02}", (t / 3600) % 24, (t / 60) % 60, t % 60)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.ctx().request_repaint_after(Duration::from_millis(500)); // clock + child status

        egui::Panel::bottom("log").resizable(true).default_size(200.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Log");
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

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("archcast");
                    ui.weak("closed alpha: direct, encrypted, two people only");
                });
                ui.separator();
                self.connection_ui(ui);
                ui.separator();
                ui.columns(2, |cols| {
                    self.share_ui(&mut cols[0]);
                    self.watch_ui(&mut cols[1]);
                });
                ui.separator();
                ui.horizontal(|ui| {
                    let doctor_running = self.doctor.as_mut().is_some_and(|j| !matches!(j.poll(), Status::Ended(_)));
                    if ui.add_enabled(!doctor_running, egui::Button::new("Check tools")).clicked() {
                        let ctx = ui.ctx().clone();
                        self.doctor = Job::start(vec!["doctor".into()], "", self.log.clone(), "check", ctx).ok();
                    }
                    if cfg!(windows) && crate::ffmpeg_shipped() {
                        ui.weak("ffmpeg included");
                    }
                    if cfg!(windows) && !crate::ffmpeg_shipped() && ui.button("Install ffmpeg (winget)")
                        .on_hover_text("Runs: winget install -e --id Gyan.FFmpeg").clicked()
                    {
                        let r = Command::new("cmd")
                            .args(["/C", "start", "winget", "install", "-e", "--id", "Gyan.FFmpeg",
                                   "--accept-source-agreements", "--accept-package-agreements"])
                            .spawn();
                        self.note(match r {
                            Ok(_) => "[gui] winget opened in a new window; click 'Check tools' when it finishes".to_string(),
                            Err(e) => format!("[gui] could not start winget: {e}"),
                        });
                    }
                    if !cfg!(windows) {
                        ui.weak("needs: ffmpeg, wf-recorder (to share)");
                    }
                });
                if let Some(e) = self.error.clone() {
                    ui.colored_label(egui::Color32::from_rgb(220, 70, 70), e);
                }
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist();
        for j in [&mut self.share, &mut self.watch].into_iter().flatten() {
            j.stop();
        }
    }
}
