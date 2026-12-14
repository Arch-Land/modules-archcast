//! Sharing the sound the sharer hears, muxed as Opus into the same MPEG-TS stream as the video so
//! the two stay in sync.
//!
//! Where the sound comes from:
//! * Linux: the PulseAudio/PipeWire monitor of the default output, or archcast's private mix of
//!   chosen sounds (sound.rs), recorded by a small helper ffmpeg that writes raw PCM to us.
//! * Windows: WASAPI loopback (cpal), or per-app process loopback (sound.rs), mixed here.
//! * `--test-source`: a generated beep, once per second. The test pattern flashes a white bar at
//!   the same moments, so the recording shows whether picture and sound line up.
//!
//! **Keeping voice chat out.** With isolation on (the default), "Everything I hear" means every
//! app except voice chat apps (Discord, TeamSpeak, ...) and archcast's own players (the friend's
//! video and voice). Otherwise the friend would hear themselves: their voice comes out of my
//! Discord, and my capture would send it straight back. See sound.rs.
//!
//! **Smooth sound under load.** Every captured sound goes through its own jitter buffer
//! ([`Input`]): a few tens of ms are kept in hand, so the late, bursty deliveries of a busy PC
//! (a game or a 4K video running) never become gaps. The capture's clock never matches the
//! wall clock exactly; instead of skipping or inserting samples (clicks), the buffer is read a
//! tiny bit faster or slower (at most 0.5 %, inaudible) to stay at its level.
//!
//! archcast mixes the inputs and serves 48 kHz stereo to the encoding ffmpeg over a 127.0.0.1
//! TCP socket ([`Feed`]; ffmpeg's stdin is taken by the "q" stop key), exactly as many samples as
//! the wall clock says, so the sound track is gapless and never drifts from the picture.
//!
//! Timestamps: the picture is stamped with the wall clock when ffmpeg reads it; the sound starts
//! at the wall-clock time of its first packet and then counts samples (`asetpts`), so the sound
//! track has no stamp jitter (which made ffmpeg insert or drop sound: audible cuts) while both
//! still share one timeline (`-itsoffset` to one origin, `-copyts`).
//!
//! Sound is never required: if it can't be captured, one line is logged and the video goes alone.

use crate::proc;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Every timestamp in the stream starts this far above zero, so none is ever negative.
const LEAD_S: f64 = 20.0;
/// Opus: low-delay mode, 10 ms frames (~12.5 ms algorithmic delay), music quality.
const OPUS: &[&str] = &["-c:a", "libopus", "-b:a", "160k", "-application", "lowdelay", "-frame_duration", "10",
                        "-ar", "48000", "-ac", "2"];
/// What archcast serves to ffmpeg: 48 kHz stereo, f32.
pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// Sound kept in hand per captured source (see [`Input`]).
pub const JITTER_MS: u32 = 40;
/// Voice chat: speech tolerates less delay; the microphone delivers evenly.
pub const VOICE_JITTER_MS: u32 = 30;
/// Voice chat apps kept out of "Everything I hear" by default (matched in the app's program or
/// name, case ignored: "discord" also covers DiscordCanary.exe and Discord's helpers).
pub const DEFAULT_EXCLUDE: &str =
    "discord|vesktop|webcord|teamspeak|ts3client|mumble|skype|zoom|teams|slack|guilded|element|signal|telegram|whatsapp|webrtc voiceengine";

/// How the sound of one stream is captured.
#[derive(Clone, Debug, PartialEq)]
pub struct Opts {
    /// Keep voice chat apps ([`Opts::exclude`]) and archcast's own players out of "Everything I hear".
    pub isolate: bool,
    /// Apps to keep out (lowercase parts of program names).
    pub exclude: Vec<String>,
    pub jitter_ms: u32,
    /// Sound held back on top of the jitter buffer so it reaches the viewer no earlier than the
    /// picture taken at the same moment (the picture spends longer in the encoder and the
    /// viewer's decoder). The viewer plays sound as it comes and holds each picture until the
    /// sound reaches it: if the picture came later, it would be skipped as late.
    pub sync_delay_ms: u32,
}

impl Opts {
    pub fn new(isolate: bool, exclude: &str) -> Opts {
        Opts { isolate, exclude: exclude_list(exclude), jitter_ms: JITTER_MS, sync_delay_ms: 0 }
    }

    pub fn voice() -> Opts {
        Opts { isolate: false, exclude: vec![], jitter_ms: VOICE_JITTER_MS, sync_delay_ms: 0 }
    }
}

/// "Discord|TeamSpeak.exe| " -> ["discord", "teamspeak"].
pub fn exclude_list(s: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for e in s.split(['|', ',', ';', '\n']) {
        let e = e.trim().to_lowercase();
        let e = e.strip_suffix(".exe").unwrap_or(&e).trim().to_string();
        if !e.is_empty() && !v.contains(&e) {
            v.push(e);
        }
    }
    v
}

/// True if a program (name, binary or path) is one of the apps to keep out.
pub fn is_excluded(names: &[&str], exclude: &[String]) -> bool {
    names.iter().any(|n| {
        let n = n.to_lowercase();
        !n.is_empty() && exclude.iter().any(|e| n.contains(e.as_str()))
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Linux: PulseAudio/PipeWire source name (the default output's monitor).
    #[cfg_attr(windows, allow(dead_code))]
    Pulse(String),
    /// Windows: everything played (loopback; per app with isolation).
    #[cfg_attr(not(windows), allow(dead_code))]
    Loopback,
    /// Generated beep (test source).
    Tone,
    /// Chosen sounds (apps, streams, the mic, the computer's sound), mixed (see sound.rs).
    Picked(Vec<crate::sound::Pick>),
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Pulse(s) => format!("system sound ({s})"),
            Source::Loopback => "system sound (Windows loopback)".into(),
            Source::Tone => "test beep".into(),
            Source::Picked(v) => v.iter().map(crate::sound::Pick::label).collect::<Vec<_>>().join(" + "),
        }
    }
}

/// What to send as sound for this share, decided once per session. Logs why when none.
pub fn pick(enabled: bool, test_source: bool, from: &str, o: &Opts) -> Option<Source> {
    if !enabled {
        eprintln!("[share] sound: off (--no-audio)");
        return None;
    }
    let picks = crate::sound::parse_list(from);
    let found = if test_source && std::env::var("ARCHCAST_TEST_AUDIO").as_deref() != Ok("system") {
        ffmpeg_has_opus().map(|_| Source::Tone)
    } else if picks != [crate::sound::Pick::System] || (o.isolate && cfg!(not(windows))) {
        // Linux with isolation: "everything I hear" is built app by app in a private mix
        ffmpeg_has_opus().map(|_| Source::Picked(picks))
    } else {
        ffmpeg_has_opus().and_then(|_| system_source())
    };
    match found {
        Ok(src) => {
            eprintln!("[share] sound: {}", src.label());
            if o.isolate && src != Source::Tone && !o.exclude.is_empty() {
                eprintln!("[share] sound: kept out: archcast's own players, and {}", o.exclude.join(", "));
            }
            Some(src)
        }
        Err(e) => {
            eprintln!("[share] sound not shared ({e}); sending video only");
            None
        }
    }
}

/// `doctor`: one line about sound capture.
pub fn report() -> String {
    match ffmpeg_has_opus().and_then(|_| system_source()) {
        Ok(src) => format!("sound capture: ok, {}", src.label()),
        Err(e) => format!("sound capture: not available ({e}); sharing works without sound"),
    }
}

fn ffmpeg_has_opus() -> Result<(), String> {
    let a = vec!["-hide_banner".to_string(), "-encoders".into()];
    match proc::run_capture("ffmpeg", &a, Duration::from_secs(15)) {
        Some((_, t)) if t.lines().any(|l| l.split_whitespace().nth(1) == Some("libopus")) => Ok(()),
        Some(_) => Err("this ffmpeg has no Opus encoder (libopus)".into()),
        None => Err("ffmpeg not found".into()),
    }
}

#[cfg(windows)]
fn system_source() -> Result<Source, String> {
    loopback::describe().map(|_| Source::Loopback)
}

#[cfg(not(windows))]
fn system_source() -> Result<Source, String> {
    let src = default_monitor();
    let a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-f", "pulse", "-i", &src, "-t", "0.2", "-f", "null", "-"]
        .iter()
        .map(|x| x.to_string())
        .collect();
    match proc::run_capture("ffmpeg", &a, Duration::from_secs(10)) {
        Some((true, _)) => Ok(Source::Pulse(src)),
        Some((false, t)) => {
            let why = t.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim().to_string();
            Err(format!("cannot record {src} through PulseAudio/PipeWire: {why}"))
        }
        None => Err("ffmpeg not found".into()),
    }
}

/// Linux: the monitor of the default output ("what I hear"). Asks `pactl`; without it, the
/// special name PulseAudio and PipeWire both resolve to the same thing.
#[cfg(not(windows))]
fn default_monitor() -> String {
    let pactl = |args: &[&str]| {
        let a: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        proc::run_capture("pactl", &a, Duration::from_secs(5)).filter(|(ok, _)| *ok).map(|(_, t)| t)
    };
    let sink = pactl(&["get-default-sink"])
        .and_then(|t| t.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty() && !s.contains(' '))
        .or_else(|| pactl(&["info"]).and_then(|t| parse_default_sink(&t)));
    sink.map(|s| monitor_of(&s)).unwrap_or_else(|| "@DEFAULT_MONITOR@".into())
}

/// "Default Sink: alsa_output.pci-0000_00_1f.3.analog-stereo" from `pactl info`.
#[cfg_attr(windows, allow(dead_code))]
fn parse_default_sink(info: &str) -> Option<String> {
    info.lines()
        .find_map(|l| l.trim().strip_prefix("Default Sink:"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg_attr(windows, allow(dead_code))]
fn monitor_of(sink: &str) -> String {
    if sink.ends_with(".monitor") { sink.to_string() } else { format!("{sink}.monitor") }
}

// ---------------------------------------------------------------------------------------------
// One stream's sound
// ---------------------------------------------------------------------------------------------

/// The captured sounds of one stream, mixed by the feed. Capture threads may add and remove
/// inputs while it runs (Windows: apps that start or stop playing).
pub type Bus = Arc<Mutex<Vec<Input>>>;

/// Sound for one ffmpeg stream: the shared time origin, and the PCM feeder.
pub struct Live {
    /// Wall-clock origin (Unix seconds) of all timestamps in this stream.
    origin: f64,
    /// How long the sound is held (jitter buffer and sync delay): it is stamped this much earlier.
    jitter_s: f64,
    feed: Feed,
    /// The captures (dropped after the feed).
    _guards: Vec<Box<dyn Send>>,
}

impl Live {
    pub fn start(src: &Source, o: &Opts) -> io::Result<Live> {
        let now = Instant::now();
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
        let origin = unix - LEAD_S;
        let bus: Bus = Arc::new(Mutex::new(Vec::new()));
        let mut guards: Vec<Box<dyn Send>> = Vec::new();
        match src {
            Source::Tone => {}
            #[cfg(not(windows))]
            Source::Pulse(name) => add(&bus, &mut guards, pulse::start(name)?),
            #[cfg(not(windows))]
            Source::Picked(v) => match crate::sound::sys::Mix::start(v.clone(), o) {
                Ok(mix) => {
                    add(&bus, &mut guards, pulse::start(&mix.monitor)?);
                    guards.push(Box::new(mix)); // the device goes away after the recording
                }
                Err(e) if v.as_slice() == [crate::sound::Pick::System] => {
                    eprintln!("[share] sound: cannot keep voice chat apps out ({e}); sharing everything you hear");
                    add(&bus, &mut guards, pulse::start(&default_monitor())?);
                }
                Err(e) => return Err(io::Error::other(e)),
            },
            #[cfg(windows)]
            Source::Loopback => windows_system(o, &bus, &mut guards).map_err(io::Error::other)?,
            #[cfg(windows)]
            Source::Picked(v) => picked_windows(v, o, &bus, &mut guards).map_err(io::Error::other)?,
            #[allow(unreachable_patterns)]
            _ => return Err(io::Error::other("this sound source is not available on this system")),
        }
        let tone = *src == Source::Tone;
        // the generated beep needs no jitter buffer, only the sync delay
        let hold_ms = if tone { o.sync_delay_ms } else { o.jitter_ms + o.sync_delay_ms };
        let pcm = if tone { Pcm::Tone } else { Pcm::Bus(bus) };
        let feed = Feed::start(pcm, now, hold_ms)?;
        let jitter_s = hold_ms as f64 / 1000.0;
        Ok(Live { origin, jitter_s, feed, _guards: guards })
    }

    /// Input options for the video input (before its `-i`): wall-clock stamps on our origin.
    /// `lag_s`: how much later than the picture the video packets reach ffmpeg (subtracted).
    pub fn video_input_opts(&self, lag_s: f64) -> Vec<String> {
        vec!["-use_wallclock_as_timestamps".into(), "1".into(), "-itsoffset".into(), secs(-(self.origin + lag_s))]
    }

    /// The sound input (goes after the video input).
    pub fn input_args(&self) -> Vec<String> {
        // nothing to probe (the format is given): no start-up delay. A deep queue between
        // ffmpeg's reading thread and its encoder: a busy moment never blocks the reading.
        let mut a: Vec<String> = ["-thread_queue_size", "1024", "-probesize", "32", "-analyzeduration", "0", "-f", "f32le"]
            .map(String::from)
            .to_vec();
        a.extend(["-ar".into(), RATE.to_string(), "-ac".into(), CHANNELS.to_string()]);
        // The first packet is stamped when it has arrived whole (4096 bytes): its first sample
        // was captured that much earlier, plus the jitter buffer's delay. The rest of the sound
        // follows by sample count (see output_args).
        let packet_s = 4096.0 / (4.0 * CHANNELS as f64 * RATE as f64);
        a.extend([
            "-use_wallclock_as_timestamps".into(),
            "1".into(),
            "-itsoffset".into(),
            secs(-(self.origin + packet_s + self.jitter_s)),
        ]);
        a.extend(["-i".into(), format!("tcp://127.0.0.1:{}", self.feed.port)]);
        a
    }

    /// The raw PCM input alone (no timestamps), for voice chat.
    pub fn pcm_input_args(&self) -> Vec<String> {
        vec!["-probesize".into(), "32".into(), "-analyzeduration".into(), "0".into(), "-f".into(), "f32le".into(),
             "-ar".into(), RATE.to_string(), "-ac".into(), CHANNELS.to_string(), "-i".into(),
             format!("tcp://127.0.0.1:{}", self.feed.port)]
    }

    /// Output options: both streams, Opus, keep the shared timestamps. The sound's stamps come
    /// from its sample count after the first one: no jitter, no gaps.
    pub fn output_args(&self) -> Vec<String> {
        let mut a: Vec<String> = ["-map", "0:v:0", "-map", "1:a:0", "-copyts", "-af", "asetpts=N/SR/TB+STARTPTS"]
            .map(String::from)
            .to_vec();
        a.extend(OPUS.iter().map(|x| x.to_string()));
        a
    }
}

/// A capture becomes one input of the mix; it runs as long as the stream.
#[cfg_attr(windows, allow(dead_code))]
fn add(bus: &Bus, guards: &mut Vec<Box<dyn Send>>, c: Captured) {
    bus.lock().unwrap_or_else(|e| e.into_inner()).push(Input::new(c.rate, c.channels, c.queue.clone()));
    guards.push(Box::new(c));
}

/// Windows: everything played. With isolation, app by app without the voice chat apps and our
/// own players; else (or if that's not possible here) the whole output (loopback).
#[cfg(windows)]
fn windows_system(o: &Opts, bus: &Bus, guards: &mut Vec<Box<dyn Send>>) -> Result<(), String> {
    if o.isolate {
        match crate::sound::sys::system_capture(o.exclude.clone(), bus.clone()) {
            Ok(g) => {
                guards.push(g);
                return Ok(());
            }
            Err(e) => eprintln!("[share] sound: cannot keep voice chat apps out ({e}); sharing everything you hear"),
        }
    }
    add(bus, guards, loopback::start(false)?);
    Ok(())
}

/// Windows: each chosen sound recorded on its own, mixed by the feed.
#[cfg(windows)]
fn picked_windows(v: &[crate::sound::Pick], o: &Opts, bus: &Bus, guards: &mut Vec<Box<dyn Send>>) -> Result<(), String> {
    use crate::sound::{Pick, sys};
    let mut problems = Vec::new();
    for p in v {
        let r: Result<(), String> = match p {
            Pick::System => windows_system(o, bus, guards),
            Pick::Mic => loopback::start(true).map(|c| add(bus, guards, c)),
            Pick::App(exe) => {
                let roots = sys::roots(exe);
                if roots.is_empty() {
                    Err(format!("{exe} is not running"))
                } else {
                    roots.into_iter().try_for_each(|pid| {
                        sys::app_capture(pid, true).map(|(queue, g)| {
                            add(bus, guards, Captured { rate: 48_000, channels: 2, queue, _guard: g })
                        })
                    })
                }
            }
            Pick::Stream { app, .. } => Err(format!("single streams of {app} can only be picked on Linux; pick the whole app")),
        };
        if let Err(e) = r {
            problems.push(format!("{}: {e}", p.label()));
        }
    }
    for e in &problems {
        eprintln!("[share] sound: {e}");
    }
    if guards.is_empty() {
        return Err("none of the chosen sounds could be recorded".into());
    }
    Ok(())
}

fn secs(v: f64) -> String {
    format!("{v:.6}")
}

// ---------------------------------------------------------------------------------------------
// Captured sound, jitter buffer and mixing
// ---------------------------------------------------------------------------------------------

/// Captured sound: interleaved f32 samples, newest at the back. Dropping it stops the capture.
struct Captured {
    rate: u32,
    channels: u16,
    queue: Arc<Mutex<VecDeque<f32>>>,
    _guard: Box<dyn Send>,
}

/// Appends samples, keeping at most one second (whole frames).
fn push_samples(q: &Mutex<VecDeque<f32>>, samples: impl Iterator<Item = f32>, rate: u32, channels: u16) {
    let mut q = q.lock().unwrap_or_else(|e| e.into_inner());
    q.extend(samples);
    let ch = (channels as usize).max(1);
    let max = rate as usize * ch;
    if q.len() > max {
        let len = q.len();
        let extra = ((len - max).div_ceil(ch) * ch).min(len);
        q.drain(..extra);
    }
}

/// More than this beyond the jitter buffer's level is stale (a start-up burst): skipped.
const STALE_MS: u64 = 150;
/// Largest speed correction of a jitter buffer (0.5 %: about 9 cents, inaudible).
const MAX_ADJUST: f64 = 0.005;

/// One input of the mix: a capture's queue (any rate, any channel count) read through a jitter
/// buffer. Before playing it waits until `jitter_ms` of sound is queued; then it keeps that much
/// in hand by reading a little faster or slower, converting to 48 kHz stereo on the way (linear
/// interpolation; 5.1/7.1 are folded down so dialogue in the centre channel is kept). When the
/// capture delivers nothing (Windows delivers nothing while nothing plays), it adds silence and
/// waits to be full again.
pub struct Input {
    /// Lets a capture thread remove its input again.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub id: u64,
    rate: u32,
    channels: u16,
    queue: Arc<Mutex<VecDeque<f32>>>,
    /// Fractional read position (input frames) for rate conversion.
    pos: f64,
    primed: bool,
    /// Smoothed number of frames left after a read.
    level: f64,
    /// Current speed correction (+ = read faster).
    adj: f64,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Input {
    pub fn new(rate: u32, channels: u16, queue: Arc<Mutex<VecDeque<f32>>>) -> Input {
        let channels = channels.max(1);
        let (left, right) = downmix(channels as usize);
        Input { id: 0, rate: rate.max(1), channels, queue, pos: 0.0, primed: false, level: 0.0, adj: 0.0, left, right }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn with_id(mut self, id: u64) -> Input {
        self.id = id;
        self
    }

    /// Adds `frames` output frames (stereo, [`RATE`]) of this input into `mix`.
    pub fn pull(&mut self, mix: &mut [f32], frames: usize, jitter_ms: u32) {
        let ch = self.channels as usize;
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let target = (self.rate as u64 * jitter_ms.max(1) as u64 / 1000).max(2) as usize;
        let mut avail = q.len() / ch;
        if !self.primed {
            if avail < target {
                return; // still filling: silence
            }
            self.primed = true;
            self.pos = 0.0;
            self.adj = 0.0;
            self.level = target as f64;
        }
        let stale = target + (self.rate as u64 * STALE_MS / 1000) as usize;
        if avail > stale {
            let skip = avail - target;
            q.drain(..skip * ch);
            avail -= skip;
            self.pos = 0.0;
            self.level = target as f64;
        }
        let step = self.rate as f64 / RATE as f64 * (1.0 + self.adj);
        let (l, r) = (&self.left, &self.right);
        let at = |q: &VecDeque<f32>, f: usize| {
            let mut s = (0.0f32, 0.0f32);
            for c in 0..ch {
                let v = q[f * ch + c];
                s.0 += v * l[c];
                s.1 += v * r[c];
            }
            s
        };
        for f in 0..frames.min(mix.len() / 2) {
            let i = self.pos as usize;
            if i + 1 >= avail {
                self.primed = false; // ran dry: silence until it is full again
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let (a, b) = (at(&q, i), at(&q, i + 1));
            mix[f * 2] += a.0 + (b.0 - a.0) * frac;
            mix[f * 2 + 1] += a.1 + (b.1 - a.1) * frac;
            self.pos += step;
        }
        let used = (self.pos as usize).min(avail);
        q.drain(..used * ch);
        self.pos -= used as f64;
        if !self.primed {
            self.pos = 0.0;
            return;
        }
        // keep the level: a little faster when more is waiting, a little slower when less
        self.level += ((avail - used) as f64 - self.level) * 0.05;
        let err = (self.level - target as f64) / target as f64;
        self.adj = (err * MAX_ADJUST).clamp(-MAX_ADJUST, MAX_ADJUST);
    }
}

/// Left/right weights per channel (WAVE channel order: FL FR FC LFE BL BR SL SR).
fn downmix(ch: usize) -> (Vec<f32>, Vec<f32>) {
    const H: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // (left, right) for: front L/R, centre, LFE, left/right surround, back centre
    let (fl, fr, c, lfe, sl, sr, bc) = ((1.0, 0.0), (0.0, 1.0), (H, H), (0.0, 0.0), (H, 0.0), (0.0, H), (0.5, 0.5));
    let layout: Vec<(f32, f32)> = match ch {
        1 => vec![(1.0, 1.0)],
        2 => vec![fl, fr],
        3 => vec![fl, fr, c],
        4 => vec![fl, fr, sl, sr],
        5 => vec![fl, fr, c, sl, sr],
        6 => vec![fl, fr, c, lfe, sl, sr],
        7 => vec![fl, fr, c, lfe, bc, sl, sr],
        8 => vec![fl, fr, c, lfe, sl, sr, sl, sr],
        n => {
            let mut v = vec![fl, fr];
            v.resize(n, (0.0, 0.0));
            v
        }
    };
    (layout.iter().map(|x| x.0).collect(), layout.iter().map(|x| x.1).collect())
}

// ---------------------------------------------------------------------------------------------
// PCM feeder
// ---------------------------------------------------------------------------------------------

enum Pcm {
    Tone,
    Bus(Bus),
}

/// Serves paced 48 kHz stereo f32le PCM to the one ffmpeg that connects to `127.0.0.1:port`.
struct Feed {
    port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    fn start(pcm: Pcm, origin: Instant, jitter_ms: u32) -> io::Result<Feed> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = thread::spawn(move || {
            if let Some(conn) = accept(&listener, &stop2) {
                drop(listener); // nobody else gets in
                serve(conn, pcm, origin, jitter_ms, &stop2);
            }
        });
        Ok(Feed { port, stop, thread: Some(thread) })
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn accept(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let end = Instant::now() + Duration::from_secs(30);
    while !stop.load(Ordering::SeqCst) && Instant::now() < end {
        match listener.accept() {
            Ok((c, _)) => return Some(c),
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
            Err(_) => return None,
        }
    }
    None
}

/// Wall-clock position in frames.
fn frames_since(origin: Instant) -> u64 {
    (origin.elapsed().as_secs_f64() * RATE as f64) as u64
}

fn serve(mut conn: TcpStream, pcm: Pcm, origin: Instant, jitter_ms: u32, stop: &AtomicBool) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_nodelay(true);
    let _ = conn.set_write_timeout(Some(Duration::from_millis(100)));
    let ch = CHANNELS as usize;
    // start "now": what played before ffmpeg was ready is not sent (it would arrive in one burst)
    let mut written = frames_since(origin);
    let mut pending: Vec<u8> = Vec::new();
    let mut mix: Vec<f32> = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        if !pending.is_empty() {
            match conn.write(&pending) {
                Ok(0) => return,
                Ok(n) => {
                    pending.drain(..n);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                Err(_) => return, // ffmpeg ended
            }
        }
        // Only make more once ffmpeg took the last batch; then exactly what the wall clock says
        // (a moment where ffmpeg didn't read becomes one bigger batch: the timeline never slips).
        if pending.is_empty() {
            let target = frames_since(origin);
            let n = target.saturating_sub(written).min(RATE as u64 * 2) as usize;
            if n > 0 {
                mix.clear();
                mix.resize(n * ch, 0.0);
                match &pcm {
                    Pcm::Tone => {
                        let held = RATE as u64 * jitter_ms as u64 / 1000;
                        for (k, f) in (written..written + n as u64).enumerate() {
                            let v = if f < held { 0.0 } else { tone_at(f - held, RATE) };
                            mix[k * 2] = v;
                            mix[k * 2 + 1] = v;
                        }
                    }
                    Pcm::Bus(bus) => {
                        for i in bus.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
                            i.pull(&mut mix, n, jitter_ms);
                        }
                    }
                }
                written = target;
                pending.extend(mix.iter().flat_map(|v| v.clamp(-1.0, 1.0).to_le_bytes()));
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Test beep: 880 Hz for the first 100 ms of every second of the stream's timeline.
fn tone_at(frame: u64, rate: u32) -> f32 {
    let in_second = frame % rate as u64;
    if in_second >= rate as u64 / 10 {
        return 0.0;
    }
    let t = in_second as f64 / rate as f64;
    (0.3 * (2.0 * std::f64::consts::PI * 880.0 * t).sin()) as f32
}

// ---------------------------------------------------------------------------------------------
// Linux capture (PulseAudio / PipeWire)
// ---------------------------------------------------------------------------------------------

#[cfg(not(windows))]
mod pulse {
    use super::{Captured, push_samples};
    use crate::proc::{Graceful, Proc, hidden_cmd, tool};
    use std::collections::VecDeque;
    use std::io::{self, Read};
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::thread;

    const RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;

    /// A helper ffmpeg records `source` in 10 ms fragments and writes f32le to its stdout.
    pub fn start(source: &str) -> io::Result<Captured> {
        let a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-f", "pulse", "-sample_rate", "48000",
                              "-channels", "2", "-fragment_size", "1920", "-i", source,
                              "-f", "f32le", "-flush_packets", "1", "-"]
            .iter()
            .map(|x| x.to_string())
            .collect();
        let mut p = Proc::spawn(hidden_cmd(tool("ffmpeg")).args(&a).stdin(Stdio::null()).stdout(Stdio::piped()),
                                Graceful::Kill)?;
        let mut out = p.child_mut().stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let q = queue.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            let mut have = 0;
            loop {
                match out.read(&mut buf[have..]) {
                    Ok(0) | Err(_) => break, // helper ended (stream stopped)
                    Ok(n) => have += n,
                }
                let whole = have - have % 4;
                let samples = buf[..whole].chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                push_samples(&q, samples, RATE, CHANNELS);
                buf.copy_within(whole..have, 0);
                have -= whole;
            }
        });
        Ok(Captured { rate: RATE, channels: CHANNELS, queue, _guard: Box::new(p) })
    }
}

// ---------------------------------------------------------------------------------------------
// Windows loopback capture
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod loopback {
    use super::{Captured, push_samples};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    /// Stops the capture thread (which owns the cpal stream) when dropped.
    struct Stopper {
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Stopper {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    /// The default output (recorded as loopback), or with `mic` the default input.
    fn device_for(mic: bool) -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
        let host = cpal::default_host();
        if mic {
            let dev = host.default_input_device().ok_or("no microphone")?;
            let cfg = dev.default_input_config().map_err(|e| format!("microphone: {e}"))?;
            return Ok((dev, cfg));
        }
        let dev = host.default_output_device().ok_or("no default sound output device")?;
        let cfg = dev.default_output_config().map_err(|e| format!("sound output device: {e}"))?;
        Ok((dev, cfg))
    }

    fn device() -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
        device_for(false)
    }

    /// Default output device and its mix format (checks loopback is possible at all).
    pub fn describe() -> Result<String, String> {
        let (dev, cfg) = device()?;
        let name = dev.description().map(|d| d.to_string()).unwrap_or_else(|_| "default output".into());
        Ok(format!("{name}, {} Hz, {} ch", cfg.sample_rate(), cfg.channels()))
    }

    fn build<T>(dev: &cpal::Device, cfg: &cpal::StreamConfig, q: Arc<Mutex<VecDeque<f32>>>) -> Result<cpal::Stream, String>
    where
        T: SizedSample + Send + 'static,
        f32: FromSample<T>,
    {
        let (rate, ch) = (cfg.sample_rate, cfg.channels);
        let mut warned = false;
        dev.build_input_stream(
            *cfg,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                push_samples(&q, data.iter().map(|s| s.to_sample::<f32>()), rate, ch);
            },
            move |e| {
                if !warned {
                    eprintln!("[share] sound capture problem: {e}");
                    warned = true;
                }
            },
            None,
        )
        .map_err(|e| format!("cannot record the sound output (loopback): {e}"))
    }

    pub fn start(mic: bool) -> Result<Captured, String> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (q, stop2) = (queue.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let made = device_for(mic).and_then(|(dev, cfg)| {
                let sc = cfg.config();
                let stream = match cfg.sample_format() {
                    SampleFormat::F32 => build::<f32>(&dev, &sc, q),
                    SampleFormat::I16 => build::<i16>(&dev, &sc, q),
                    SampleFormat::I32 => build::<i32>(&dev, &sc, q),
                    SampleFormat::U8 => build::<u8>(&dev, &sc, q),
                    f => Err(format!("unsupported sound format {f}")),
                }?;
                stream.play().map_err(|e| format!("cannot start sound capture: {e}"))?;
                Ok((stream, sc.sample_rate, sc.channels))
            });
            match made {
                Ok((stream, rate, ch)) => {
                    let _ = tx.send(Ok((rate, ch)));
                    while !stop2.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(50));
                    }
                    drop(stream);
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok((rate, channels))) => {
                let guard = Box::new(Stopper { stop, thread: Some(thread) });
                Ok(Captured { rate, channels, queue, _guard: guard })
            }
            Ok(Err(e)) => Err(e),
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                Err("sound capture did not start".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u32 = 48_000;
    fn ms(n: u64) -> usize {
        (R as u64 * n / 1000) as usize
    }

    fn queue() -> Arc<Mutex<VecDeque<f32>>> {
        Arc::new(Mutex::new(VecDeque::new()))
    }

    fn push(q: &Arc<Mutex<VecDeque<f32>>>, frames: usize, v: f32) {
        q.lock().unwrap().extend(std::iter::repeat_n(v, frames * 2));
    }

    /// Feeds `chunk_ms` chunks with the given timing jitter and capture clock error, pulls 5 ms
    /// at a time for `secs`; returns (output frames that were silence after the start, max level).
    fn run(secs: u64, chunk_ms: u64, late_every: u64, late_ms: u64, clock_ppm: i64) -> (usize, usize) {
        let q = queue();
        let mut inp = Input::new(R, 2, q.clone());
        let mut silent = 0;
        let mut max_level = 0;
        let mut delivered = 0usize;
        let mut held_until = 0u64;
        for tick in 1..=(secs * 1000 / 5) {
            let now_ms = tick * 5;
            // frames produced so far by the capture's clock
            let captured = now_ms as f64 * R as f64 / 1000.0 * (1.0 + clock_ppm as f64 / 1e6);
            // the capture hands over whole chunks; every `late_every` chunks one is held back
            let chunk = ms(chunk_ms);
            if late_every > 0 && (delivered / chunk) as u64 % late_every == late_every - 1 && held_until == 0 {
                held_until = now_ms + late_ms;
            }
            if now_ms >= held_until {
                held_until = 0;
                while delivered + chunk <= captured as usize {
                    push(&q, chunk, 0.5);
                    delivered += chunk;
                }
            }
            let mut mix = vec![0.0f32; ms(5) * 2];
            inp.pull(&mut mix, ms(5), JITTER_MS);
            if now_ms > 200 {
                silent += mix.chunks(2).filter(|f| f[0] == 0.0).count();
            }
            max_level = max_level.max(q.lock().unwrap().len() / 2);
        }
        (silent, max_level)
    }

    #[test]
    fn steady_capture_plays_without_gaps() {
        let (silent, max) = run(10, 10, 0, 0, 0);
        assert_eq!(silent, 0);
        assert!(max <= ms(JITTER_MS as u64 + 20), "{max}");
    }

    #[test]
    fn late_bursty_capture_plays_without_gaps() {
        // a busy PC: every 7th 10 ms chunk comes 25 ms late, then together with the next ones
        let (silent, _) = run(20, 10, 7, 25, 0);
        assert_eq!(silent, 0);
    }

    #[test]
    fn clock_drift_is_followed_without_gaps_or_buildup() {
        for ppm in [-2000, -300, 300, 2000] {
            let (silent, max) = run(60, 10, 0, 0, ppm);
            assert_eq!(silent, 0, "{ppm} ppm");
            assert!(max <= ms(JITTER_MS as u64 + 25), "{ppm} ppm: level grew to {max}");
        }
    }

    #[test]
    fn gaps_become_silence_then_it_refills() {
        let q = queue();
        let mut inp = Input::new(R, 2, q.clone());
        let mut mix = vec![0.0f32; ms(10) * 2];
        push(&q, ms(20), 0.5);
        inp.pull(&mut mix, ms(10), JITTER_MS);
        assert!(mix.iter().all(|v| *v == 0.0), "waits until the buffer is full");
        push(&q, ms(30), 0.5);
        inp.pull(&mut mix, ms(10), JITTER_MS);
        assert!(mix.iter().all(|v| (*v - 0.5).abs() < 1e-6));
        // nothing more arrives (nothing playing): the rest plays, then silence
        let mut out = Vec::new();
        for _ in 0..10 {
            let mut m = vec![0.0f32; ms(10) * 2];
            inp.pull(&mut m, ms(10), JITTER_MS);
            out.extend(m);
        }
        assert!(out[..ms(30) * 2].iter().all(|v| *v > 0.4));
        assert!(out[ms(45) * 2..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn startup_burst_is_skipped() {
        let q = queue();
        let mut inp = Input::new(R, 2, q.clone());
        push(&q, ms(700), 0.5); // PulseAudio hands over a few hundred ms at once
        let mut mix = vec![0.0f32; ms(5) * 2];
        inp.pull(&mut mix, ms(5), JITTER_MS);
        assert!(q.lock().unwrap().len() / 2 <= ms(JITTER_MS as u64), "only the newest is kept");
    }

    #[test]
    fn mixes_converts_rates_and_folds_down_surround() {
        // 44.1 kHz mono 0.25 and 48 kHz 5.1 with only the centre channel at 0.5
        let a = queue();
        a.lock().unwrap().extend(std::iter::repeat_n(0.25f32, 44_100));
        let b = queue();
        for _ in 0..R {
            b.lock().unwrap().extend([0.0, 0.0, 0.5, 0.0, 0.0, 0.0]);
        }
        let mut ia = Input::new(44_100, 1, a);
        let mut ib = Input::new(R, 6, b);
        let mut mix = vec![0.0f32; ms(10) * 2];
        ia.pull(&mut mix, ms(10), JITTER_MS);
        ib.pull(&mut mix, ms(10), JITTER_MS);
        let want = 0.25 + 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        assert!(mix.iter().all(|v| (*v - want).abs() < 1e-4), "{:?}", &mix[..4]);
    }

    #[test]
    fn tone_beeps_once_per_second() {
        let loud = |a: usize, b: usize| (a as u64..b as u64).any(|f| tone_at(f, R).abs() > 0.1);
        assert!(loud(0, ms(100)));
        assert!(!loud(ms(100), ms(1000)));
        assert!(loud(ms(1000), ms(1100)));
    }

    #[test]
    fn exclusions() {
        let v = exclude_list(" Discord.exe|teamspeak||DISCORD, zoom ");
        assert_eq!(v, ["discord", "teamspeak", "zoom"]);
        assert!(is_excluded(&["DiscordCanary.exe"], &v));
        assert!(is_excluded(&["", ".Discord-wrapped"], &v));
        assert!(!is_excluded(&["firefox", "Firefox"], &v));
        assert!(!is_excluded(&["discord"], &[]));
        assert!(is_excluded(&["WEBRTC VoiceEngine"], &exclude_list(DEFAULT_EXCLUDE)));
    }

    #[test]
    fn pulse_names() {
        assert_eq!(parse_default_sink("Server Name: x\nDefault Sink: alsa_output.usb\nDefault Source: y\n").as_deref(),
                   Some("alsa_output.usb"));
        assert_eq!(parse_default_sink("Default Sink: \n"), None);
        assert_eq!(monitor_of("alsa_output.usb"), "alsa_output.usb.monitor");
        assert_eq!(monitor_of("x.monitor"), "x.monitor");
    }

    #[test]
    fn ffmpeg_args_share_one_origin() {
        let feed = Feed::start(Pcm::Tone, Instant::now(), JITTER_MS).unwrap();
        let port = feed.port;
        let live = Live { origin: 1_700_000_000.25, jitter_s: 0.04, feed, _guards: vec![] };
        let v = live.video_input_opts(0.04);
        assert_eq!(v, ["-use_wallclock_as_timestamps", "1", "-itsoffset", "-1700000000.290000"]);
        let a = live.input_args();
        let i = a.iter().position(|x| x == "-itsoffset").unwrap();
        // origin + one 4096-byte packet (10.7 ms) + the jitter buffer (40 ms)
        assert_eq!(a[i + 1], "-1700000000.300667");
        assert_eq!(a.last().cloned(), Some(format!("tcp://127.0.0.1:{port}")));
        assert!(a.windows(2).any(|w| w == ["-f", "f32le"]));
        let o = live.output_args();
        assert!(o.contains(&"libopus".to_string()));
        assert!(o.contains(&"asetpts=N/SR/TB+STARTPTS".to_string()), "gapless sound track");
    }

    #[test]
    fn feed_serves_wall_clock_paced_pcm() {
        use std::io::Read;
        let t0 = Instant::now();
        let q = queue();
        push(&q, R as usize * 2, 0.5);
        let bus: Bus = Arc::new(Mutex::new(vec![Input::new(R, 2, q)]));
        let feed = Feed::start(Pcm::Bus(bus), t0, JITTER_MS).unwrap();
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, feed.port)).unwrap();
        c.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        while t0.elapsed() < Duration::from_millis(600) {
            if let Ok(n) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
        }
        let secs = got.len() as f64 / (R as f64 * 2.0 * 4.0);
        assert!((0.53..0.62).contains(&secs), "{secs}");
        assert_eq!(got.len() % 8, 0);
        drop(feed);
    }
}
