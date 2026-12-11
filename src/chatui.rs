//! The chat panel of the window: end-to-end encrypted messages (optionally self-destructing),
//! shared secrets hidden behind a reveal button, key rotation. The crypto runs in the
//! background process (`chat`); this only shows what it reports and sends what the user types.

use crate::chat::{MAX_LABEL, MAX_SECRET, MAX_TEXT, hex, unhex};
use crate::clipboard;
use eframe::egui;
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

const TTLS: &[(u32, &str)] = &[(0, "Keep"), (30, "30 s"), (300, "5 min"), (3600, "1 hour")];
const MUTED: egui::Color32 = egui::Color32::from_rgb(150, 150, 150);

struct Msg {
    mine: bool,
    id: u64,
    secret: bool,
    label: String,
    body: Zeroizing<String>,
    ttl: u32,
    at: Instant,
    /// Mine only: None while on its way, Some(true) delivered, Some(false) failed.
    delivered: Option<bool>,
    revealed: bool,
}

impl Drop for Msg {
    fn drop(&mut self) {
        self.label.zeroize();
    }
}

pub struct ChatUi {
    msgs: Vec<Msg>,
    ready: bool,
    epoch: u32,
    code: String,
    note: String,
    friend_asks: bool,
    asked: bool,
    input: String,
    ttl: u32,
    secret_mode: bool,
    secret_label: String,
    secret_value: String,
    /// The secret I put on the clipboard, and when.
    copied: Option<(Zeroizing<String>, Instant)>,
    /// A copied secret leaves the clipboard after this long (Settings).
    clip_clear: Duration,
    /// Default self-destruct time for new messages (Settings).
    default_ttl: u32,
    /// Friend's messages not seen yet (shown as a badge).
    unread: usize,
    /// Secrets I sent, by tag, until the session confirms them (the value never comes back).
    pending: Vec<(u64, Zeroizing<String>)>,
    next_tag: u64,
}

impl Default for ChatUi {
    fn default() -> Self {
        ChatUi {
            msgs: Vec::new(),
            ready: false,
            epoch: 0,
            code: String::new(),
            note: String::new(),
            friend_asks: false,
            asked: false,
            input: String::new(),
            ttl: 0,
            secret_mode: false,
            secret_label: String::new(),
            secret_value: String::new(),
            copied: None,
            clip_clear: Duration::from_secs(30),
            default_ttl: 0,
            unread: 0,
            pending: Vec::new(),
            next_tag: 0,
        }
    }
}

fn text(h: &str) -> Zeroizing<String> {
    Zeroizing::new(unhex(h).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default())
}

impl ChatUi {
    /// Settings: default self-destruct time and clipboard clearing delay.
    pub fn configure(&mut self, default_ttl: u32, clip_clear_s: u32) {
        if self.default_ttl != default_ttl {
            self.default_ttl = default_ttl;
            self.ttl = default_ttl;
        }
        self.clip_clear = Duration::from_secs(clip_clear_s.max(5) as u64);
    }

    /// Keys number and safety code while the encrypted channel is up.
    pub fn security(&self) -> Option<(u32, &str)> {
        self.ready.then_some((self.epoch, self.code.as_str()))
    }

    /// Messages from the friend not seen yet; `seen` marks them read.
    pub fn unread(&mut self, seen: bool) -> usize {
        if seen {
            self.unread = 0;
        }
        self.unread
    }

    pub fn friend_asks(&self) -> bool {
        self.friend_asks
    }

    /// One `@chat` line from the background process.
    pub fn feed(&mut self, ev: &str) {
        let w: Vec<&str> = ev.split(' ').collect();
        let num = |i: usize| w.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        match w.first().copied() {
            Some("wipe") => {
                self.msgs.clear(); // Msg zeroizes on drop
                self.ready = false;
                self.friend_asks = false;
                self.asked = false;
                self.epoch = num(1) as u32;
                let why = w.get(2..).map(|x| x.join(" ")).unwrap_or_default();
                self.note = if self.epoch <= 1 { String::new() } else { format!("Chat wiped on both sides: {why}.") };
            }
            Some("ready") => {
                self.ready = true;
                self.epoch = num(1) as u32;
                self.code = w.get(2).unwrap_or(&"").to_string();
            }
            Some("text") if w.len() >= 5 => {
                self.unread += 1;
                self.push(false, num(1), false, String::new(), text(w[4]), num(3) as u32)
            }
            Some("secret") if w.len() >= 6 => {
                self.unread += 1;
                self.push(false, num(1), true, text(w[4]).to_string(), text(w[5]), num(3) as u32)
            }
            Some("mine") if w.len() >= 5 => {
                let secret = w[1] == "secret";
                let (label, body) = if secret {
                    let tag = w.get(5).and_then(|t| t.parse::<u64>().ok());
                    let body = match self.pending.iter().position(|(t, _)| Some(*t) == tag) {
                        Some(i) => self.pending.remove(i).1,
                        None => Zeroizing::new(String::new()),
                    };
                    (text(w[4]).to_string(), body)
                } else {
                    (String::new(), text(w[4]))
                };
                self.push(true, num(2), secret, label, body, num(3) as u32);
            }
            Some("unsent") => {
                let tag = w.get(1).and_then(|t| t.parse::<u64>().ok());
                self.pending.retain(|(t, _)| Some(*t) != tag);
            }
            Some("delivered") | Some("failed") => {
                let ok = w[0] == "delivered";
                if let Some(m) = self.msgs.iter_mut().find(|m| m.mine && m.id == num(1)) {
                    m.delivered = Some(ok);
                }
            }
            Some("asked") => self.friend_asks = true,
            Some("declined") => {
                self.asked = false;
                self.note = "Your friend declined to rotate the keys.".into();
            }
            Some("error") => self.note = w[1..].join(" "),
            _ => {}
        }
    }

    fn push(&mut self, mine: bool, id: u64, secret: bool, label: String, body: Zeroizing<String>, ttl: u32) {
        self.msgs.push(Msg { mine, id, secret, label, body, ttl, at: Instant::now(), delivered: None, revealed: false });
        if self.msgs.len() > 300 {
            self.msgs.remove(0);
        }
    }

    /// The session ended: nothing of the chat survives it.
    pub fn reset(&mut self) {
        let (ttl, clip) = (self.default_ttl, self.clip_clear);
        *self = ChatUi::default(); // the old one zeroizes and clears the clipboard on drop
        self.default_ttl = ttl;
        self.ttl = ttl;
        self.clip_clear = clip;
    }

    /// Takes an expired (or, with `now`, any) copied secret off the clipboard.
    fn auto_clear(&mut self, now: bool) {
        if let Some((v, at)) = &self.copied
            && (now || at.elapsed() >= self.clip_clear) {
                let r = clipboard::clear_secret(v);
                self.note = format!("Clipboard: {r}.");
                self.copied = None;
            }
    }

    /// Drops self-destructed messages.
    fn expire(&mut self) {
        self.msgs.retain(|m| m.ttl == 0 || m.at.elapsed() < Duration::from_secs(m.ttl as u64));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, connected: bool, send: &mut dyn FnMut(&str)) {
        self.expire();
        self.auto_clear(false);
        ui.horizontal(|ui| {
            ui.strong("Chat");
            if self.ready {
                ui.colored_label(egui::Color32::from_rgb(60, 180, 90), "end-to-end encrypted")
                    .on_hover_text("X25519 + ML-KEM-1024 (post-quantum) key exchange, ChaCha20-Poly1305");
            } else if connected {
                ui.weak("setting up encryption… (your friend needs archcast 0.5 or newer)");
            } else {
                ui.weak("available while connected");
            }
        });
        if self.ready {
            ui.horizontal(|ui| {
                ui.weak(format!("Keys #{}  ·  safety code", self.epoch));
                ui.monospace(&self.code).on_hover_text(
                    "Your friend must see the same code. If it differs, someone is in the middle: disconnect.",
                );
            });
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(self.ready, egui::Button::new("Rotate keys"))
                .on_hover_text("New keys now. Destroys every message on both sides; your friend's side is forced to follow.")
                .clicked()
            {
                send("rotate");
            }
            if ui
                .add_enabled(self.ready && !self.asked, egui::Button::new("Ask to rotate"))
                .on_hover_text("Asks your friend; if they accept, keys are rotated and all messages destroyed on both sides.")
                .clicked()
            {
                send("ask-rotate");
                self.asked = true;
                self.note = "Asked your friend to rotate the keys…".into();
            }
            if let Some((_, at)) = &self.copied {
                let left = self.clip_clear.saturating_sub(at.elapsed()).as_secs();
                if ui.button(format!("Clear clipboard ({left} s)")).clicked() {
                    self.auto_clear(true);
                }
            }
            if cfg!(windows)
                && ui
                    .button("Clear clipboard history")
                    .on_hover_text("Clears the whole Windows clipboard history (Win+V), not only archcast's entries")
                    .clicked()
                && let Some(r) = clipboard::clear_history()
            {
                self.note = match r {
                    Ok(()) => "Windows clipboard history cleared.".into(),
                    Err(e) => format!("Could not clear the clipboard history: {e}"),
                };
            }
        });
        if self.friend_asks {
            ui.group(|ui| {
                ui.label("Your friend asks to rotate the keys. This destroys all messages on both sides.");
                ui.horizontal(|ui| {
                    if ui.button("Rotate").clicked() {
                        send("rotate-yes");
                        self.friend_asks = false;
                    }
                    if ui.button("Keep").clicked() {
                        send("rotate-no");
                        self.friend_asks = false;
                    }
                });
            });
        }
        if !self.note.is_empty() {
            ui.colored_label(egui::Color32::from_rgb(220, 170, 40), &self.note);
        }
        ui.separator();

        let input_h = if self.secret_mode { 120.0 } else { 70.0 };
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height((ui.available_height() - input_h).max(80.0))
            .show(ui, |ui| {
                let mut copy: Option<Zeroizing<String>> = None;
                for m in &mut self.msgs {
                    let who = if m.mine { "You" } else { "Friend" };
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(if m.mine { egui::Color32::from_rgb(90, 150, 230) } else { egui::Color32::from_rgb(60, 180, 90) }, who);
                        if m.ttl > 0 {
                            let left = (m.ttl as u64).saturating_sub(m.at.elapsed().as_secs());
                            ui.colored_label(MUTED, format!("self-destructs in {left} s"));
                        }
                        if m.mine {
                            ui.colored_label(MUTED, match m.delivered {
                                None => "sending…",
                                Some(true) => "delivered",
                                Some(false) => "not delivered",
                            });
                        }
                    });
                    if m.secret {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("Secret: {}", if m.label.is_empty() { "secret" } else { &m.label }));
                            if m.revealed {
                                ui.monospace(m.body.as_str());
                            } else {
                                ui.monospace("••••••••");
                            }
                            let eye = if m.revealed { "Hide" } else { "Show" };
                            if ui.small_button(eye).clicked() {
                                m.revealed = !m.revealed;
                            }
                            if ui
                                .small_button("Copy")
                                .on_hover_text("Copies it (kept out of clipboard history) and takes it off the clipboard again after a while (Settings)")
                                .clicked()
                            {
                                copy = Some(m.body.clone());
                            }
                        });
                    } else {
                        ui.label(m.body.as_str());
                    }
                    ui.add_space(4.0);
                }
                if let Some(v) = copy {
                    self.auto_clear(true);
                    match clipboard::copy_secret(&v) {
                        Ok(()) => {
                            self.note = format!("Copied. It leaves the clipboard in {} s (or click Clear clipboard).", self.clip_clear.as_secs());
                            self.copied = Some((v, Instant::now()));
                        }
                        Err(e) => self.note = format!("Could not copy: {e}"),
                    }
                }
            });

        ui.separator();
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.secret_mode, false, "Message");
            ui.selectable_value(&mut self.secret_mode, true, "Secret");
            ui.weak("Self-destruct:");
            egui::ComboBox::from_id_salt("chat-ttl")
                .selected_text(TTLS.iter().find(|t| t.0 == self.ttl).map_or("Keep", |t| t.1))
                .show_ui(ui, |ui| {
                    for (v, l) in TTLS {
                        ui.selectable_value(&mut self.ttl, *v, *l);
                    }
                });
        });
        let enabled = self.ready;
        if self.secret_mode {
            ui.add_enabled(enabled, egui::TextEdit::singleline(&mut self.secret_label).hint_text("what it is (e.g. wifi password)").char_limit(MAX_LABEL));
            let r = ui.add_enabled(enabled, egui::TextEdit::singleline(&mut self.secret_value).password(true).hint_text("the secret").char_limit(MAX_SECRET));
            let go = ui.add_enabled(enabled && !self.secret_value.is_empty(), egui::Button::new("Send secret")).clicked()
                || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if go && !self.secret_value.is_empty() && self.secret_value.len() <= MAX_SECRET && self.secret_label.len() <= MAX_LABEL {
                self.next_tag += 1;
                let tag = self.next_tag;
                self.pending.push((tag, Zeroizing::new(self.secret_value.clone())));
                let line = Zeroizing::new(format!("secret {tag} {} {} {}", self.ttl, hex(self.secret_label.as_bytes()), hex(self.secret_value.as_bytes())));
                send(&line);
                self.secret_value.zeroize();
                self.secret_label.clear();
            }
        } else {
            ui.horizontal(|ui| {
                let r = ui.add_enabled(
                    enabled,
                    egui::TextEdit::singleline(&mut self.input).hint_text("type a message").char_limit(MAX_TEXT).desired_width(ui.available_width() - 60.0),
                );
                let go = ui.add_enabled(enabled, egui::Button::new("Send")).clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if go && !self.input.trim().is_empty() && self.input.len() <= MAX_TEXT {
                    send(&format!("send {} {}", self.ttl, hex(self.input.trim().as_bytes())));
                    self.input.zeroize();
                    r.request_focus();
                }
            });
        }
    }
}

impl Drop for ChatUi {
    fn drop(&mut self) {
        self.auto_clear(true);
        self.secret_value.zeroize();
        self.input.zeroize();
    }
}
