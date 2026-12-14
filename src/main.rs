// Windows: a GUI program, so double-clicking never opens a console window. From a terminal the
// CLI attaches to that terminal's console (see proc::attach_parent_console).
#![cfg_attr(windows, windows_subsystem = "windows")]
//! archcast: direct peer-to-peer screen sharing between two people. No servers, no relays.
//!
//! * `link`:   UDP hole punching + authenticated two-channel forwarder (see link.rs)
//! * `media`:  capture, hardware/CPU encoding, playback via ffmpeg/ffplay (+ wf-recorder)
//! * `audio`:  sharing the computer's sound (PulseAudio/PipeWire monitor, WASAPI loopback)
//! * `config`: settings shared with the GUI, the shared key and what is derived from it
//! * `proc`:   external tools and child processes
//! * `update`: signed in-place updates from the GitHub Releases
//! * `gui`:    egui front-end; it runs this same program as `connect --gui-child`

mod audio;
mod chat;
mod chatui;
mod clipboard;
mod config;
mod control;
mod gui;
mod link;
mod media;
mod nat;
mod perf;
mod plugin;
mod tailkey;
mod voice;
mod proc;
mod seclog;
mod sound;
mod source;
mod tailscale;
mod timesync;
mod update;

use config::Settings;
use link::{FLAG_SHARE, FLAG_VIEW, Link, LinkCfg};
use media::MediaOpts;
use std::env;
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub use proc::{ffmpeg_shipped, hidden_cmd, tool};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
archcast - direct, encrypted P2P screen sharing between two people

USAGE:
  archcast                         open the window (GUI)
  archcast connect [IP]            share my screen AND watch my friend's (two-way)
  archcast share   [IP]            only share my screen
  archcast view    [IP]            only watch my friend's screen
  archcast record  [IP] [--out FILE]   save my friend's stream to a file
  archcast key new                 make a new random shared key and save it
  archcast key set [KEY]           save the key my friend sent me (asks if KEY is omitted)
  archcast key show                show the saved key and its check code
  archcast doctor                  check tools, GPU encoders, clock
  archcast check [PROFILE]         measure which quality profiles this PC can encode/decode
  archcast sources [--check SPEC]  list what can be shared (or test one choice now)
  archcast sounds                  list the sounds I can share (for --audio-from)
  archcast clock                   compare this PC's clock with trusted HTTPS time
  archcast nat-test [--port N]     test what my router does (can a direct connection work?)
  archcast tailscale [status|setup|login]   check / install / log in to Tailscale
  archcast update [--check]        install the newest release in place (signature-checked)
  archcast plugins [list|available|install NAME|enable NAME|disable NAME|remove NAME]
                                   opt-in plugins, signed like updates (gamemode, tailscale)
  archcast tailnet-key send IP | receive   tailscale plugin: make a new shared key with a
                                   tailnet device (both compare the check code)
  archcast --version

  IP = my friend's public IP (or LAN/Tailscale IP). Omitted: the last one used.

FIRST TIME (once):
  1. both:  archcast key new        -> send your key to the friend privately
  2. agree on ONE of the two keys; both: archcast key set   (paste it)
  3. both:  archcast key show       -> the check codes must be equal
THEN:     archcast connect FRIEND_IP

OPTIONS (default: from the settings file, which the GUI also uses):
  --port N          base UDP port, same on both sides (default 7001; uses N..N+7)
  --fps N           frames per second, 1..240 (default 30)
  --bitrate RATE    max video bitrate, up to 250M (default 4M)
  --max-width N     downscale if wider (default 1920; 3840 = 4K)
  --encoder E       auto | cpu | nvenc | qsv | amf | vaapi (default auto: GPU if it works)
  --codec C         h264 | hevc | av1 (default h264; hevc/av1 need half the bitrate)
  --monitor S       what to share (see `archcast sources`): auto, monitor:NAME (Linux DP-1,
                    Windows 0/1/...), window:ID, workspace:N, app:NAME, tab:APP:TITLE,
                    follow-cursor, follow-focus, none (sound only)
  --region WxH+X+Y  Windows: share only this rectangle of the desktop
  --test-source     send a test pattern (and a beep) instead of the screen
  --no-audio        share/connect: don't send sound (default: send it)
  --audio-from L    which sounds, joined by |: system, mic, app:NAME, stream:APP:TITLE
                    (default system = everything I hear; see `archcast sounds`)
  --audio-exclude L apps kept out of everything I hear, joined by | (default: Discord,
                    TeamSpeak, Mumble, Zoom, Teams, ... so a friend in your voice call doesn't
                    hear themselves; archcast's own players are always kept out)
  --no-audio-isolation  share everything I hear, voice chat apps included
  --no-share / --no-view   connect: start with sharing / watching off
  --voice           start with voice chat on (my microphone, end-to-end encrypted)
  --no-time-check   don't compare my clock with GitHub's HTTPS time before connecting
  --upnp            ask my router (UPnP) to forward the UDP ports while connected
  --latency MS|auto video buffer for retransmissions (default auto: ~4x the measured round trip
                    + 160 ms, min 240 ms; set e.g. 600 if the video still stutters)
  --out FILE        record: output file (default archcast-<time>.mkv)
  --seconds N       share: quit N seconds after the stream started (tests)
  --bind IP         local IP to bind (same-PC tests)
  --key KEY         use this key instead of the saved one (or env ARCHCAST_KEY)

Both PCs' clocks must be in sync (normal internet time is fine).
Debug: set ARCHCAST_DEBUG=1 to print the ffmpeg commands.
";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Connect,
    Share,
    View,
    Record,
}

#[derive(Debug)]
struct Run {
    mode: Mode,
    peer: Option<String>,
    s: Settings,
    seconds: Option<u64>,
    out: Option<String>,
    bind: Option<IpAddr>,
    gui_child: bool,
    voice: bool,
    no_share: bool,
    no_view: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        return match gui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("GUI failed to start: {e}\n\n{USAGE}");
                ExitCode::FAILURE
            }
        };
    };
    #[cfg(windows)]
    proc::attach_parent_console();
    update::cleanup_after_update();
    let rest = &args[1..];
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        "-V" | "--version" | "version" => {
            println!("archcast {VERSION}");
            ExitCode::SUCCESS
        }
        "doctor" => exit(doctor()),
        "check" => {
            let only = args.get(1).filter(|a| !a.starts_with('-')).cloned();
            if let Some(k) = &only
                && perf::find(k).is_none() {
                exit(Err(format!("unknown profile '{k}'. Profiles: {}", perf::PROFILES.iter().map(|p| p.key).collect::<Vec<_>>().join(", "))))
            } else {
                proc::install_signal_handler();
                if args.iter().any(|a| a == "--gui-child") {
                    proc::set_gui_child();
                    // the window closed (stdin ends): stop measuring
                    thread::spawn(|| {
                        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
                        proc::request_stop();
                    });
                }
                let enc = Settings::load().encoder;
                let caps = perf::check(only.as_deref(), &enc);
                let me = caps.clone();
                match perf::recommend(&me, Some(&caps), None) {
                    Some(p) => eprintln!("[check] best profile for this PC (as sharer and viewer, connection not measured): {}", p.name),
                    None => eprintln!("[check] no profile runs smoothly here; try a lower frame rate"),
                }
                proc::event("perf", &format!("caps {}", chat::hex(caps.to_text().as_bytes())));
                exit(Ok(()))
            }
        }
        "clock" => {
            clock_check();
            exit(Ok(()))
        }
        "nat-test" => exit(nat_test_cmd(rest)),
        "sources" if rest.first().is_some_and(|a| a == "--check") => {
            let spec = rest.get(1).cloned().unwrap_or_default();
            match source::resolve(&source::Source::parse(&spec)) {
                Ok(t) => {
                    println!("{spec}: would share {}", t.label());
                    ExitCode::SUCCESS
                }
                Err(e) => exit(Err(format!("{spec}: {e}"))),
            }
        }
        "sounds" => {
            for p in sound::choices() {
                println!("{:<40} {}", p.spec(), p.label());
            }
            ExitCode::SUCCESS
        }
        "sources" => {
            for c in source::list() {
                println!("{:<28} {}", c.spec, c.label);
            }
            if let Some(h) = source::permission_hint() {
                eprintln!("\n{h}");
            }
            ExitCode::SUCCESS
        }
        "tailscale" => exit(tailscale_cmd(rest)),
        "key" => exit(key_cmd(rest)),
        "update" => exit(update_cmd(rest)),
        "plugins" | "plugin" => exit(plugin_cmd(rest)),
        "tailnet-key" => exit(tailnet_key_cmd(rest)),
        "connect" | "share" | "view" | "record" => {
            let mode = match cmd.as_str() {
                "connect" => Mode::Connect,
                "share" => Mode::Share,
                "view" => Mode::View,
                _ => Mode::Record,
            };
            match parse(mode, rest, Settings::load()) {
                Ok(r) => exit(run(r)),
                Err(e) => {
                    eprintln!("error: {e}\n(see `archcast --help`)");
                    ExitCode::from(2)
                }
            }
        }
        other => {
            eprintln!("unknown command '{other}'\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn exit(r: Result<(), String>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse(mode: Mode, args: &[String], mut s: Settings) -> Result<Run, String> {
    let mut r = Run { mode, peer: None, s: Settings::default(), seconds: None, out: None, bind: None, gui_child: false, voice: false, no_share: false, no_view: false };
    if let Ok(k) = env::var("ARCHCAST_KEY")
        && !k.trim().is_empty() {
            s.key = k;
        }
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--peer" => r.peer = Some(val(a)?),
            "--port" => s.port = num(&val(a)?, a)?,
            "--key" => s.key = val(a)?,
            "--latency" => {
                let v = val(a)?;
                s.latency_ms = if v == "auto" { 0 } else { num(&v, a)? };
            }
            "--bind" => r.bind = Some(num(&val(a)?, a)?),
            "--fps" => s.fps = num(&val(a)?, a)?,
            "--bitrate" => {
                let b = val(a)?;
                let mbit = b.trim_end_matches(['M', 'm']).parse::<u32>().map_err(|_| format!("--bitrate: use e.g. 4M, not '{b}'"))?;
                s.bitrate_mbit = mbit;
            }
            "--max-width" => s.max_width = num(&val(a)?, a)?,
            "--encoder" => s.encoder = val(a)?,
            "--codec" => {
                let v = val(a)?;
                if !["h264", "hevc", "h265", "av1"].contains(&v.to_ascii_lowercase().as_str()) {
                    return Err(format!("--codec: use h264, hevc or av1, not '{v}'"));
                }
                s.codec = media::Codec::parse(&v).key().into();
            }
            "--monitor" | "--output" | "--source" => s.monitor = val(a)?,
            "--region" => s.region = val(a)?,
            "--test-source" => s.test_source = true,
            "--no-audio" => s.audio = false,
            "--audio-from" => s.audio_from = crate::sound::to_text(&crate::sound::parse_list(&val(a)?)),
            "--audio-exclude" => {
                s.audio_exclude = audio::exclude_list(&val(a)?).join("|");
                s.audio_isolate = true;
            }
            "--no-audio-isolation" => s.audio_isolate = false,
            "--upnp" => s.upnp = true,
            "--no-time-check" => s.time_sync = false,
            "--voice" => r.voice = true,
            "--seconds" => r.seconds = Some(num(&val(a)?, a)?),
            "--out" => r.out = Some(val(a)?),
            "--gui-child" => r.gui_child = true,
            "--no-share" => r.no_share = true,
            "--no-view" => r.no_view = true,
            x if x.starts_with('-') => return Err(format!("unknown option '{x}'")),
            x if r.peer.is_none() => r.peer = Some(x.to_string()),
            x => return Err(format!("unexpected argument '{x}'")),
        }
    }
    if !(1..=media::MAX_FPS).contains(&s.fps) {
        return Err(format!("--fps must be 1..{}", media::MAX_FPS));
    }
    if !(1..=media::MAX_MBIT).contains(&s.bitrate_mbit) {
        return Err(format!("--bitrate must be 1M..{}M", media::MAX_MBIT));
    }
    if !(320..=7680).contains(&s.max_width) {
        return Err("--max-width must be 320..7680".into());
    }
    if !(1024..=65000).contains(&s.port) {
        return Err("--port must be 1024..65000".into());
    }
    s.key = config::check_key(&s.key)?;
    if r.peer.is_none() && !s.peer.trim().is_empty() {
        r.peer = Some(s.peer.trim().to_string());
    }
    if r.peer.is_none() {
        return Err("give your friend's IP: archcast connect FRIEND_IP".into());
    }
    if mode == Mode::Record && r.out.is_none() {
        r.out = Some(format!("archcast-{}.mkv", link::unix_now().as_secs()));
    }
    r.s = s;
    Ok(r)
}

fn num<T: std::str::FromStr>(s: &str, name: &str) -> Result<T, String> {
    s.parse().map_err(|_| format!("{name}: '{s}' is not valid"))
}

fn resolve(host: &str, port: u16) -> Result<IpAddr, String> {
    (host.trim(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve '{host}': {e}"))?
        .next()
        .map(|a| a.ip())
        .ok_or_else(|| format!("cannot resolve '{host}'"))
}

fn run(r: Run) -> Result<(), String> {
    proc::install_signal_handler();
    if r.gui_child {
        proc::set_gui_child();
    }
    let host = r.peer.clone().expect("checked in parse");
    let peer_ip = resolve(&host, r.s.port)?;

    // Remember the friend's IP for next time (CLI only; the GUI saves its own settings).
    if !r.gui_child && r.s.peer.trim() != host.trim() {
        let mut saved = Settings::load();
        if saved.peer.trim() != host.trim() {
            saved.peer = host.trim().to_string();
            let _ = saved.save();
        }
    }

    let s = &r.s;
    let (share, view) = match r.mode {
        Mode::Connect => (!r.no_share, !r.no_view),
        Mode::Share => (true, false),
        Mode::View | Mode::Record => (false, true),
    };
    let flags = if share { FLAG_SHARE } else { 0 } | if view { FLAG_VIEW } else { 0 };
    let m = MediaOpts {
        fps: s.fps,
        bitrate: format!("{}M", s.bitrate_mbit),
        max_width: s.max_width,
        monitor: Some(s.monitor.clone()).filter(|x| !x.trim().is_empty()),
        region: Some(s.region.clone()).filter(|x| !x.trim().is_empty()),
        encoder: s.encoder.clone(),
        codec: media::Codec::parse(&s.codec),
        test_source: s.test_source,
        latency_ms: s.latency_ms,
        gamemode: plugin::has(&s.plugins, "gamemode"),
        seconds: r.seconds,
        srt_pass: config::srt_passphrase(&s.key),
        record_to: r.out.clone().filter(|_| r.mode == Mode::Record),
        audio: s.audio,
        audio_from: s.audio_from.clone(),
        audio_isolate: s.audio_isolate,
        audio_exclude: s.audio_exclude.clone(),
    };
    eprintln!(
        "[archcast] {VERSION}: {} with {peer_ip} (key check code {})",
        match (share, view) {
            (true, true) => "sharing and watching",
            (true, false) => "sharing",
            _ if r.mode == Mode::Record => "recording",
            _ => "watching",
        },
        config::fingerprint(&s.key)
    );

    if s.time_sync && !s.test_source {
        clock_check();
    }

    // Opt-in: the router forwards the link's ports while we run (IPv4 only; IPv6 has no NAT).
    let port_map = (s.upnp && peer_ip.is_ipv4()).then(|| nat::PortMap::open(s.port, link::PORT_SLOTS, r.bind));
    let link = Link::start(LinkCfg { peer_ip, base_port: s.port, bind: r.bind, key: s.key.clone() }, flags)
        .map_err(|e| format!("cannot open the network link: {e}"))?;
    let (chat_tx, chat_cmds) = mpsc::channel::<String>();
    let (ctl_tx, ctl_cmds) = mpsc::channel::<String>();
    let (voice_tx, voice_cmds) = mpsc::channel::<String>();
    if r.voice {
        let _ = voice_tx.send("on".into());
    }
    let commands = r.gui_child.then(|| gui_commands(chat_tx, ctl_tx, voice_tx));

    let mut recorded = false;
    thread::scope(|sc| {
        let sharer = (share || r.gui_child).then(|| sc.spawn(|| media::share_loop(&link, &m)));
        let viewer = (view || r.gui_child).then(|| sc.spawn(|| media::view_loop(&link, &m)));
        // always: the post-quantum key exchange that also keys the video and sound
        let (link_ref, key) = (&link, s.key.clone());
        sc.spawn(move || session_loop(link_ref, &key, chat_cmds));
        sc.spawn(move || control::control_loop(link_ref, ctl_cmds));
        sc.spawn(move || voice::voice_loop(link_ref, voice_cmds));
        // CLI: quit once there is nothing left to do (record finished, video window closed in
        // `view` mode). GUI child: until the GUI says stop.
        loop {
            if proc::stopping() {
                break;
            }
            for (flag, on) in commands.iter().flat_map(|c| c.try_iter()) {
                link.set_flag(flag, on);
            }
            if viewer.as_ref().is_some_and(|v| v.is_finished()) && r.mode == Mode::Record {
                break;
            }
            if !r.gui_child && link.flags() & (FLAG_SHARE | FLAG_VIEW) == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        proc::request_stop();
        if let Some(t) = sharer {
            let _ = t.join();
        }
        if let Some(t) = viewer {
            recorded = t.join().unwrap_or(false);
        }
    });
    link.close();
    drop(port_map);
    eprintln!("[archcast] stopped");
    if r.mode == Mode::Record && !recorded {
        return Err("nothing was recorded".into());
    }
    Ok(())
}

/// Compares this PC's clock with trusted HTTPS time; corrects archcast's own time if it is off.
fn clock_check() {
    match timesync::reference_offset() {
        Ok((off, unc)) => {
            timesync::set_correction(off);
            if timesync::correction_ms() != 0 {
                eprintln!(
                    "[clock] this PC's clock is {} (checked over HTTPS, +/- {} ms); archcast uses the corrected time",
                    timesync::describe(off),
                    unc
                );
            } else {
                eprintln!("[clock] this PC's clock is in sync (checked over HTTPS, +/- {unc} ms)");
            }
            proc::event("clock", &format!("{off} {unc}"));
        }
        Err(e) => {
            eprintln!("[clock] could not check the time ({e}); using this PC's clock as it is");
            proc::event("clock", "unknown");
        }
    }
}

/// GUI child: the GUI writes "share on|off" / "view on|off" lines to our stdin; closing stdin
/// (Disconnect button, GUI exit or crash) stops everything.
fn gui_commands(chat: mpsc::Sender<String>, ctl: mpsc::Sender<String>, voice: mpsc::Sender<String>) -> mpsc::Receiver<(u8, bool)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let cmd = match line.trim() {
                "share on" => (FLAG_SHARE, true),
                "share off" => (FLAG_SHARE, false),
                "view on" => (FLAG_VIEW, true),
                "view off" => (FLAG_VIEW, false),
                "share allow" => {
                    media::set_consent(true);
                    continue;
                }
                "share deny" => {
                    media::set_consent(false);
                    continue;
                }
                l if l.starts_with("chat ") => {
                    let _ = chat.send(l["chat ".len()..].to_string());
                    continue;
                }
                l if l.starts_with("ctl ") => {
                    let _ = ctl.send(l["ctl ".len()..].to_string());
                    continue;
                }
                l if l.starts_with("voice ") => {
                    let _ = voice.send(l["voice ".len()..].to_string());
                    continue;
                }
                l if l.starts_with("source ") => {
                    media::set_source(&l["source ".len()..]);
                    continue;
                }
                _ => continue,
            };
            if tx.send(cmd).is_err() {
                return;
            }
        }
        proc::request_stop();
    });
    rx
}

/// The end-to-end session: post-quantum key exchange (keys for the video, sound and chat) and,
/// for the GUI, the encrypted chat. Commands from the GUI (text is hex):
/// `send <ttl> <hex>`, `secret <tag> <ttl> <hexlabel> <hexvalue>` (only the tag comes back), `rotate`, `ask-rotate`,
/// `rotate-yes`, `rotate-no`. Reports `@chat ...` lines to the GUI only (never to a log).
fn session_loop(link: &Link, key: &str, cmds: mpsc::Receiver<String>) {
    use chat::{Out, hex, unhex};
    let rx = link.chat_rx();
    let mut c = chat::Chat::new(key);
    while !proc::stopping() {
        let mut out = Vec::new();
        let open = link.peer().open;
        while let Ok(p) = rx.try_recv() {
            c.on_packet(&p, &mut out);
        }
        while let Ok(cmd) = cmds.try_recv() {
            let mut w = cmd.split(' ');
            let ttl = |x: Option<&str>| x.and_then(|t| t.parse::<u32>().ok()).unwrap_or(0).min(7 * 86400);
            let sent = match w.next() {
                Some("send") => {
                    let t = ttl(w.next());
                    let text = w.next().and_then(unhex).and_then(|b| String::from_utf8(b).ok());
                    text.and_then(|x| c.send_text(&x, t, &mut out).map(|id| format!("mine text {id} {t} {}", hex(x.as_bytes()))))
                }
                Some("secret") => {
                    // The window keeps the value it sent; only a tag comes back, never the secret.
                    let tag = w.next().filter(|x| x.len() <= 16 && x.bytes().all(|b| b.is_ascii_digit())).unwrap_or("0");
                    let t = ttl(w.next());
                    let label = w.next().and_then(unhex).and_then(|b| String::from_utf8(b).ok());
                    let value = w.next().and_then(unhex).map(zeroize::Zeroizing::new);
                    let id = c.next_message_id();
                    let sent = match (&label, value) {
                        (Some(l), Some(v)) => c.send_secret(l, &v, t, &mut out),
                        _ => false,
                    };
                    match (sent, label) {
                        (true, Some(l)) => Some(format!("mine secret {id} {t} {} {tag}", hex(l.as_bytes()))),
                        _ => {
                            proc::event("chat", &format!("unsent {tag}"));
                            None
                        }
                    }
                }
                Some("rotate") => {
                    c.rotate(&mut out);
                    Some(String::new())
                }
                Some("ask-rotate") => c.ask_rotation(&mut out).then(String::new),
                Some("rotate-yes") => {
                    c.answer_rotation(true, &mut out);
                    Some(String::new())
                }
                Some("rotate-no") => {
                    c.answer_rotation(false, &mut out);
                    Some(String::new())
                }
                _ => Some(String::new()),
            };
            match sent {
                Some(e) if !e.is_empty() => proc::event("chat", &e),
                Some(_) => {}
                None => proc::event("chat", "error not sent: the encrypted channel is not ready yet (or the message is too long)"),
            }
        }
        if open {
            c.tick(&mut out);
        }
        for o in out {
            match o {
                Out::Packet(p) => chat::split(p).iter().for_each(|f| link.send_chat(f)),
                Out::Event(e) => {
                    if e.starts_with("wipe ") {
                        link.clear_keys(); // old keys destroyed; video pauses until the new ones
                    } else if let Some(rest) = e.strip_prefix("ready ") {
                        eprintln!("[secure] end-to-end keys ready (X25519 + ML-KEM-1024), keys #{rest}");
                    }
                    proc::event("chat", &e);
                }
            }
        }
        if let Some(k) = c.take_link_keys() {
            link.set_keys(k);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn tailscale_cmd(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str).unwrap_or("status") {
        "status" => {
            let s = tailscale::status();
            println!("Tailscale: {}", s.summary());
            if !s.problem.is_empty() {
                println!("  ({})", s.problem);
            }
            for p in &s.peers {
                println!("  {:<24} {:<16} {:<8} {}", p.name, p.ip, p.os, if p.online { "online" } else { "offline" });
            }
            if s.running() {
                println!("Connect with: archcast connect <friend's 100.x address>");
            } else if !s.installed {
                println!("Install it with: archcast tailscale setup");
            }
            Ok(())
        }
        "setup" => {
            println!("This will run:");
            for step in tailscale::setup_plan() {
                println!("  - {step}");
            }
            let st = tailscale::status();
            if !st.installed || st.state.is_empty() {
                println!("{}", tailscale::install()?);
            }
            println!("{}", tailscale::login()?);
            Ok(())
        }
        "login" => tailscale::login().map(|m| println!("{m}")),
        x => Err(format!("unknown: {x} (archcast tailscale [status|setup|login])")),
    }
}

// ---------------------------------------------------------------------------------------------
// key
// ---------------------------------------------------------------------------------------------

fn key_cmd(args: &[String]) -> Result<(), String> {
    let mut s = Settings::load();
    let path = config::config_path().map(|p| p.display().to_string()).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("new") => {
            let k = config::new_key().map_err(|e| e.to_string())?;
            s.key = k.clone();
            s.save().map_err(|e| format!("cannot save {path}: {e}"))?;
            println!("{k}");
            eprintln!(
                "\nNew shared key saved (check code {}).\n\
                 Send it to your friend privately (e.g. an end-to-end encrypted chat). Agree on ONE key:\n\
                 whoever uses the other one runs `archcast key set` and pastes it.",
                config::fingerprint(&k)
            );
            Ok(())
        }
        Some("set") => {
            let k = match args.get(1) {
                Some(k) => k.clone(),
                None => {
                    if io::stdin().is_terminal() {
                        eprint!("Paste the shared key and press Enter: ");
                        let _ = io::stderr().flush();
                    }
                    let mut line = String::new();
                    io::stdin().lock().read_line(&mut line).map_err(|e| e.to_string())?;
                    line
                }
            };
            let k = config::check_key(&k)?;
            s.key = k.clone();
            s.save().map_err(|e| format!("cannot save {path}: {e}"))?;
            eprintln!("Shared key saved. Check code: {}  (your friend must see the same)", config::fingerprint(&k));
            Ok(())
        }
        Some("show") | None => {
            let k = config::check_key(&s.key)?;
            println!("{k}");
            eprintln!("check code: {}   (saved in {path})", config::fingerprint(&k));
            Ok(())
        }
        Some(x) => Err(format!("unknown: archcast key {x} (use new, set or show)")),
    }
}

fn nat_test_cmd(args: &[String]) -> Result<(), String> {
    let mut port = Settings::load().port;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => port = num(it.next().ok_or("--port needs a value")?, a)?,
            "--gui-child" => proc::set_gui_child(),
            x => return Err(format!("unknown option '{x}' (archcast nat-test [--port N])")),
        }
    }
    if !(1024..=65000).contains(&port) {
        return Err("--port must be 1024..65000".into());
    }
    nat::test(port)
}

fn tailnet_key_cmd(rest: &[String]) -> Result<(), String> {
    if !plugin::has(&Settings::load().plugins, "tailscale") {
        return Err("this needs the tailscale plugin: `archcast plugin install tailscale`, then `archcast plugin enable tailscale`".into());
    }
    let gui = rest.iter().any(|a| a == "--gui-child");
    let stdin = io::stdin();
    let mut answers = stdin.lock();
    let r = match rest.first().map(String::as_str) {
        Some("send") => {
            let ip = rest.get(1).ok_or("usage: archcast tailnet-key send TAILNET_IP")?;
            tailkey::send(ip).and_then(|(k, name)| tailkey::confirm_and_save(&k, &name, ip, &mut answers))
        }
        Some("receive") => {
            // the GUI cancels by closing our stdin; it answers the code question on the same stdin later
            let stop = || false;
            tailkey::receive(&stop).and_then(|(k, name, ip)| tailkey::confirm_and_save(&k, &name, &ip, &mut answers))
        }
        _ => Err("usage: archcast tailnet-key send TAILNET_IP | receive".into()),
    };
    if let Err(e) = &r && gui {
        proc::event("tailkey", &format!("error {e}"));
    }
    r
}

fn plugin_cmd(rest: &[String]) -> Result<(), String> {
    let from = rest.iter().position(|a| a == "--from").and_then(|i| rest.get(i + 1)).map(std::path::PathBuf::from);
    let words: Vec<&str> = rest.iter().map(String::as_str).filter(|a| !a.starts_with("--") && Some(*a) != from.as_ref().and_then(|f| f.to_str())).collect();
    let mut s = Settings::load();
    match words.as_slice() {
        [] | ["list"] => {
            let on: Vec<&str> = s.plugins.split('|').collect();
            let v = plugin::installed();
            if v.is_empty() {
                println!("no plugins installed (`archcast plugins available` lists them)");
            }
            for r in v {
                match r {
                    Ok(p) => println!("{:<12} {:<4} {}: {}", p.name, if on.contains(&p.name.as_str()) { "on" } else { "off" }, p.title, p.about),
                    Err((n, e)) => println!("{n:<12} BAD  {e}"),
                }
            }
            Ok(())
        }
        ["available"] => {
            for n in plugin::available(from)? {
                println!("{n}");
            }
            Ok(())
        }
        ["install", name] => {
            let p = plugin::install(name, from)?;
            println!("installed {} (signed with the archcast release key); it is OFF until you run `archcast plugin enable {}`", p.title, p.name);
            Ok(())
        }
        ["enable" | "disable", name] => {
            let on = words[0] == "enable";
            if on && !plugin::installed().into_iter().flatten().any(|p| p.name == *name) {
                return Err(format!("plugin \"{name}\" is not installed (or its signature is not valid)"));
            }
            s.plugins = plugin::toggle(&s.plugins, name, on);
            s.save().map_err(|e| e.to_string())?;
            println!("{name}: {}", if on { "on" } else { "off" });
            Ok(())
        }
        ["remove", name] => {
            plugin::remove(name)?;
            s.plugins = plugin::toggle(&s.plugins, name, false);
            s.save().map(|_| ()).map_err(|e| e.to_string())
        }
        _ => Err("usage: archcast plugins [list | available | install NAME | enable NAME | disable NAME | remove NAME] [--from DIR]".into()),
    }
}

fn update_cmd(args: &[String]) -> Result<(), String> {
    let mut o = update::UpdateOpts { check_only: false, from: None };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => o.check_only = true,
            // same checks, files from a local folder (offline/testing)
            "--from" => o.from = Some(it.next().ok_or("--from needs a folder")?.into()),
            "--gui-child" => proc::set_gui_child(),
            x => return Err(format!("unknown option '{x}' (archcast update [--check])")),
        }
    }
    update::run(o)
}

// ---------------------------------------------------------------------------------------------
// doctor
// ---------------------------------------------------------------------------------------------

fn doctor() -> Result<(), String> {
    let mut ok = true;
    let hint = if cfg!(windows) { "reinstall archcast (it ships ffmpeg)" } else { "sudo pacman -S --needed ffmpeg" };
    let out = |prog: &str, args: &[&str]| -> Option<String> {
        let a: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        proc::run_capture(prog, &a, Duration::from_secs(15)).map(|(_, t)| t)
    };
    eprintln!("[doctor] archcast {VERSION}");
    match out("ffmpeg", &["-hide_banner", "-protocols"]) {
        None => {
            eprintln!("[doctor] ffmpeg: NOT FOUND -> {hint}");
            ok = false;
        }
        Some(p) if !p.lines().any(|l| l.trim() == "srt") => {
            eprintln!("[doctor] ffmpeg: found but WITHOUT SRT support -> {hint}");
            ok = false;
        }
        Some(_) => eprintln!("[doctor] ffmpeg: ok (SRT supported)"),
    }
    match out("ffplay", &["-version"]) {
        None => {
            eprintln!("[doctor] ffplay: NOT FOUND (needed to watch) -> {hint}");
            ok = false;
        }
        Some(_) => eprintln!("[doctor] ffplay: ok"),
    }
    if cfg!(windows) {
        match out("ffmpeg", &["-hide_banner", "-devices"]) {
            Some(d) if d.contains("gdigrab") => eprintln!("[doctor] screen capture: ok"),
            _ => {
                eprintln!("[doctor] gdigrab missing (needed to share) -> {hint}");
                ok = false;
            }
        }
    } else {
        match out("wf-recorder", &["--version"]) {
            None => eprintln!("[doctor] wf-recorder: NOT FOUND (only needed to share) -> sudo pacman -S wf-recorder"),
            Some(_) => eprintln!("[doctor] wf-recorder: ok"),
        }
    }
    eprintln!("[doctor] {}", audio::report());
    if ok {
        let m = MediaOpts {
            fps: 30,
            bitrate: "4M".into(),
            max_width: 1920,
            monitor: None,
            region: None,
            encoder: "auto".into(),
            codec: media::Codec::H264,
            test_source: false,
            latency_ms: 0,
            gamemode: false,
            seconds: None,
            srt_pass: String::new(),
            record_to: None,
            audio: true,
            audio_from: String::new(),
            audio_isolate: true,
            audio_exclude: String::new(),
        };
        let report = media::encoder_report(&m);
        let best = report.iter().find(|(_, ok)| *ok).map(|(e, _)| e.label()).unwrap_or_default();
        for (e, works) in &report {
            eprintln!("[doctor] encoder {:<28} {}", e.label(), if *works { "works" } else { "not available" });
        }
        eprintln!("[doctor] will use: {best}");
    }
    let env_key = env::var("ARCHCAST_KEY").ok().filter(|k| !k.trim().is_empty());
    match config::check_key(&env_key.unwrap_or(Settings::load().key)) {
        Ok(k) => eprintln!("[doctor] shared key: set, check code {}", config::fingerprint(&k)),
        Err(_) => eprintln!("[doctor] shared key: none saved yet (archcast key new / key set)"),
    }
    eprintln!(
        "[doctor] clock (UTC unix): {}s  <- compare with your friend's, must be within ~2 s",
        link::unix_now().as_secs()
    );
    eprintln!("[doctor] {}", if ok { "all good" } else { "fix the items above" });
    if ok { Ok(()) } else { Err("some checks failed".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn base() -> Settings {
        Settings { key: "a-saved-key-123".into(), ..Settings::default() }
    }

    #[test]
    fn positional_ip_and_options() {
        let r = parse(Mode::Connect, &args(&["203.0.113.7", "--fps", "60", "--bitrate", "8M"]), base()).unwrap();
        assert_eq!(r.peer.as_deref(), Some("203.0.113.7"));
        assert_eq!((r.s.fps, r.s.bitrate_mbit), (60, 8));
    }

    #[test]
    fn last_peer_is_reused_and_required() {
        let mut s = base();
        s.peer = "198.51.100.2".into();
        assert_eq!(parse(Mode::View, &[], s).unwrap().peer.as_deref(), Some("198.51.100.2"));
        assert!(parse(Mode::View, &[], base()).is_err());
    }

    #[test]
    fn key_is_required() {
        let e = parse(Mode::Share, &args(&["1.2.3.4"]), Settings::default());
        if env::var("ARCHCAST_KEY").is_err() {
            assert!(e.unwrap_err().contains("key"));
        }
        assert!(parse(Mode::Share, &args(&["1.2.3.4", "--key", "short"]), base()).is_err());
    }

    #[test]
    fn sound_is_on_unless_no_audio() {
        assert!(parse(Mode::Connect, &args(&["1.2.3.4"]), base()).unwrap().s.audio);
        assert!(!parse(Mode::Share, &args(&["1.2.3.4", "--no-audio"]), base()).unwrap().s.audio);
    }

    #[test]
    fn upnp_is_opt_in() {
        assert!(!parse(Mode::Connect, &args(&["1.2.3.4"]), base()).unwrap().s.upnp);
        assert!(parse(Mode::Connect, &args(&["1.2.3.4", "--upnp"]), base()).unwrap().s.upnp);
    }

    #[test]
    fn record_gets_default_file() {
        let r = parse(Mode::Record, &args(&["1.2.3.4"]), base()).unwrap();
        assert!(r.out.unwrap().ends_with(".mkv"));
    }
}
