//! Quality profiles and the performance check.
//!
//! A profile is a resolution / frame rate / format / bitrate that works well together. Whether
//! it works for two particular PCs depends on four things, all measured, none guessed:
//!
//! 1. the sharer's encoder: frames per second it really encodes at that size ([`bench_encode`]);
//! 2. the viewer's decoder: frames per second it really decodes ([`bench_decode`]);
//! 3. the viewer's display: its refresh rate (more fps than that is never seen);
//! 4. the connection: what really arrives over the encrypted link (speed test, see control).
//!
//! The viewer sends its part (2 and 3) to the sharer as an encrypted control message, so each
//! side sees the recommendation for this exact pair of PCs and this connection.

use crate::media::{self, Codec, Enc, MediaOpts};
use crate::proc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub key: &'static str,
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: Codec,
    pub mbit: u32,
    pub note: &'static str,
}

#[allow(clippy::too_many_arguments)]
const fn p(key: &'static str, name: &'static str, width: u32, height: u32, fps: u32, codec: Codec, mbit: u32, note: &'static str) -> Profile {
    Profile { key, name, width, height, fps, codec, mbit, note }
}

/// From light to heavy. Bitrates are for game footage at that format (desktop needs less).
pub const PROFILES: &[Profile] = &[
    p("desktop", "Desktop 1080p30", 1920, 1080, 30, Codec::H264, 6, "Text, browsing, documents. Light on everything."),
    p("lowband", "Low bandwidth 1080p60 (AV1)", 1920, 1080, 60, Codec::Av1, 8, "Same picture on a weaker upload. Needs an AV1 encoder (RTX 40, Arc, RX 7000)."),
    p("smooth", "Smooth 1080p60", 1920, 1080, 60, Codec::Hevc, 12, "Videos and most games. The safe default."),
    p("fast144", "Competitive 1080p144", 1920, 1080, 144, Codec::Hevc, 30, "Fast games on a 144 Hz display."),
    p("fast240", "Competitive 1080p240", 1920, 1080, 240, Codec::Hevc, 50, "Fast games on a 240 Hz display."),
    p("sharp120", "Sharp 1440p120", 2560, 1440, 120, Codec::Hevc, 40, "High detail and high refresh."),
    p("uhd60", "4K 60", 3840, 2160, 60, Codec::Hevc, 45, "Full detail at 60 fps."),
    p("uhd120", "4K 120", 3840, 2160, 120, Codec::Hevc, 80, "Full detail, high refresh. Needs a fast upload."),
    p("uhd240", "4K 240 (experimental)", 3840, 2160, 240, Codec::Hevc, 150, "At the limit of today's GPUs and home connections."),
];

pub fn find(key: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.key == key)
}

/// One frame of headroom: a stream needs a bit more speed than its frame rate.
const HEADROOM: f64 = 1.1;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn opts(p: &Profile, encoder: &str) -> MediaOpts {
    MediaOpts {
        fps: p.fps,
        bitrate: format!("{}M", p.mbit),
        max_width: p.width,
        monitor: None,
        region: None,
        encoder: encoder.into(),
        codec: p.codec,
        test_source: true,
        latency_ms: 0,
        gamemode: false,
        seconds: None,
        srt_pass: String::new(),
        record_to: None,
        audio: false,
        audio_from: String::new(),
        audio_isolate: true,
        audio_exclude: String::new(),
    }
}

fn frames(p: &Profile) -> u32 {
    (p.fps * 2).clamp(60, 240)
}

/// Test frames: 12 moving pictures repeated, so making them costs almost nothing even at 4K
/// (the measurement is the encoder's, not the test pattern's).
fn source(p: &Profile) -> Vec<String> {
    s(&["-f", "lavfi", "-i", &format!("testsrc2=size={}x{}:rate={},loop=loop=-1:size=12:start=0", p.width, p.height, p.fps)])
}

/// Seconds ffmpeg needs for `args`, or None if it failed.
fn timed(args: &[String], limit: Duration) -> Option<f64> {
    let t = Instant::now();
    let (ok, _) = proc::run_capture("ffmpeg", args, limit)?;
    ok.then(|| t.elapsed().as_secs_f64())
}

/// Time to start ffmpeg and make the test frames (subtracted from the encode time).
fn generator_time(p: &Profile) -> Option<f64> {
    let mut a = s(&["-hide_banner", "-loglevel", "error"]);
    a.extend(source(p));
    a.extend(s(&["-frames:v", &frames(p).to_string(), "-f", "null", "-"]));
    timed(&a, Duration::from_secs(60))
}

/// Frames per second this encoder really reaches for the profile (None: does not work here).
pub fn bench_encode(enc: &Enc, p: &Profile) -> Option<f64> {
    let m = opts(p, "auto");
    let g = generator_time(p)?;
    let mut a = s(&["-hide_banner", "-loglevel", "error"]);
    a.extend(enc.pre_input());
    a.extend(source(p));
    a.extend(s(&["-frames:v", &frames(p).to_string()]));
    a.extend(enc.args(&m, ""));
    a.extend(s(&["-f", "null", "-"]));
    let total = timed(&a, Duration::from_secs(90))?;
    let n = frames(p) as f64;
    // the generator and encoder run in parallel threads; the encoder alone is at least this fast
    Some(n / (total - g).max(n / 5000.0))
}

/// The best working encoder for the profile's format and its speed.
pub fn best_encoder(p: &Profile, pref: &str) -> Option<(Enc, f64)> {
    let m = opts(p, pref);
    let probe_in = s(&["-f", "lavfi", "-i", "color=c=gray:s=1280x720:r=30"]);
    media::candidates(pref)
        .into_iter()
        .filter(|e| media::probe(e, &m, &probe_in, ""))
        .filter_map(|e| bench_encode(&e, p).map(|f| (e, f)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// Frames per second this PC decodes the profile's format at (software, with the threads the
/// video window uses), using a short sample made with any working encoder.
pub fn bench_decode(p: &Profile) -> Option<f64> {
    let dir = std::env::temp_dir().join(format!("archcast-check-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let sample = dir.join(format!("{}.mkv", p.key));
    let m = opts(p, "auto");
    let probe_in = s(&["-f", "lavfi", "-i", "color=c=gray:s=1280x720:r=30"]);
    let enc = media::candidates("auto").into_iter().find(|e| *e == Enc::Cpu || media::probe(e, &m, &probe_in, ""))?;
    let mut a = s(&["-hide_banner", "-loglevel", "error", "-y"]);
    a.extend(enc.pre_input());
    a.extend(source(p));
    a.extend(s(&["-frames:v", &frames(p).to_string()]));
    a.extend(enc.args(&m, ""));
    a.push(sample.to_string_lossy().into());
    let made = timed(&a, Duration::from_secs(180)).is_some();
    let r = made
        .then(|| {
            // as many decoder threads as the video window will use for this stream
            let info = media::StreamInfo { width: p.width, fps: p.fps, kbit: p.mbit as u64 * 1000 };
            let threads = media::decode_threads(Some(info), false).to_string();
            let mut d = s(&["-hide_banner", "-loglevel", "error", "-threads", &threads, "-i"]);
            d.push(sample.to_string_lossy().into());
            d.extend(s(&["-f", "null", "-"]));
            timed(&d, Duration::from_secs(60)).map(|t| frames(p) as f64 / t.max(0.01))
        })
        .flatten();
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// Highest refresh rate among this PC's displays, in Hz.
pub fn display_refresh() -> Option<u32> {
    if cfg!(windows) {
        let ps = crate::proc::run_capture(
            "powershell",
            &s(&["-NoProfile", "-NonInteractive", "-Command",
                 "(Get-CimInstance Win32_VideoController | Measure-Object -Property CurrentRefreshRate -Maximum).Maximum"]),
            Duration::from_secs(20),
        )?;
        return ps.1.trim().parse::<u32>().ok().filter(|r| *r > 0);
    }
    let (ok, out) = crate::proc::run_capture("hyprctl", &s(&["monitors", "-j"]), Duration::from_secs(5))?;
    if !ok {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&out).ok()?;
    v.as_array()?.iter().filter_map(|m| m.get("refreshRate")?.as_f64()).map(|r| r.round() as u32).max()
}

// ---------------------------------------------------------------------------------------------
// Results and recommendations
// ---------------------------------------------------------------------------------------------

/// What one PC measured. Sent to the friend as `info` (hex of [`Caps::to_text`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Caps {
    pub os: String,
    pub refresh: Option<u32>,
    /// (profile key, encode fps, encoder label)
    pub encode: Vec<(String, f64, String)>,
    /// (profile key, decode fps)
    pub decode: Vec<(String, f64)>,
}

impl Caps {
    pub fn to_text(&self) -> String {
        let mut v = vec![format!("os={}", self.os)];
        if let Some(r) = self.refresh {
            v.push(format!("refresh={r}"));
        }
        for (k, f, _) in &self.encode {
            v.push(format!("enc.{k}={f:.0}"));
        }
        for (k, f) in &self.decode {
            v.push(format!("dec.{k}={f:.0}"));
        }
        v.join(";")
    }

    pub fn parse(t: &str) -> Caps {
        let mut c = Caps::default();
        for kv in t.split(';').take(64) {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let f = v.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0);
            match k {
                "os" if v.len() <= 16 => c.os = v.into(),
                "refresh" => c.refresh = v.parse().ok(),
                _ => {
                    if let (Some(key), Some(f)) = (k.strip_prefix("enc."), f)
                        && find(key).is_some() {
                        c.encode.push((key.into(), f, String::new()));
                    } else if let (Some(key), Some(f)) = (k.strip_prefix("dec."), f)
                        && find(key).is_some() {
                        c.decode.push((key.into(), f));
                    }
                }
            }
        }
        c
    }

    pub fn enc(&self, key: &str) -> Option<f64> {
        self.encode.iter().find(|e| e.0 == key).map(|e| e.1)
    }

    pub fn dec(&self, key: &str) -> Option<f64> {
        self.decode.iter().find(|e| e.0 == key).map(|e| e.1)
    }
}

/// How a profile fits: nothing known yet, fine, or the bottlenecks found.
#[derive(Clone, Debug, PartialEq)]
pub enum Fit {
    Unknown,
    Good,
    Limited(Vec<String>),
}

/// Profile fit for streaming from `sharer` to `viewer` over `link_mbit` (measured, if known).
pub fn fit(p: &Profile, sharer: &Caps, viewer: Option<&Caps>, link_mbit: Option<f64>) -> Fit {
    let need = p.fps as f64 * HEADROOM;
    let mut why = Vec::new();
    let mut known = false;
    match sharer.enc(p.key) {
        Some(f) => {
            known = true;
            if f < 1.0 {
                why.push(format!("the sharer cannot encode {} here", p.codec.label()));
            } else if f < need {
                why.push(format!("the sharer's encoder reaches only {f:.0} fps"));
            }
        }
        None if !sharer.encode.is_empty() => why.push(format!("no {} encoder on the sharing PC", p.codec.label())),
        None => {}
    }
    if let Some(v) = viewer {
        if let Some(f) = v.dec(p.key) {
            known = true;
            if f < need {
                why.push(format!("the viewer decodes only {f:.0} fps"));
            }
        }
        if let Some(r) = v.refresh
            && r + 2 < p.fps {
            why.push(format!("the viewer's display shows only {r} Hz"));
        }
    }
    if let Some(l) = link_mbit {
        known = true;
        if l < p.mbit as f64 * 1.25 {
            why.push(format!("the connection carries {l:.0} Mbit/s, this needs about {} Mbit/s", (p.mbit as f64 * 1.25).ceil()));
        }
    }
    match (known, why.is_empty()) {
        (_, false) => Fit::Limited(why),
        (true, true) => Fit::Good,
        (false, true) => Fit::Unknown,
    }
}

/// The heaviest profile that fits (profiles are ordered light to heavy).
pub fn recommend(sharer: &Caps, viewer: Option<&Caps>, link_mbit: Option<f64>) -> Option<&'static Profile> {
    PROFILES.iter().rev().find(|p| fit(p, sharer, viewer, link_mbit) == Fit::Good)
}

/// `archcast check`: measures every profile (or one) on this PC.
pub fn check(only: Option<&str>, encoder: &str) -> Caps {
    let mut caps = Caps { os: if cfg!(windows) { "windows".into() } else { "linux".into() }, ..Default::default() };
    caps.refresh = display_refresh();
    match caps.refresh {
        Some(r) => eprintln!("[check] display: up to {r} Hz"),
        None => eprintln!("[check] display: refresh rate unknown"),
    }
    proc::event("perf", &format!("refresh {}", caps.refresh.unwrap_or(0)));
    for p in PROFILES.iter().filter(|p| only.is_none_or(|k| k == p.key)) {
        if proc::stopping() {
            break;
        }
        let enc = best_encoder(p, encoder);
        let dec = bench_decode(p);
        let (ef, el) = enc.as_ref().map(|(e, f)| (*f, format!("{} on {}", p.codec.label(), e.label()))).unwrap_or((0.0, "none".into()));
        let df = dec.unwrap_or(0.0);
        eprintln!("[check] {:<28} needs {:>3} fps: encode {:>5.0} fps ({el}), decode {:>5.0} fps", p.name, p.fps, ef, df);
        proc::event("perf", &format!("profile {} {ef:.0} {df:.0} {}", p.key, el.replace(' ', "_")));
        caps.encode.push((p.key.into(), ef, el));
        caps.decode.push((p.key.into(), df));
    }
    caps
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(enc: &[(&str, f64)], dec: &[(&str, f64)], refresh: Option<u32>) -> Caps {
        Caps {
            os: "linux".into(),
            refresh,
            encode: enc.iter().map(|(k, f)| (k.to_string(), *f, String::new())).collect(),
            decode: dec.iter().map(|(k, f)| (k.to_string(), *f)).collect(),
        }
    }

    #[test]
    fn profiles_are_sane() {
        let mut keys = std::collections::HashSet::new();
        for p in PROFILES {
            assert!(keys.insert(p.key), "duplicate {}", p.key);
            assert!(p.fps <= media::MAX_FPS && p.mbit <= media::MAX_MBIT && p.width <= 3840);
        }
    }

    #[test]
    fn caps_round_trip_and_reject_junk() {
        let c = caps(&[("smooth", 300.0)], &[("uhd120", 95.0)], Some(144));
        assert_eq!(Caps::parse(&c.to_text()), c);
        let j = Caps::parse("os=linux;enc.bogus=5;dec.smooth=NaN;dec.uhd60=-3;refresh=x");
        assert!(j.encode.is_empty() && j.decode.is_empty() && j.refresh.is_none());
    }

    #[test]
    fn bottlenecks_are_named() {
        let p = find("uhd120").unwrap();
        let sharer = caps(&[("uhd120", 150.0)], &[], None);
        let viewer = caps(&[], &[("uhd120", 90.0)], Some(144));
        match fit(p, &sharer, Some(&viewer), Some(60.0)) {
            Fit::Limited(w) => {
                assert!(w.iter().any(|x| x.contains("decodes only 90")), "{w:?}");
                assert!(w.iter().any(|x| x.contains("connection carries 60")), "{w:?}");
            }
            f => panic!("{f:?}"),
        }
        let p = find("fast240").unwrap();
        let viewer = caps(&[], &[("fast240", 500.0)], Some(144));
        assert!(matches!(fit(p, &caps(&[("fast240", 400.0)], &[], None), Some(&viewer), None), Fit::Limited(_)));
        assert_eq!(fit(p, &Caps::default(), None, None), Fit::Unknown);
    }

    #[test]
    fn recommends_the_heaviest_that_fits() {
        let all: Vec<(&str, f64)> = PROFILES.iter().map(|p| (p.key, 1000.0)).collect();
        let sharer = caps(&all, &[], None);
        let viewer = caps(&[], &all, Some(144));
        // 144 Hz display, 60 Mbit/s: 4K120 (needs 100) and the 240 fps ones are out
        let r = recommend(&sharer, Some(&viewer), Some(60.0)).unwrap();
        assert_eq!(r.key, "uhd60");
        assert_eq!(recommend(&sharer, Some(&viewer), Some(500.0)).unwrap().key, "uhd120");
    }
}
