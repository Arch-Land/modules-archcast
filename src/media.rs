//! Capture, encoding (hardware when available) and playback, driven by the link state.
//!
//! Smooth by default, for videos and games: the sender paces its packets (no keyframe bursts
//! that a home router drops), the video buffer leaves time to resend what was lost, the viewer
//! plays picture and sound in sync with a multi-threaded decoder, and every socket on the way
//! has room for a burst. The "gamemode" plugin trades that safety margin for the lowest delay.
//!
//! * Share: when the friend wants to watch, start capture + encoder as an SRT listener on
//!   127.0.0.1 (the link carries it to the friend). Stop when they stop watching.
//! * Watch: when the friend is streaming, open ffplay (or ffmpeg for `record`) as the SRT caller.
//!
//! Encoder: the first one that works on this PC, tested with a few real frames:
//!   Windows: NVIDIA NVENC, Intel Quick Sync, AMD AMF, then x264 (CPU)
//!   Linux:   VAAPI (Intel/AMD), NVIDIA NVENC, then x264 (CPU)
//! If a GPU encoder fails at runtime, the next stream falls back to the CPU automatically.
//!
//! Capture: Windows uses Desktop Duplication (`ddagrab`, GPU) when available, else `gdigrab`;
//! Linux (wlroots/Hyprland) uses one long-lived `wf-recorder`, so Hyprland asks only once.

use crate::audio;
use crate::link::{FLAG_SHARE, FLAG_STREAMING, FLAG_VIEW, Link};
use crate::proc::{self, Graceful, Proc, event, hidden_cmd, nap, stopping, tool};
use crate::source::{self, Source, Target};
use std::sync::atomic::{AtomicU8, Ordering};
use std::io::{self, Read, Write};
use std::process::{ChildStdin, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_FPS: u32 = 240;
pub const MAX_MBIT: u32 = 250;

#[derive(Clone, Debug)]
pub struct MediaOpts {
    pub fps: u32,
    /// ffmpeg bitrate, e.g. "4M"
    pub bitrate: String,
    pub max_width: u32,
    /// Linux: wf-recorder output (DP-1). Windows: monitor number for ddagrab.
    pub monitor: Option<String>,
    /// Windows: WxH+X+Y on the virtual desktop (gdigrab).
    pub region: Option<String>,
    /// auto | cpu | nvenc | qsv | amf | vaapi
    pub encoder: String,
    /// h264 | hevc | av1 (see [`Codec`]).
    pub codec: Codec,
    pub test_source: bool,
    /// SRT buffer in ms; 0 = automatic from the measured round-trip time.
    pub latency_ms: u32,
    /// "gamemode" plugin: smaller buffers and the fastest encoder settings (still encrypted).
    pub gamemode: bool,
    /// Share: stop the whole program this many seconds after the first stream started.
    pub seconds: Option<u64>,
    /// Derived SRT passphrase (never the shared key itself).
    pub srt_pass: String,
    /// `record`: output file instead of a video window.
    pub record_to: Option<String>,
    /// Share: also send sound (see audio.rs).
    pub audio: bool,
    /// Which sounds (sound.rs `audio_from`); empty = the computer's sound.
    pub audio_from: String,
    /// Keep voice chat apps and archcast's own players out of "Everything I hear".
    pub audio_isolate: bool,
    /// The voice chat apps to keep out (`|`-separated parts of program names).
    pub audio_exclude: String,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn debug_cmd(prog: &str, args: &[String]) {
    if std::env::var_os("ARCHCAST_DEBUG").is_some() {
        eprintln!("[debug] {prog} {}", args.join(" "));
    }
}

/// Input analysis limits: the defaults (5 MB / 5 s) hold back seconds of video at the start,
/// which then stays as permanent delay. Analysis stops as soon as every stream is known, so the
/// time limit only matters with sound: its packets start ~0.2-0.3 s before the first picture
/// (encoder start-up), and the video stream must still be found.
const PROBESIZE: &str = "65536";
const ANALYZE_US: &str = "700000";
/// The friend's stream: a lost first keyframe must not make the video window give up on the
/// picture (it waits for the next keyframe, at most 2 s away). Nothing read while probing is
/// kept (`nobuffer`), so this costs no delay, only a slower start when packets were lost.
const VIEW_PROBESIZE: &str = "8000000";
const VIEW_ANALYZE_US: &str = "3000000";

/// "12M" -> 12000, "2500k" -> 2500 (kbit/s).
pub fn bitrate_kbit(b: &str) -> Option<u64> {
    let t = b.trim();
    let (num, mul) = match t.chars().last()? {
        'M' | 'm' => (&t[..t.len() - 1], 1000.0),
        'k' | 'K' => (&t[..t.len() - 1], 1.0),
        _ => (t, 0.001),
    };
    num.trim().parse::<f64>().ok().map(|v| (v * mul) as u64).filter(|v| *v > 0)
}

/// Encoder rate-control buffer: how far one frame may go over the average. It bounds the size
/// of a keyframe, i.e. the burst the connection must carry. A quarter second keeps fast-moving
/// pictures sharp while the paced sender ([`pace_bytes_per_s`]) drains a keyframe in ~1/6 s.
/// Game mode keeps half a second (it doesn't pace).
fn vbv(m: &MediaOpts) -> String {
    let ms = if m.gamemode { 500 } else { 250 };
    match bitrate_kbit(&m.bitrate) {
        Some(k) => format!("{}k", (k * ms / 1000).max(100)),
        None => m.bitrate.clone(),
    }
}

/// How full the rate-control buffer starts (bits): a quarter. Otherwise the very first keyframe
/// may use the whole buffer, the biggest burst of the stream, right when SRT has not measured the
/// connection yet: the first second of every stream was where pictures broke up most.
fn vbv_init_bits(m: &MediaOpts) -> Option<u64> {
    let ms = if m.gamemode { 500 } else { 250 };
    bitrate_kbit(&m.bitrate).map(|k| k * ms / 4)
}

/// SRT receive buffer (ms). Fixed if set, else automatic from the measured round-trip time:
/// room for two or three resends of a lost packet plus a paced keyframe, min 240 ms, max 2 s.
/// That is what keeps videos and games from freezing on an ordinary home connection; a quarter
/// second more delay doesn't matter when you watch together.
pub fn srt_latency_ms(fixed: u32, rtt_ms: Option<u32>) -> u32 {
    if fixed > 0 {
        return fixed;
    }
    match rtt_ms {
        Some(r) => (r * 4 + 160).clamp(240, 2000),
        None => 400,
    }
}

/// Sender pacing (bytes/s, SRT `maxbw`): 1.5 x the stream's bitrate, at least 4 Mbit/s more.
/// Without it a keyframe leaves at network-card speed and a home router or the provider drops
/// the end of the burst (it can only send at the upload's speed); with it, the burst is spread
/// over ~1/6 s and resends still have room. Measured with a modelled 24 Mbit/s upload carrying
/// a 16 Mbit/s stream at 1 % loss: unpaced, 1700 packets came too late in 15 s; paced, none.
pub fn pace_bytes_per_s(kbit: u64) -> u64 {
    let b = kbit * 1000 / 8;
    (b * 3 / 2).max(b + 500_000)
}

/// SRT buffer (bytes) for one direction: the video buffer plus a second, with a margin; at least
/// SRT's default (~12 MB), at most what its flow window allows.
pub fn srt_buffer_bytes(kbit: u64, latency_ms: u32) -> u64 {
    let b = kbit * 1000 / 8;
    (b * (latency_ms as u64 + 1000) / 1000 * 5 / 4).clamp(12 << 20, 32 << 20)
}

/// Game mode: about 2.5 x RTT (min 40 ms, max 1 s): less delay, less room for resends.
pub fn game_latency_ms(fixed: u32, rtt_ms: Option<u32>) -> u32 {
    if fixed > 0 {
        return fixed;
    }
    match rtt_ms {
        Some(r) => (r * 5 / 2 + 10).clamp(40, 1000),
        None => 120,
    }
}

fn latency_ms(m: &MediaOpts, rtt_ms: Option<u32>) -> u32 {
    if m.gamemode { game_latency_ms(m.latency_ms, rtt_ms) } else { srt_latency_ms(m.latency_ms, rtt_ms) }
}

/// SRT options. `send`: this side sends the stream; `kbit`: the stream's bitrate, if known.
fn srt_params(m: &MediaOpts, rtt_ms: Option<u32>, send: bool, kbit: Option<u64>) -> String {
    let lat = latency_ms(m, rtt_ms);
    let mut p = format!(
        "transtype=live&latency={}&pbkeylen=32&enforced_encryption=1&passphrase={}",
        lat as u64 * 1000,
        m.srt_pass
    );
    // the UDP socket between ffmpeg/ffplay and archcast: room for a burst (see link.rs)
    p.push_str(&format!("&recv_buffer_size={0}&send_buffer_size={0}", crate::link::MEDIA_SOCKET_BUFFER));
    if let Some(k) = kbit {
        p.push_str(&format!("&{}={}", if send { "sndbuf" } else { "rcvbuf" }, srt_buffer_bytes(k, lat)));
        if send && !m.gamemode {
            p.push_str(&format!("&maxbw={}", pace_bytes_per_s(k)));
        }
    }
    p
}

// ---------------------------------------------------------------------------------------------
// What the sharer tells the viewer about its stream
// ---------------------------------------------------------------------------------------------

/// The sharer's stream, sent over the encrypted control channel before it starts
/// (`stream WIDTH FPS KBIT CODEC`), so the viewer can size its decoder and buffers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamInfo {
    pub width: u32,
    pub fps: u32,
    pub kbit: u64,
}

impl StreamInfo {
    pub fn of(m: &MediaOpts) -> StreamInfo {
        StreamInfo { width: m.max_width.max(320), fps: m.fps.max(1), kbit: bitrate_kbit(&m.bitrate).unwrap_or(4000) }
    }

    pub fn message(&self, codec: Codec) -> String {
        format!("stream {} {} {} {}", self.width, self.fps, self.kbit, codec.key())
    }

    /// From the message's words; values outside archcast's own limits are refused.
    pub fn parse(w: &[String]) -> Option<StreamInfo> {
        let n = |i: usize| w.get(i).and_then(|x| x.parse::<u64>().ok());
        let (width, fps, kbit) = (n(1)?, n(2)?, n(3)?);
        ((320..=7680).contains(&width) && (1..=MAX_FPS as u64).contains(&fps) && (100..=MAX_MBIT as u64 * 1000).contains(&kbit))
            .then_some(StreamInfo { width: width as u32, fps: fps as u32, kbit })
    }
}

static PEER_STREAM: Mutex<Option<StreamInfo>> = Mutex::new(None);

/// control.rs: the friend described the stream they are about to send.
pub fn set_peer_stream(i: StreamInfo) {
    *PEER_STREAM.lock().unwrap() = Some(i);
}

fn peer_stream() -> Option<StreamInfo> {
    *PEER_STREAM.lock().unwrap()
}

/// Decoder threads for the video window. More threads decode more pixels per second, but each
/// one holds back a frame (frame threading), so: as many as the stream needs with a 2x margin
/// (game mode: 1x), not more. About 2 for 1080p30, 3 for 1080p60, 8 for 4K60.
pub fn decode_threads(info: Option<StreamInfo>, fast: bool) -> u32 {
    let cores = thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4);
    decode_threads_on(info, fast, cores)
}

/// [`decode_threads`] on a PC with `cores` cores.
fn decode_threads_on(info: Option<StreamInfo>, fast: bool, cores: u32) -> u32 {
    let Some(i) = info else { return if fast { 2 } else { 4 }.min(cores) };
    let w = i.width as f64;
    // in units of 1080p60
    let load = w * w * 9.0 / 16.0 * i.fps as f64 / (1920.0 * 1080.0 * 60.0);
    let t = if fast { (load.ceil() as u32 + 1).min(6) } else { ((load * 2.0).ceil() as u32 + 1).clamp(2, 8) };
    t.clamp(1, cores.max(1))
}

// ---------------------------------------------------------------------------------------------
// Encoders
// ---------------------------------------------------------------------------------------------

/// Video format. H.264 plays everywhere; HEVC and AV1 need about half the bitrate for the same
/// picture, which is what makes 1440p/4K and 144-240 fps practical over a home upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Codec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub fn parse(s: &str) -> Codec {
        match s.trim().to_ascii_lowercase().as_str() {
            "hevc" | "h265" | "h.265" => Codec::Hevc,
            "av1" => Codec::Av1,
            _ => Codec::H264,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
            Codec::Av1 => "av1",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC (H.265)",
            Codec::Av1 => "AV1",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Enc {
    Cpu,
    Nvenc,
    Qsv,
    Amf,
    Vaapi(String),
}

impl Enc {
    /// ffmpeg encoder name for this hardware and video format.
    pub fn codec(&self, c: Codec) -> &'static str {
        match (self, c) {
            (Enc::Cpu, Codec::H264) => "libx264",
            (Enc::Cpu, Codec::Hevc) => "libx265",
            (Enc::Cpu, Codec::Av1) => "libsvtav1",
            (Enc::Nvenc, Codec::H264) => "h264_nvenc",
            (Enc::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Enc::Nvenc, Codec::Av1) => "av1_nvenc",
            (Enc::Qsv, Codec::H264) => "h264_qsv",
            (Enc::Qsv, Codec::Hevc) => "hevc_qsv",
            (Enc::Qsv, Codec::Av1) => "av1_qsv",
            (Enc::Amf, Codec::H264) => "h264_amf",
            (Enc::Amf, Codec::Hevc) => "hevc_amf",
            (Enc::Amf, Codec::Av1) => "av1_amf",
            (Enc::Vaapi(_), Codec::H264) => "h264_vaapi",
            (Enc::Vaapi(_), Codec::Hevc) => "hevc_vaapi",
            (Enc::Vaapi(_), Codec::Av1) => "av1_vaapi",
        }
    }

    pub fn label(&self) -> String {
        match self {
            Enc::Cpu => "CPU (software)".into(),
            Enc::Nvenc => "NVIDIA NVENC (GPU)".into(),
            Enc::Qsv => "Intel Quick Sync (GPU)".into(),
            Enc::Amf => "AMD AMF (GPU)".into(),
            Enc::Vaapi(d) => format!("VAAPI {d} (GPU)"),
        }
    }

    pub fn is_gpu(&self) -> bool {
        *self != Enc::Cpu
    }

    pub(crate) fn pre_input(&self) -> Vec<String> {
        match self {
            Enc::Vaapi(dev) => vec!["-vaapi_device".into(), dev.clone()],
            _ => vec![],
        }
    }

    /// Output-side encoder args. `pre_filter` runs first (e.g. "hwdownload,format=bgra,").
    pub(crate) fn args(&self, m: &MediaOpts, pre_filter: &str) -> Vec<String> {
        let w = m.max_width.max(320);
        let scale = format!("{pre_filter}scale='trunc(min({w},iw)/2)*2':-2");
        let b = m.bitrate.clone();
        let buf = vbv(m);
        let gop = (m.fps * 2).to_string();
        let name = self.codec(m.codec);
        let mut a: Vec<String> = vec!["-vf".into()];
        match self {
            Enc::Cpu => {
                a.push(format!("{scale},format=yuv420p"));
                a.extend(["-c:v".into(), name.into()]);
                match m.codec {
                    Codec::H264 => a.extend(s(&["-preset", "veryfast", "-tune", "zerolatency", "-crf", "23"])),
                    Codec::Hevc => a.extend(s(&["-preset", "ultrafast", "-tune", "zerolatency", "-crf", "26"])),
                    Codec::Av1 => a.extend(s(&["-preset", "12", "-svtav1-params", "rc=0:lookahead=0", "-crf", "35"])),
                }
                a.extend(["-maxrate".into(), b, "-bufsize".into(), buf]);
            }
            Enc::Nvenc => {
                a.push(format!("{scale},format=nv12"));
                a.extend(["-c:v".into(), name.into()]);
                // a faster preset at very high frame rates / 4K keeps one frame's encode well under the frame time
                let preset = if m.gamemode { "p1" } else if m.fps > 120 || m.max_width > 2560 { "p2" } else { "p4" };
                a.extend(s(&["-preset", preset, "-tune", "ll", "-zerolatency", "1", "-rc", "cbr"]));
                a.extend(["-b:v".into(), b.clone(), "-maxrate".into(), b, "-bufsize".into(), buf.clone()]);
            }
            Enc::Qsv => {
                a.push(format!("{scale},format=nv12"));
                a.extend(["-c:v".into(), name.into()]);
                a.extend(s(&["-preset", "veryfast", "-async_depth", "1"]));
                a.extend(["-b:v".into(), b.clone(), "-maxrate".into(), b, "-bufsize".into(), buf.clone()]);
            }
            Enc::Amf => {
                a.push(format!("{scale},format=nv12"));
                a.extend(["-c:v".into(), name.into()]);
                a.extend(s(&["-usage", "ultralowlatency", "-quality", "speed", "-rc", "cbr"]));
                a.extend(["-b:v".into(), b.clone(), "-maxrate".into(), b, "-bufsize".into(), buf.clone()]);
            }
            Enc::Vaapi(_) => {
                a.push(format!("{scale},format=nv12,hwupload"));
                a.extend(["-c:v".into(), name.into()]);
                a.extend(s(&["-rc_mode", "CBR"]));
                a.extend(["-b:v".into(), b.clone(), "-maxrate".into(), b, "-bufsize".into(), buf.clone()]);
            }
        }
        a.extend(["-g".into(), gop]);
        if let Some(bits) = vbv_init_bits(m) {
            a.extend(["-rc_init_occupancy".into(), bits.to_string()]);
        }
        if !(m.codec == Codec::Av1 && *self == Enc::Cpu) {
            a.extend(s(&["-bf", "0"]));
        }
        a
    }

    /// wf-recorder options for this encoder (it encodes itself; same libav as ffmpeg).
    fn wf_args(&self, m: &MediaOpts) -> Vec<String> {
        let b = &m.bitrate;
        let p = |kv: String| ["-p".to_string(), kv];
        let mut a = vec!["-c".to_string(), self.codec(m.codec).to_string()];
        match self {
            Enc::Cpu => {
                let w = m.max_width.max(320);
                a.extend(["-x".into(), "yuv420p".into()]);
                a.extend(["-F".into(), format!("scale='trunc(min({w},iw)/2)*2':-2")]);
                let opts: &[&str] = match m.codec {
                    Codec::H264 => &["preset=veryfast", "tune=zerolatency", "crf=23"],
                    Codec::Hevc => &["preset=ultrafast", "tune=zerolatency", "crf=26"],
                    Codec::Av1 => &["preset=12", "crf=35"],
                };
                for kv in opts {
                    a.extend(p(kv.to_string()));
                }
                a.extend(p(format!("maxrate={b}")));
                a.extend(p(format!("bufsize={}", vbv(m))));
            }
            Enc::Nvenc => {
                a.extend(["-x".into(), "yuv420p".into()]);
                let preset = if m.gamemode { "preset=p1" } else if m.fps > 120 || m.max_width > 2560 { "preset=p2" } else { "preset=p4" };
                for kv in [preset, "tune=ll", "zerolatency=1", "rc=cbr"] {
                    a.extend(p(kv.into()));
                }
                a.extend(p(format!("b={b}")));
                a.extend(p(format!("maxrate={b}")));
                a.extend(p(format!("bufsize={}", vbv(m))));
            }
            Enc::Vaapi(dev) => {
                a.extend(["-d".into(), dev.clone()]);
                a.extend(p("rc_mode=CBR".into()));
                a.extend(p(format!("b={b}")));
                a.extend(p(format!("maxrate={b}")));
                a.extend(p(format!("bufsize={}", vbv(m))));
            }
            Enc::Qsv | Enc::Amf => {}
        }
        a.extend(p(format!("g={}", m.fps * 2)));
        if let Some(bits) = vbv_init_bits(m) {
            a.extend(p(format!("rc_init_occupancy={bits}")));
        }
        if !(m.codec == Codec::Av1 && *self == Enc::Cpu) {
            a.extend(p("bf=0".into()));
        }
        a
    }
}

fn render_nodes() -> Vec<String> {
    (128..136)
        .map(|n| format!("/dev/dri/renderD{n}"))
        .filter(|p| std::path::Path::new(p).exists())
        .collect()
}

/// Encoders to try, best first. An explicit choice still falls back to the CPU.
pub fn candidates(pref: &str) -> Vec<Enc> {
    let vaapi = || render_nodes().into_iter().map(Enc::Vaapi).collect::<Vec<_>>();
    let mut v = match pref.trim().to_ascii_lowercase().as_str() {
        "cpu" | "x264" | "libx264" => vec![],
        "nvenc" | "nvidia" => vec![Enc::Nvenc],
        "qsv" | "intel" => vec![Enc::Qsv],
        "amf" | "amd" => vec![Enc::Amf],
        "vaapi" => vaapi(),
        _ if cfg!(windows) => vec![Enc::Nvenc, Enc::Qsv, Enc::Amf],
        _ => {
            let mut v = vaapi();
            v.push(Enc::Nvenc);
            v
        }
    };
    v.push(Enc::Cpu);
    v
}

/// Encodes a few frames from `input` to check that an encoder really works here.
pub(crate) fn probe(enc: &Enc, m: &MediaOpts, input: &[String], pre_filter: &str) -> bool {
    let mut a = s(&["-hide_banner", "-loglevel", "error"]);
    a.extend(enc.pre_input());
    a.extend(input.iter().cloned());
    a.extend(s(&["-frames:v", "5"]));
    a.extend(enc.args(m, pre_filter));
    a.extend(s(&["-f", "null", "-"]));
    debug_cmd("ffmpeg", &a);
    proc::run_capture("ffmpeg", &a, Duration::from_secs(20)).is_some_and(|(ok, _)| ok)
}

fn lavfi_probe_input() -> Vec<String> {
    s(&["-f", "lavfi", "-i", "color=c=gray:s=1280x720:r=30"])
}

/// Picks the first working encoder for this capture (tests the real pipeline on Windows).
pub fn pick_encoder(m: &MediaOpts, cap: &Capture) -> Enc {
    let (input, pre) = match cap {
        Capture::Wayland(..) => (lavfi_probe_input(), String::new()),
        c => c.input(m),
    };
    for enc in candidates(&m.encoder) {
        if enc == Enc::Cpu || probe(&enc, m, &input, &pre) {
            return enc;
        }
        eprintln!("[share] {} not available here", enc.label());
    }
    Enc::Cpu
}

/// `doctor`: which encoders work on this PC.
pub fn encoder_report(m: &MediaOpts) -> Vec<(Enc, bool)> {
    candidates("auto")
        .into_iter()
        .map(|e| {
            let ok = e == Enc::Cpu || probe(&e, m, &lavfi_probe_input(), "");
            (e, ok)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Capture {
    Test,
    /// No picture (sound only): a small black frame, a few per second.
    Blank,
    /// Windows GDI (CPU copy), optionally a region of the virtual desktop.
    Gdi(Option<(String, String, String)>),
    /// Windows Desktop Duplication (GPU), monitor index.
    Dda(u32),
    /// Windows: one window by gdigrab input spec (hwnd=0x... or title=...).
    GdiWindow(String),
    /// Linux wlroots via wf-recorder: output name (-o) and/or geometry "X,Y WxH" (-g).
    Wayland(Option<String>, Option<String>),
}

impl Capture {
    pub fn label(&self) -> String {
        match self {
            Capture::Test => "test pattern".into(),
            Capture::Blank => "no picture".into(),
            Capture::Gdi(None) => "whole desktop (GDI)".into(),
            Capture::Gdi(Some((sz, x, y))) => format!("region {sz}+{x}+{y} (GDI)"),
            Capture::Dda(i) => format!("monitor {i} (Desktop Duplication, GPU)"),
            Capture::GdiWindow(w) => format!("window {w} (GDI)"),
            Capture::Wayland(o, g) => match (o, g) {
                (_, Some(g)) => format!("area {g} (wf-recorder)"),
                (Some(o), None) => format!("monitor {o} (wf-recorder)"),
                (None, None) => "the screen (wf-recorder)".into(),
            },
        }
    }

    /// ffmpeg input args + filter prefix needed before scaling.
    fn input(&self, m: &MediaOpts) -> (Vec<String>, String) {
        let fps = m.fps.to_string();
        match self {
            Capture::Test => {
                // ARCHCAST_TEST_CLOCK=1: stamp the sender's wall clock (ms) on each frame, to
                // measure the delay end to end (compare with the viewer's clock). It retimes the
                // frames, so the test beep is not in sync with the picture in that mode.
                let clock = if std::env::var_os("ARCHCAST_TEST_CLOCK").is_some() {
                    "settb=1/1000,setpts=RTCTIME/1000,drawtext=text='%{pts\\:flt}':fontsize=48:fontcolor=white:\
                     box=1:boxcolor=black:x=20:y=60,setpts=N/FRAME_RATE/TB,"
                        .to_string()
                } else {
                    String::new()
                };
                // White bar for the first 100 ms of every second: the test beep plays at the same
                // moments. Paced by the `realtime` filter (`-re` doesn't pace wall-clock stamped
                // inputs, which is how the stream is stamped when it carries sound).
                let flash = "drawbox=x=0:y=0:w=iw:h=ih/6:color=white:t=fill:enable='lt(mod(t,1),0.1)',";
                // ARCHCAST_TEST_NOISE=1: moving noise over the pattern, as hard to compress as a
                // fast game or video (tests full-bitrate streams)
                let flash = if std::env::var_os("ARCHCAST_TEST_NOISE").is_some() {
                    format!("{flash}noise=alls=30:allf=t,")
                } else {
                    flash.to_string()
                };
                (s(&["-f", "lavfi", "-i", &format!("testsrc2=size=1280x720:rate={fps},realtime")]), format!("{flash}{clock}"))
            }
            Capture::Blank => (s(&["-f", "lavfi", "-i", "color=c=black:s=640x360:r=5"]), String::new()),
            Capture::Gdi(region) => {
                let mut a = s(&["-f", "gdigrab", "-draw_mouse", "1", "-framerate", &fps]);
                if let Some((size, x, y)) = region {
                    a.extend(["-offset_x".into(), x.clone(), "-offset_y".into(), y.clone(), "-video_size".into(), size.clone()]);
                }
                a.extend(s(&["-i", "desktop"]));
                (a, String::new())
            }
            Capture::Dda(i) => (
                s(&["-f", "lavfi", "-i", &format!("ddagrab=output_idx={i}:framerate={fps}:draw_mouse=1")]),
                "hwdownload,format=bgra,".into(),
            ),
            Capture::GdiWindow(w) => (s(&["-f", "gdigrab", "-draw_mouse", "1", "-framerate", &fps, "-i", w]), String::new()),
            Capture::Wayland(..) => (vec![], String::new()),
        }
    }
}

/// "1920x1080+1920+0" -> ("1920x1080", "1920", "0"). Offsets may be negative ("+-1920").
pub fn parse_region(r: &str) -> Option<(String, String, String)> {
    let mut parts = r.trim().splitn(3, '+');
    let size = parts.next()?;
    let x: i64 = parts.next()?.parse().ok()?;
    let y: i64 = parts.next()?.parse().ok()?;
    let (w, h) = size.split_once('x')?;
    if w.parse::<u32>().ok()? == 0 || h.parse::<u32>().ok()? == 0 {
        return None;
    }
    Some((size.to_string(), x.to_string(), y.to_string()))
}

/// The source the share loop uses now: the GUI can change it while connected ("source SPEC").
static SOURCE: Mutex<Option<String>> = Mutex::new(None);

pub fn set_source(spec: &str) {
    *SOURCE.lock().unwrap() = Some(spec.trim().to_string());
}

fn current_source(m: &MediaOpts) -> Source {
    let spec = SOURCE.lock().unwrap().clone().or_else(|| m.monitor.clone()).unwrap_or_default();
    Source::parse(&spec)
}

/// GUI: did the user allow sharing for this connection? 0 = not asked yet, 1 = yes, 2 = no.
static CONSENT: AtomicU8 = AtomicU8::new(0);

pub fn set_consent(allow: bool) {
    CONSENT.store(if allow { 1 } else { 2 }, Ordering::SeqCst);
}

/// Turns a concrete target into an ffmpeg/wf-recorder capture.
pub fn pick_capture(m: &MediaOpts, target: &Target) -> Capture {
    if m.test_source {
        return Capture::Test;
    }
    if *target == Target::Blank {
        return Capture::Blank;
    }
    if !cfg!(windows) {
        return match target {
            Target::Region { x, y, w, h } => Capture::Wayland(None, Some(format!("{x},{y} {w}x{h}"))),
            Target::Output(o) => Capture::Wayland(o.clone(), None),
            _ => Capture::Wayland(None, None),
        };
    }
    if let Some(r) = &m.region {
        if let Some(reg) = parse_region(r) {
            return Capture::Gdi(Some(reg));
        }
        eprintln!("[share] ignoring region '{r}' (expected e.g. 1920x1080+0+0)");
    }
    match target {
        Target::Region { x, y, w, h } => Capture::Gdi(Some((format!("{w}x{h}"), x.to_string(), y.to_string()))),
        Target::Window { hwnd, title } => {
            // newer ffmpeg captures a window by handle (survives title changes); older by title
            let by_hwnd = format!("hwnd={hwnd}");
            let probe = s(&["-hide_banner", "-loglevel", "error", "-f", "gdigrab", "-i", &by_hwnd, "-frames:v", "1", "-f", "null", "-"]);
            if proc::run_capture("ffmpeg", &probe, Duration::from_secs(10)).is_some_and(|(ok, _)| ok) {
                Capture::GdiWindow(by_hwnd)
            } else {
                Capture::GdiWindow(format!("title={title}"))
            }
        }
        _ => {
            let probe = s(&["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                            "ddagrab=output_idx=0:framerate=5",
                            "-frames:v", "2", "-vf", "hwdownload,format=bgra", "-f", "null", "-"]);
            if proc::run_capture("ffmpeg", &probe, Duration::from_secs(15)).is_some_and(|(ok, _)| ok) {
                Capture::Dda(0)
            } else {
                eprintln!("[share] GPU screen capture (Desktop Duplication) unavailable, using GDI capture");
                Capture::Gdi(None)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Share
// ---------------------------------------------------------------------------------------------

/// Long-lived wf-recorder whose MPEG-TS output is relayed into the current per-viewer ffmpeg.
struct Wayland {
    rec: Proc,
    cap: Capture,
    sink: Arc<Mutex<Option<ChildStdin>>>,
    enc: Enc,
}

impl Wayland {
    fn start(m: &MediaOpts, enc: &Enc, cap: &Capture) -> io::Result<Wayland> {
        let mut a = s(&["-y", "-D", "-r", &m.fps.to_string()]);
        if let Capture::Wayland(out, geometry) = cap {
            if let Some(o) = out {
                a.extend(["-o".into(), o.clone()]);
            }
            if let Some(g) = geometry {
                a.extend(["-g".into(), g.clone()]);
            }
        }
        a.extend(enc.wf_args(m));
        a.extend(s(&["-m", "mpegts", "-f", "/dev/stdout"]));
        debug_cmd("wf-recorder", &a);
        if let Some(h) = source::permission_hint() {
            eprintln!("[share] {h}");
        }
        let mut rec = Proc::spawn(hidden_cmd(tool("wf-recorder"))
                .args(&a)
                .stdin(Stdio::null()) // never block on its interactive output picker
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
            Graceful::Interrupt,
        )?;
        let mut out = rec.child_mut().stdout.take().expect("piped stdout");
        let sink: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(None));
        let sink2 = sink.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut g = sink2.lock().unwrap();
                if let Some(w) = g.as_mut()
                    && w.write_all(&buf[..n]).is_err() {
                        *g = None; // that ffmpeg ended; keep capturing for the next one
                    }
            }
        });
        Ok(Wayland { rec, cap: cap.clone(), sink, enc: enc.clone() })
    }
}

fn share_url(link: &Link, m: &MediaOpts) -> String {
    let kbit = bitrate_kbit(&m.bitrate);
    format!("srt://127.0.0.1:{}?mode=listener&{}", link.share_port, srt_params(m, link.rtt_ms(), true, kbit))
}

fn spawn_stream(link: &Link, m: &MediaOpts, cap: &Capture, enc: &Enc, wl: &mut Option<Wayland>,
                av: Option<&audio::Live>) -> io::Result<Proc> {
    // no muxer delay/preload: packets go out as soon as they are encoded
    let out = s(&["-f", "mpegts", "-muxdelay", "0", "-muxpreload", "0", "-flush_packets", "1"]);
    let url = share_url(link, m);
    if matches!(cap, Capture::Wayland(..)) {
        if wl.as_mut().is_some_and(|w| w.rec.try_wait().is_some() || w.enc != *enc || w.cap != *cap) {
            *wl = None;
        }
        if wl.is_none() {
            *wl = Some(Wayland::start(m, enc, cap)?);
        }
        let w = wl.as_ref().expect("just started");
        let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats", "-stats_period", "2",
                        // no `-fflags nobuffer` here: with stream copy it can drop everything
                        "-probesize", PROBESIZE, "-analyzeduration", ANALYZE_US]);
        match av {
            Some(x) => {
                a.extend(x.video_input_opts(wayland_video_lag(m)));
                a.extend(s(&["-thread_queue_size", "64", "-f", "mpegts", "-i", "-"]));
                a.extend(x.input_args());
                a.extend(x.output_args());
                a.extend(s(&["-c:v", "copy"]));
            }
            None => a.extend(s(&["-f", "mpegts", "-i", "-", "-c", "copy"])),
        }
        a.extend(out);
        a.push(url);
        debug_cmd("ffmpeg", &a);
        let mut p = Proc::spawn(hidden_cmd(tool("ffmpeg")).args(&a).stdin(Stdio::piped()), Graceful::Kill)?;
        *w.sink.lock().unwrap() = p.child_mut().stdin.take();
        return Ok(p);
    }
    let (input, pre) = cap.input(m);
    let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats", "-stats_period", "2"]);
    a.extend(enc.pre_input());
    if let Some(x) = av {
        a.extend(x.video_input_opts(0.0));
    }
    // room between capture and encoder: a frame that takes long to encode (a scene change)
    // never blocks the capture
    a.extend(s(&["-thread_queue_size", "64"]));
    a.extend(input);
    if let Some(x) = av {
        a.extend(x.input_args());
        a.extend(x.output_args());
    }
    a.extend(enc.args(m, &pre));
    a.extend(out);
    a.push(url);
    debug_cmd("ffmpeg", &a);
    Proc::spawn(hidden_cmd(tool("ffmpeg")).args(&a), Graceful::QuitKey)
}

/// Linux: wf-recorder's frames reach our ffmpeg about one frame late (an MPEG-TS video packet is
/// complete only when the next one starts), plus its encoding time; the sound is stamped when it
/// was captured. Taking this off the video's wall-clock stamps lines them up again.
fn wayland_video_lag(m: &MediaOpts) -> f64 {
    1.0 / m.fps.max(1) as f64 + 0.010
}

fn audio_opts(m: &MediaOpts) -> audio::Opts {
    let mut o = audio::Opts::new(m.audio_isolate, &m.audio_exclude);
    o.sync_delay_ms = sync_delay_ms(m);
    o
}

/// How much longer the picture takes than the sound to reach the viewer's screen: the frames
/// its decoder threads hold ([`decode_threads`], as the viewer will pick them), one for encoding
/// and decoding, and a margin. The sound is held back that much (see audio::Opts). Game mode
/// shows pictures as they come, so there's nothing to wait for.
pub fn sync_delay_ms(m: &MediaOpts) -> u32 {
    if m.gamemode {
        return 0;
    }
    let threads = decode_threads_on(Some(StreamInfo::of(m)), false, 8);
    threads * 1000 / m.fps.max(1) + 15
}

/// Starts this stream's sound, if any. A failure only costs the sound.
fn start_audio(src: Option<&audio::Source>, m: &MediaOpts) -> Option<audio::Live> {
    match audio::Live::start(src?, &audio_opts(m)) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("[share] sound not shared this time ({e}); sending video only");
            None
        }
    }
}

/// Runs until stop: streams whenever I share and the friend watches.
pub fn share_loop(link: &Link, m: &MediaOpts) {
    let mut setup: Option<(Enc, Option<audio::Source>)> = None;
    let mut last_problem = String::new();
    let mut wl: Option<Wayland> = None;
    let mut deadline: Option<Instant> = None;
    let mut last_state = "";
    let mut state = |s: &'static str| {
        if s != last_state {
            event("share", s);
            last_state = s;
        }
    };
    loop {
        if stopping() {
            break;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            eprintln!("[share] --seconds reached");
            proc::request_stop();
            break;
        }
        let sharing = link.flags() & FLAG_SHARE != 0;
        // nothing is captured before the end-to-end keys exist (a key rotation while streaming
        // only pauses the packets for a moment: the running stream is kept)
        if !(sharing && link.peer().has(FLAG_VIEW) && link.secure()) {
            if !sharing && wl.is_some() {
                wl = None; // sharing turned off: release the screen capture
            }
            state(if sharing { "waiting" } else { "off" });
            link.wait_change(Duration::from_millis(500));
            continue;
        }
        // GUI: nothing leaves this PC until the user says yes (once per connection)
        if proc::gui_child() && !m.test_source {
            match CONSENT.load(Ordering::SeqCst) {
                1 => {}
                2 => {
                    link.set_flag(FLAG_SHARE, false);
                    eprintln!("[share] you declined: your screen is not shared");
                    CONSENT.store(0, Ordering::SeqCst);
                    continue;
                }
                _ => {
                    state("ask");
                    link.wait_change(Duration::from_millis(300));
                    continue;
                }
            }
        }
        let src = current_source(m);
        let target = if m.test_source {
            Ok(Target::Primary)
        } else {
            source::resolve(&src)
        };
        let mut target = match target {
            Ok(t) => t,
            Err(e) => {
                if e != last_problem {
                    eprintln!("[share] cannot share {src}: {e}");
                    last_problem = e;
                }
                state("error");
                if nap(Duration::from_secs(1)) {
                    break;
                }
                continue;
            }
        };
        last_problem.clear();
        let cap = pick_capture(m, &target);
        let (enc, sound) = setup.get_or_insert_with(|| {
            eprintln!("[share] preparing the encoder...");
            let enc = pick_encoder(m, &cap);
            event("encoder", &enc.label());
            let sound = audio::pick(m.audio, m.test_source, &m.audio_from, &audio_opts(m));
            (enc, sound)
        });
        eprintln!("[share] sharing {}; capture: {}; encoder: {}", target.label(), cap.label(), enc.label());
        event("source", &target.label());
        if m.latency_ms == 0 {
            // automatic buffer: needs a round-trip measurement (normally there within ~1 s)
            let rtt = link.wait_rtt(Duration::from_secs(3));
            eprintln!(
                "[share] round trip {} -> video buffer {} ms",
                rtt.map(|r| format!("{r} ms")).unwrap_or_else(|| "unknown".into()),
                latency_ms(m, rtt)
            );
        }
        if m.gamemode {
            eprintln!("[share] game mode: lowest delay (still end-to-end encrypted)");
        } else if let Some(k) = bitrate_kbit(&m.bitrate) {
            eprintln!("[share] sending paced at up to {} Mbit/s (smooth mode)", pace_bytes_per_s(k) * 8 / 1_000_000);
        }
        // the viewer sizes its decoder and buffers from this (sent a few times: it's UDP)
        let info = StreamInfo::of(m).message(m.codec);
        for _ in 0..3 {
            link.send_ctrl(info.as_bytes());
        }
        let av = start_audio(sound.as_ref(), m);
        let mut p = match spawn_stream(link, m, &cap, enc, &mut wl, av.as_ref()) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[share] cannot start capture: {e}{}", missing_hint(&e));
                state("error");
                if nap(Duration::from_secs(5)) {
                    break;
                }
                continue;
            }
        };
        eprintln!("[share] friend is watching: sending your screen");
        state("streaming");
        link.set_flag(FLAG_STREAMING, true);
        if deadline.is_none() {
            deadline = m.seconds.map(|s| Instant::now() + Duration::from_secs(s));
        }
        let mut checked = Instant::now();
        let mut moved = false;
        let exit = loop {
            if let Some(st) = p.try_wait() {
                break Some(st);
            }
            // follow the mouse / focus / a moving window; a new source from the GUI
            if checked.elapsed() >= Duration::from_millis(500) {
                checked = Instant::now();
                let now = current_source(m);
                let resolved = if !m.test_source && (now != src || now.is_dynamic()) { Some(source::resolve(&now)) } else { None };
                if let Some(Err(e)) = &resolved {
                    // the window/tab/app/workspace is gone or hidden: never keep sending that
                    // area of the screen (it now shows something else). Paused until it's back.
                    eprintln!("[share] paused: {e}");
                    moved = true;
                    break None;
                }
                if let Some(Ok(t)) = resolved
                    && t != target
                {
                    let new_cap = pick_capture(m, &t);
                    // Linux: swap only wf-recorder; the relay ffmpeg and the friend's video keep going
                    if let (Capture::Wayland(..), Some(old)) = (&new_cap, wl.take()) {
                        let pipe = old.sink.lock().unwrap().take();
                        drop(old);
                        match Wayland::start(m, enc, &new_cap) {
                            Ok(w) => {
                                *w.sink.lock().unwrap() = pipe;
                                wl = Some(w);
                                eprintln!("[share] now sharing {}", t.label());
                                event("source", &t.label());
                                target = t;
                                continue;
                            }
                            Err(e) => eprintln!("[share] cannot switch to {}: {e}", t.label()),
                        }
                    }
                    moved = true;
                    break None;
                }
            }
            if wl.as_mut().is_some_and(|w| w.rec.try_wait().is_some()) {
                break None; // wf-recorder died: handled below
            }
            let want = link.flags() & FLAG_SHARE != 0 && link.peer().has(FLAG_VIEW);
            if stopping() || !want || deadline.is_some_and(|d| Instant::now() >= d) {
                break None;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let ran = p.started.elapsed();
        p.stop();
        if moved {
            continue; // same session, new target: restart the capture right away
        }
        link.set_flag(FLAG_STREAMING, false);
        let rec_died = wl.as_mut().and_then(|w| w.rec.try_wait());
        if let Some(st) = rec_died {
            eprintln!(
                "[share] wf-recorder stopped ({st}): the screen capture was refused or the monitor is gone. {}",
                source::permission_hint().unwrap_or_else(|| "Pick the screen again in archcast.".into())
            );
            wl = None;
        }
        let failed = exit.is_some_and(|st| !st.success()) || rec_died.is_some();
        if failed && ran < Duration::from_secs(8) && enc.is_gpu() {
            eprintln!("[share] {} failed; switching to CPU encoding", enc.label());
            *enc = Enc::Cpu;
            event("encoder", &enc.label());
        } else if failed && ran < Duration::from_secs(8) && av.is_some() {
            eprintln!("[share] the stream with sound failed; continuing without sound");
            *sound = None;
        }
        if let Some(st) = exit
            && !stopping() {
                eprintln!("[share] stream ended ({st}); restarting it when the friend watches again");
            }
        if nap(Duration::from_secs(1)) {
            break;
        }
    }
    link.set_flag(FLAG_STREAMING, false);
    event("share", "off");
}

fn missing_hint(e: &io::Error) -> &'static str {
    if e.kind() != io::ErrorKind::NotFound {
        ""
    } else if cfg!(windows) {
        " (ffmpeg not found: reinstall archcast or run `archcast doctor`)"
    } else {
        " (not installed? sudo pacman -S --needed ffmpeg wf-recorder)"
    }
}

// ---------------------------------------------------------------------------------------------
// Watch / record
// ---------------------------------------------------------------------------------------------

fn spawn_viewer(link: &Link, m: &MediaOpts, info: Option<StreamInfo>) -> io::Result<Proc> {
    let url = format!(
        "srt://127.0.0.1:{}?mode=caller&connect_timeout=4000&{}",
        link.view_port,
        srt_params(m, link.rtt_ms(), false, info.map(|i| i.kbit))
    );
    if let Some(out) = &m.record_to {
        let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats", "-stats_period", "2", "-y",
                            "-probesize", VIEW_PROBESIZE, "-analyzeduration", VIEW_ANALYZE_US, "-f", "mpegts", "-i"]);
        a.push(url);
        a.extend(s(&["-c", "copy", out]));
        debug_cmd("ffmpeg", &a);
        return Proc::spawn(hidden_cmd(tool("ffmpeg")).args(&a), Graceful::QuitKey);
    }
    let a = viewer_args(&url, info, m.gamemode);
    debug_cmd("ffplay", &a);
    Proc::spawn(hidden_cmd(tool("ffplay")).args(&a).stdin(Stdio::null()), Graceful::Kill)
}

/// The video window (ffplay).
/// * Smooth (default): picture and sound play on their timestamps, in sync, with the sound as
///   the clock; a picture that comes too late is skipped instead of piling up. SRT already
///   delivers everything at a steady delay, so nothing waits beyond that.
/// * Game mode: each picture is shown the moment it is decoded (`setpts=0`), sound as it comes.
///
/// Both: a decoder with enough threads for the stream ([`decode_threads`]; `low_delay`, which
/// turns frame threading off, only when one thread is enough) and no input limit (`-infbuf`: a
/// slow moment of the decoder must never stop the reading, or the sound would starve too).
fn viewer_args(url: &str, info: Option<StreamInfo>, fast: bool) -> Vec<String> {
    let threads = decode_threads(info, fast);
    let mut a = s(&["-hide_banner", "-loglevel", "warning", "-nostats", "-window_title", "archcast: friend's screen",
                    "-fflags", "nobuffer", "-infbuf", "-framedrop", "-autoexit", "-threads", &threads.to_string()]);
    if threads == 1 {
        a.extend(s(&["-flags", "low_delay"]));
    }
    if fast {
        a.extend(s(&["-vf", "setpts=0"]));
    }
    a.extend(s(&["-probesize", VIEW_PROBESIZE, "-analyzeduration", VIEW_ANALYZE_US, "-f", "mpegts", "-i", url]));
    a
}

/// Runs until stop: shows (or records) the friend's screen whenever they stream.
/// Returns true for `record` when a recording was completed.
pub fn view_loop(link: &Link, m: &MediaOpts) -> bool {
    let what = if m.record_to.is_some() { "record" } else { "view" };
    let mut last_state = "";
    let mut state = |s: &'static str| {
        if s != last_state {
            event("view", s);
            last_state = s;
        }
    };
    let mut recorded = false;
    loop {
        if stopping() {
            break;
        }
        let watching = link.flags() & FLAG_VIEW != 0;
        if !(watching && link.peer().has(FLAG_STREAMING) && link.secure()) {
            state(if watching { "waiting" } else { "off" });
            link.wait_change(Duration::from_millis(500));
            continue;
        }
        // the sharer describes its stream just before it starts (older versions don't)
        let wait = Instant::now();
        while peer_stream().is_none() && wait.elapsed() < Duration::from_millis(700) && !stopping() {
            thread::sleep(Duration::from_millis(20));
        }
        let info = peer_stream();
        if m.record_to.is_none() {
            eprintln!(
                "[view] {}; decoder threads: {}; {}",
                info.map(|i| format!("friend streams up to {} px wide at {} fps, {} Mbit/s", i.width, i.fps, i.kbit / 1000))
                    .unwrap_or_else(|| "friend's stream format unknown (older archcast)".into()),
                decode_threads(info, m.gamemode),
                if m.gamemode { "game mode: each picture shown at once" } else { "picture and sound in sync" }
            );
        }
        let mut p = match spawn_viewer(link, m, info) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[{what}] cannot start: {e}{}", missing_hint(&e));
                state("error");
                if nap(Duration::from_secs(5)) {
                    break;
                }
                continue;
            }
        };
        match &m.record_to {
            Some(f) => eprintln!("[record] recording the friend's screen to {f}"),
            None => eprintln!("[view] opening the friend's screen"),
        }
        state("playing");
        let exit = loop {
            if let Some(st) = p.try_wait() {
                break Some(st);
            }
            let want = link.flags() & FLAG_VIEW != 0 && link.peer().has(FLAG_STREAMING);
            if stopping() || !want {
                break None;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let ran = p.started.elapsed();
        p.stop();
        if m.record_to.is_some() {
            if ran > Duration::from_secs(3) {
                recorded = true;
                eprintln!("[record] stream ended; recording saved");
                break;
            }
            if nap(Duration::from_secs(1)) {
                break;
            }
            continue;
        }
        let Some(st) = exit else { continue }; // we closed it (stream stopped / stop requested)
        if !st.success() && ran < Duration::from_secs(8) {
            eprintln!("[view] could not connect to the friend's stream yet; retrying");
            if nap(Duration::from_secs(1)) {
                break;
            }
            continue;
        }
        // ffplay ended by itself: either the stream ended or the user closed the window.
        if nap(Duration::from_millis(1500)) {
            break;
        }
        if link.peer().has(FLAG_STREAMING) {
            eprintln!("[view] video window closed: stopped watching");
            link.set_flag(FLAG_VIEW, false);
            state("closed");
        }
    }
    event("view", "off");
    recorded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_latency() {
        assert_eq!(srt_latency_ms(300, Some(5)), 300);
        assert_eq!(srt_latency_ms(0, Some(1)), 240);
        assert_eq!(srt_latency_ms(0, Some(40)), 320);
        assert_eq!(srt_latency_ms(0, Some(5000)), 2000);
        assert_eq!(srt_latency_ms(0, None), 400);
        assert_eq!(game_latency_ms(0, Some(10)), 40);
    }

    fn opts(bitrate: &str, gamemode: bool) -> MediaOpts {
        MediaOpts {
            fps: 60,
            bitrate: bitrate.into(),
            max_width: 1920,
            monitor: None,
            region: None,
            encoder: "cpu".into(),
            codec: Codec::Hevc,
            test_source: true,
            latency_ms: 0,
            gamemode,
            seconds: None,
            srt_pass: "x".into(),
            record_to: None,
            audio: true,
            audio_from: String::new(),
            audio_isolate: true,
            audio_exclude: String::new(),
        }
    }

    #[test]
    fn bitrates_buffers_and_pacing() {
        assert_eq!(bitrate_kbit("12M"), Some(12_000));
        assert_eq!(bitrate_kbit("2500k"), Some(2500));
        assert_eq!(bitrate_kbit("bogus"), None);
        assert_eq!(vbv(&opts("12M", false)), "3000k", "a quarter second");
        assert_eq!(vbv(&opts("12M", true)), "6000k", "game mode: half a second");
        // 12 Mbit/s = 1.5 MB/s: paced at 2.25 MB/s; 2 Mbit/s: at least 4 Mbit/s more
        assert_eq!(pace_bytes_per_s(12_000), 2_250_000);
        assert_eq!(pace_bytes_per_s(2_000), 750_000);
        assert_eq!(vbv_init_bits(&opts("12M", false)), Some(750_000), "a quarter of the 3000k buffer");
        assert_eq!(srt_buffer_bytes(6_000, 300), 12 << 20);
        assert_eq!(srt_buffer_bytes(250_000, 2000), 32 << 20);
        let send = srt_params(&opts("12M", false), Some(20), true, Some(12_000));
        assert!(send.contains("&maxbw=2250000") && send.contains("&sndbuf=") && send.contains("latency=240000"), "{send}");
        assert!(send.contains("recv_buffer_size=8388608"));
        let game = srt_params(&opts("12M", true), Some(20), true, Some(12_000));
        assert!(!game.contains("maxbw"), "game mode doesn't pace");
        let view = srt_params(&opts("12M", false), Some(20), false, None);
        assert!(!view.contains("rcvbuf") && !view.contains("maxbw"));
    }

    #[test]
    fn stream_info_and_viewer() {
        let m = opts("45M", false);
        let i = StreamInfo::of(&MediaOpts { max_width: 3840, ..m.clone() });
        let msg = i.message(Codec::Hevc);
        assert_eq!(msg, "stream 3840 60 45000 hevc");
        let w: Vec<String> = msg.split(' ').map(String::from).collect();
        assert_eq!(StreamInfo::parse(&w), Some(i));
        let bad: Vec<String> = "stream 99999 60 45000 hevc".split(' ').map(String::from).collect();
        assert_eq!(StreamInfo::parse(&bad), None);
        let cores = thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4);
        let t = |w: u32, fps: u32, fast: bool| decode_threads(Some(StreamInfo { width: w, fps, kbit: 1000 }), fast);
        assert_eq!(t(1920, 30, false), 2.min(cores));
        assert_eq!(t(1920, 60, false), 3.min(cores));
        assert_eq!(t(3840, 60, false), 8.min(cores));
        assert_eq!(t(1920, 60, true), 2.min(cores));
        // smooth: in sync, no setpts; low_delay only with one thread; never a limited input
        let a = viewer_args("srt://x", Some(StreamInfo { width: 1920, fps: 60, kbit: 12_000 }), false);
        assert!(a.contains(&"-infbuf".to_string()) && !a.contains(&"setpts=0".to_string()));
        assert!(cores < 2 || !a.contains(&"low_delay".to_string()), "frame threads stay on");
        // 1080p60: 3 decoder threads hold 50 ms, +15; 4K60: 8 threads, 133 + 15; game mode: none
        assert_eq!(sync_delay_ms(&m), 65);
        assert_eq!(sync_delay_ms(&MediaOpts { max_width: 3840, ..m.clone() }), 148);
        assert_eq!(sync_delay_ms(&opts("12M", true)), 0);
        let g = viewer_args("srt://x", None, true);
        assert!(g.contains(&"setpts=0".to_string()));
    }

    #[test]
    fn regions() {
        assert_eq!(parse_region("1920x1080+1920+0"), Some(("1920x1080".into(), "1920".into(), "0".into())));
        assert_eq!(parse_region("1280x720+-1280+0").map(|r| r.1), Some("-1280".into()));
        assert_eq!(parse_region("0x1080+0+0"), None);
        assert_eq!(parse_region("1920x1080"), None);
    }

    #[test]
    fn candidates_always_end_with_cpu() {
        for p in ["auto", "cpu", "nvenc", "qsv", "amf", "vaapi", "bogus"] {
            assert_eq!(candidates(p).last(), Some(&Enc::Cpu), "{p}");
        }
        assert_eq!(candidates("cpu"), vec![Enc::Cpu]);
    }
}
