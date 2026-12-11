//! Sharing the sound the sharer hears (system output), muxed as Opus into the same MPEG-TS
//! stream as the video so the two stay in sync.
//!
//! Where the sound comes from:
//! * Linux: the PulseAudio/PipeWire monitor of the default output, recorded by a small helper
//!   ffmpeg (10 ms fragments) that writes raw PCM to us.
//! * Windows: WASAPI loopback (cpal: an input stream on the default *output* device records what
//!   is played).
//! * `--test-source`: a generated beep, once per second. The test pattern flashes a white bar at
//!   the same moments, so the recording shows whether picture and sound line up.
//!
//! All three go the same way: archcast paces the PCM against the wall clock ([`Pacer`]) and
//! serves it to the encoding ffmpeg over a 127.0.0.1 TCP socket (ffmpeg's stdin is taken by the
//! "q" stop key). The pacer fills gaps with silence (WASAPI loopback delivers nothing while
//! nothing plays) and drops a backlog beyond 30 ms (PulseAudio hands over a few hundred ms at
//! once when recording starts), so the sound is never delayed by more than that.
//!
//! Timestamps: both inputs are stamped with the wall clock when ffmpeg reads them
//! (`-use_wallclock_as_timestamps`, one origin via `-itsoffset`, `-copyts`), so picture and sound
//! share one timeline and start together: no sound "pre-roll" ahead of the first picture, which
//! the viewer's short stream probe could not get past. `aresample=async` turns those stamps
//! into a gapless sound track (tiny jitter is smoothed, a start-up burst is trimmed).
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

/// Every timestamp in the stream starts this far above zero: never negative, and the viewer's
/// ffplay (which shows each picture as soon as it is decoded, `setpts=0`) sees the sound clock
/// more than 10 s away from the pictures' and so never holds or drops pictures to "sync" them.
/// Both are played on arrival; they left the sharer together, so they stay together.
const LEAD_S: f64 = 20.0;
/// Opus: low-delay mode, 10 ms frames (~12.5 ms algorithmic delay), plenty for music and voices.
const OPUS: &[&str] = &["-c:a", "libopus", "-b:a", "128k", "-application", "lowdelay", "-frame_duration", "10",
                        "-ar", "48000", "-ac", "2"];
const TONE_RATE: u32 = 48_000;
const TONE_CHANNELS: u16 = 2;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Linux: PulseAudio/PipeWire source name (the default output's monitor).
    #[cfg_attr(windows, allow(dead_code))]
    Pulse(String),
    /// Windows: WASAPI loopback of the default output device.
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
pub fn pick(enabled: bool, test_source: bool, from: &str) -> Option<Source> {
    if !enabled {
        eprintln!("[share] sound: off (--no-audio)");
        return None;
    }
    let picks = crate::sound::parse_list(from);
    let found = if test_source && std::env::var("ARCHCAST_TEST_AUDIO").as_deref() != Ok("system") {
        ffmpeg_has_opus().map(|_| Source::Tone)
    } else if picks != [crate::sound::Pick::System] {
        ffmpeg_has_opus().map(|_| Source::Picked(picks))
    } else {
        ffmpeg_has_opus().and_then(|_| system_source())
    };
    match found {
        Ok(src) => {
            eprintln!("[share] sound: {}", src.label());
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

/// Sound for one ffmpeg stream: the shared time origin, and the PCM feeder if any.
pub struct Live {
    /// Wall-clock origin (Unix seconds) of all timestamps in this stream.
    origin: f64,
    feed: Feed,
}

impl Live {
    pub fn start(src: &Source) -> io::Result<Live> {
        let now = Instant::now();
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
        let origin = unix - LEAD_S;
        let cap = match src {
            Source::Tone => None,
            #[cfg(windows)]
            Source::Loopback => Some(loopback::start(false).map_err(io::Error::other)?),
            #[cfg(not(windows))]
            Source::Pulse(name) => Some(pulse::start(name)?),
            #[cfg(not(windows))]
            Source::Picked(v) => {
                let mix = crate::sound::sys::Mix::start(v.clone()).map_err(io::Error::other)?;
                let mut c = pulse::start(&mix.monitor)?;
                let inner = std::mem::replace(&mut c._guard, Box::new(()));
                c._guard = Box::new((inner, mix)); // the device goes away with the recording
                Some(c)
            }
            #[cfg(windows)]
            Source::Picked(v) => Some(picked_windows(v).map_err(io::Error::other)?),
            #[allow(unreachable_patterns)]
            _ => return Err(io::Error::other("this sound source is not available on this system")),
        };
        let feed = match cap {
            None => Feed::start(Pcm::Tone, TONE_RATE, TONE_CHANNELS, now)?,
            Some(c) => {
                let (rate, ch) = (c.rate, c.channels);
                Feed::start(Pcm::Captured(c), rate, ch, now)?
            }
        };
        Ok(Live { origin, feed })
    }

    /// Input options for the video input (before its `-i`): wall-clock stamps on our origin.
    /// `lag_s`: how much later than the picture the video packets reach ffmpeg (subtracted).
    pub fn video_input_opts(&self, lag_s: f64) -> Vec<String> {
        vec!["-use_wallclock_as_timestamps".into(), "1".into(), "-itsoffset".into(), secs(-(self.origin + lag_s))]
    }

    /// The sound input (goes after the video input).
    pub fn input_args(&self) -> Vec<String> {
        // nothing to probe (the format is given): no start-up delay
        let mut a: Vec<String> = ["-probesize", "32", "-analyzeduration", "0", "-f", "f32le"]
            .map(String::from)
            .to_vec();
        let f = &self.feed;
        a.extend(["-ar".into(), f.rate.to_string(), "-ac".into(), f.channels.to_string()]);
        // stamped when the whole packet (4096 bytes) has arrived: its start was that much earlier
        let packet_s = 4096.0 / (4.0 * f.channels.max(1) as f64 * f.rate.max(1) as f64);
        a.extend(["-use_wallclock_as_timestamps".into(), "1".into(), "-itsoffset".into(), secs(-(self.origin + packet_s))]);
        a.extend(["-i".into(), format!("tcp://127.0.0.1:{}", f.port)]);
        a
    }

    /// Output options: both streams, Opus, keep the shared timestamps.
    pub fn output_args(&self) -> Vec<String> {
        let mut a: Vec<String> = ["-map", "0:v:0", "-map", "1:a:0", "-copyts", "-af", "aresample=async=1000:min_hard_comp=0.02"]
            .map(String::from)
            .to_vec();
        a.extend(OPUS.iter().map(|x| x.to_string()));
        a
    }
}

/// Windows: each chosen sound recorded on its own, mixed by archcast.
#[cfg(windows)]
fn picked_windows(v: &[crate::sound::Pick]) -> Result<Captured, String> {
    use crate::sound::{Input, MIX_RATE, Mixer, Pick, sys};
    let mut inputs = Vec::new();
    let mut guards: Vec<Box<dyn Send>> = Vec::new();
    let mut problems = Vec::new();
    for p in v {
        let r: Result<Vec<Captured>, String> = match p {
            Pick::System => loopback::start(false).map(|c| vec![c]),
            Pick::Mic => loopback::start(true).map(|c| vec![c]),
            Pick::App(exe) => {
                let roots = sys::roots(exe);
                if roots.is_empty() {
                    Err(format!("{exe} is not running"))
                } else {
                    roots
                        .into_iter()
                        .map(|pid| sys::app_capture(pid).map(|(queue, g)| Captured { rate: 48_000, channels: 2, queue, _guard: g }))
                        .collect()
                }
            }
            Pick::Stream { app, .. } => Err(format!("single streams of {app} can only be picked on Linux; pick the whole app")),
        };
        match r {
            Ok(caps) => {
                for c in caps {
                    inputs.push(Input::new(c.rate, c.channels, c.queue.clone()));
                    guards.push(Box::new(c));
                }
            }
            Err(e) => problems.push(format!("{}: {e}", p.label())),
        }
    }
    for e in &problems {
        eprintln!("[share] sound: {e}");
    }
    if inputs.is_empty() {
        return Err("none of the chosen sounds could be recorded".into());
    }
    let m = Mixer::start(inputs, guards);
    let queue = m.queue.clone();
    Ok(Captured { rate: MIX_RATE, channels: 2, queue, _guard: Box::new(m) })
}

fn secs(v: f64) -> String {
    format!("{v:.6}")
}

// ---------------------------------------------------------------------------------------------
// PCM feeder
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

enum Pcm {
    Tone,
    Captured(Captured),
}

/// Serves paced f32le PCM to the one ffmpeg that connects to `127.0.0.1:port`.
struct Feed {
    port: u16,
    rate: u32,
    channels: u16,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    fn start(pcm: Pcm, rate: u32, channels: u16, origin: Instant) -> io::Result<Feed> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = thread::spawn(move || {
            if let Some(conn) = accept(&listener, &stop2) {
                drop(listener); // nobody else gets in
                serve(conn, pcm, rate, channels, origin, &stop2);
            }
        });
        Ok(Feed { port, rate, channels, stop, thread: Some(thread) })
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

fn serve(mut conn: TcpStream, mut pcm: Pcm, rate: u32, channels: u16, origin: Instant, stop: &AtomicBool) {
    let _ = conn.set_nonblocking(false);
    let _ = conn.set_nodelay(true);
    let _ = conn.set_write_timeout(Some(Duration::from_millis(100)));
    let ch = channels as usize;
    let mut pacer = Pacer::new(rate);
    // start "now": what played before ffmpeg was ready is not sent (it would arrive in one burst)
    pacer.written = (origin.elapsed().as_secs_f64() * rate as f64) as u64;
    if let Pcm::Captured(cap) = &pcm {
        cap.queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    let mut pending: Vec<u8> = Vec::new();
    let mut samples: Vec<f32> = Vec::new();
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
        // Only make more once ffmpeg took the last batch; the pacer then catches up (silence
        // for time that passed, the capture's backlog trimmed), so the timeline never slips.
        if pending.is_empty() {
            let target = (origin.elapsed().as_secs_f64() * rate as f64) as u64;
            samples.clear();
            match &mut pcm {
                Pcm::Tone => {
                    // the generator always has exactly the wall clock's worth ready
                    let from = pacer.written;
                    let step = pacer.step(target, target.saturating_sub(from));
                    for f in from..from + step.real {
                        samples.extend(std::iter::repeat_n(tone_at(f, rate), ch));
                    }
                }
                Pcm::Captured(cap) => {
                    let mut q = cap.queue.lock().unwrap_or_else(|e| e.into_inner());
                    let step = pacer.step(target, (q.len() / ch) as u64);
                    q.drain(..step.drop as usize * ch);
                    samples.extend(q.drain(..step.real as usize * ch));
                    samples.extend(std::iter::repeat_n(0.0, step.silence as usize * ch));
                }
            }
            pending.extend(samples.iter().flat_map(|v| v.to_le_bytes()));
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

/// Keeps fed audio on the wall clock: `written` (frames sent) stays within `slack` behind the
/// wall-clock position `target`, and at most `backlog` captured frames wait.
#[derive(Debug)]
pub struct Pacer {
    pub written: u64,
    slack: u64,
    backlog: u64,
}

/// What to do now: discard the `drop` oldest captured frames, send the next `real` ones, then
/// `silence` frames.
#[derive(Debug, PartialEq)]
pub struct Step {
    pub real: u64,
    pub silence: u64,
    pub drop: u64,
}

impl Pacer {
    pub fn new(rate: u32) -> Pacer {
        let ms = |n: u64| rate as u64 * n / 1000;
        Pacer { written: 0, slack: ms(30), backlog: ms(30) }
    }

    pub fn step(&mut self, target: u64, avail: u64) -> Step {
        let room = target.saturating_sub(self.written);
        // more waiting than the clock allows plus `backlog`: the oldest is stale, skip it
        let drop = avail.saturating_sub(room + self.backlog);
        let real = (avail - drop).min(room);
        self.written += real;
        let silence = target.saturating_sub(self.slack).saturating_sub(self.written);
        self.written += silence;
        Step { real, silence, drop }
    }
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
    fn ms(n: u64) -> u64 {
        R as u64 * n / 1000
    }

    #[test]
    fn steady_capture_passes_through() {
        let mut p = Pacer::new(R);
        let mut queued = 0;
        for tick in 1..=1000u64 {
            // capture delivers 10 ms chunks, 10 ms late; we tick every 5 ms
            let target = ms(5 * tick);
            if (5 * tick) % 10 == 0 && 5 * tick >= 20 {
                queued += ms(10);
            }
            let s = p.step(target, queued);
            queued -= s.real + s.drop;
            assert_eq!(s.drop, 0, "tick {tick}");
            if tick > 10 {
                assert_eq!(s.silence, 0, "tick {tick}");
            }
            assert!(p.written <= target && p.written + ms(30) >= target);
        }
    }

    #[test]
    fn gaps_become_silence_and_keep_the_timeline() {
        let mut p = Pacer::new(R);
        // nothing captured for 2 s (nothing playing): only silence, ~30 ms behind the clock
        let s = p.step(ms(2000), 0);
        assert_eq!((s.real, s.silence, s.drop), (0, ms(1970), 0));
        // sound resumes: all of it goes out at once, back on the clock
        let s = p.step(ms(2010), ms(40));
        assert_eq!((s.real, s.silence, s.drop), (ms(40), 0, 0));
        assert_eq!(p.written, ms(2010));
    }

    #[test]
    fn backlog_is_trimmed() {
        let mut p = Pacer::new(R);
        p.step(ms(1000), ms(1000));
        // the capture clock runs fast / a burst arrived: 200 ms more than the wall clock allows
        let s = p.step(ms(1010), ms(210));
        assert_eq!(s.real, ms(10));
        assert_eq!(s.drop, ms(200) - ms(30));
        assert_eq!(p.written, ms(1010));
    }

    #[test]
    fn startup_burst_keeps_the_newest() {
        let mut p = Pacer::new(R);
        // ffmpeg connects 300 ms after the origin; PulseAudio handed over 700 ms at once
        let s = p.step(ms(300), ms(700));
        assert_eq!((s.drop, s.real, s.silence), (ms(370), ms(300), 0));
        assert_eq!(p.written, ms(300));
    }

    #[test]
    fn tone_beeps_once_per_second() {
        let loud = |a: u64, b: u64| (a..b).any(|f| tone_at(f, R).abs() > 0.1);
        assert!(loud(0, ms(100)));
        assert!(!loud(ms(100), ms(1000)));
        assert!(loud(ms(1000), ms(1100)));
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
        let feed = Feed::start(Pcm::Tone, R, 2, Instant::now()).unwrap();
        let port = feed.port;
        let live = Live { origin: 1_700_000_000.25, feed };
        let v = live.video_input_opts(0.04);
        assert_eq!(v, ["-use_wallclock_as_timestamps", "1", "-itsoffset", "-1700000000.290000"]);
        let a = live.input_args();
        let i = a.iter().position(|x| x == "-itsoffset").unwrap();
        assert_eq!(a[i + 1], "-1700000000.260667"); // origin + one 4096-byte packet (10.7 ms)
        assert_eq!(a.last().cloned(), Some(format!("tcp://127.0.0.1:{port}")));
        assert!(a.windows(2).any(|w| w == ["-f", "f32le"]));
        assert!(live.output_args().contains(&"libopus".to_string()));
    }

    #[test]
    fn tone_feed_serves_paced_pcm() {
        use std::io::Read;
        let t0 = Instant::now();
        let feed = Feed::start(Pcm::Tone, R, 2, t0).unwrap();
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, feed.port)).unwrap();
        thread::sleep(Duration::from_millis(200)); // ffmpeg connects a bit after the origin
        c.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut buf = vec![0u8; 1 << 16];
        let mut got = 0;
        while t0.elapsed() < Duration::from_millis(600) {
            if let Ok(n) = c.read(&mut buf) {
                got += n;
            }
        }
        let secs = got as f64 / (R as f64 * 2.0 * 4.0);
        // the wall clock's worth since the origin, including the time before connecting
        assert!((0.55..0.62).contains(&secs), "{secs}");
        assert_eq!(got % 8, 0);
        drop(feed);
    }
}
