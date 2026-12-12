//! Which sounds to share: none, one or several of the computer's sound (everything I hear),
//! single apps, single playing streams (a browser names its stream after the tab), and the
//! microphone. Chosen independently of the picture: a tab's sound can go with another window's
//! picture, or sound alone with no picture.
//!
//! Setting `audio_from`: entries separated by `|`; empty = the computer's sound.
//!   `system`              everything I hear (default output)
//!   `app:NAME`            one app (Linux: application name or program, Windows: firefox.exe)
//!   `stream:APP:TITLE`    Linux: one playing stream of an app, by its media name
//!   `mic`                 the default microphone
//!
//! Linux: archcast makes a private virtual sound device ("null sink", removed when sharing
//! stops) and links copies of the chosen sounds into it with PipeWire (`pw-link`); you keep
//! hearing everything as before. New streams of a chosen app are linked as they appear.
//! Windows: each chosen app is recorded with process loopback (Windows 10 2004+), the computer's
//! sound with loopback, the microphone as an input; archcast mixes them ([`Mixer`]).
//! No admin rights either way.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    System,
    App(String),
    Stream { app: String, media: String },
    Mic,
}

impl Pick {
    pub fn parse(s: &str) -> Option<Pick> {
        let s = s.trim();
        match s {
            "system" => Some(Pick::System),
            "mic" => Some(Pick::Mic),
            _ => match s.split_once(':') {
                Some(("app", a)) if !a.trim().is_empty() => Some(Pick::App(a.trim().into())),
                Some(("stream", rest)) => {
                    let (app, media) = rest.split_once(':')?;
                    Some(Pick::Stream { app: app.trim().into(), media: media.into() })
                }
                _ => None,
            },
        }
    }

    pub fn spec(&self) -> String {
        match self {
            Pick::System => "system".into(),
            Pick::Mic => "mic".into(),
            Pick::App(a) => format!("app:{a}"),
            Pick::Stream { app, media } => format!("stream:{app}:{}", media.replace('|', "/")),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Pick::System => "Everything I hear".into(),
            Pick::Mic => "My microphone".into(),
            Pick::App(a) => format!("App: {a}"),
            Pick::Stream { app, media } => format!("{app}: {media}"),
        }
    }
}

/// The setting's text -> the picks (empty = the computer's sound).
pub fn parse_list(s: &str) -> Vec<Pick> {
    let v: Vec<Pick> = s.split('|').filter_map(Pick::parse).fold(Vec::new(), |mut v, p| {
        if !v.contains(&p) {
            v.push(p);
        }
        v
    });
    if v.is_empty() { vec![Pick::System] } else { v }
}

pub fn to_text(v: &[Pick]) -> String {
    v.iter().map(Pick::spec).collect::<Vec<_>>().join("|")
}

/// Sounds that can be picked right now (the computer's sound and the mic first).
pub fn choices() -> Vec<Pick> {
    let mut v = vec![Pick::System, Pick::Mic];
    for p in sys::playing() {
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

// ---------------------------------------------------------------------------------------------
// Mixer (Windows; tested everywhere)
// ---------------------------------------------------------------------------------------------

/// One input of the mixer: interleaved f32 at its own rate / channel count.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Input {
    pub rate: u32,
    pub channels: u16,
    pub queue: Arc<Mutex<VecDeque<f32>>>,
    /// Fractional read position for rate conversion.
    pos: f64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Input {
    pub fn new(rate: u32, channels: u16, queue: Arc<Mutex<VecDeque<f32>>>) -> Input {
        Input { rate: rate.max(1), channels: channels.max(1), queue, pos: 0.0 }
    }

    /// Adds `frames` output frames (stereo, `out_rate`) of this input into `mix`. Missing
    /// input is silence; more than 100 ms waiting is trimmed (it would only add delay).
    fn add_to(&mut self, mix: &mut [f32], frames: usize, out_rate: u32) {
        let ch = self.channels as usize;
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let max = (self.rate as usize / 10) * ch;
        if q.len() > max {
            let extra = (q.len() - max) / ch * ch;
            q.drain(..extra);
        }
        let step = self.rate as f64 / out_rate as f64;
        let avail = q.len() / ch;
        for f in 0..frames {
            let i = self.pos as usize;
            if i + 1 >= avail.max(1) && i >= avail {
                break;
            }
            let frac = (self.pos - i as f64) as f32;
            let at = |fr: usize, c: usize| q.get(fr.min(avail.saturating_sub(1)) * ch + c.min(ch - 1)).copied().unwrap_or(0.0);
            for c in 0..2 {
                let a = at(i, c);
                let b = at(i + 1, c);
                mix[f * 2 + c] += a + (b - a) * frac;
            }
            self.pos += step;
        }
        let used = (self.pos as usize).min(avail);
        q.drain(..used * ch);
        self.pos -= used as f64;
    }
}

/// Mixes inputs into one 48 kHz stereo queue, paced by the clock.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Mixer {
    stop: Arc<AtomicBool>,
    pub queue: Arc<Mutex<VecDeque<f32>>>,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const MIX_RATE: u32 = 48_000;

#[cfg_attr(not(windows), allow(dead_code))]
impl Mixer {
    pub fn start(mut inputs: Vec<Input>, guards: Vec<Box<dyn Send>>) -> Mixer {
        let stop = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let (s, q) = (stop.clone(), queue.clone());
        thread::spawn(move || {
            let _guards = guards; // the captures live as long as the mixer
            let start = Instant::now();
            let mut done: u64 = 0;
            let mut mix = Vec::new();
            while !s.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
                let due = (start.elapsed().as_secs_f64() * MIX_RATE as f64) as u64;
                let frames = (due - done) as usize;
                done = due;
                mix.clear();
                mix.resize(frames * 2, 0.0f32);
                for i in inputs.iter_mut() {
                    i.add_to(&mut mix, frames, MIX_RATE);
                }
                for v in mix.iter_mut() {
                    *v = v.clamp(-1.0, 1.0);
                }
                let mut out = q.lock().unwrap_or_else(|e| e.into_inner());
                out.extend(mix.iter().copied());
                let max = MIX_RATE as usize * 2;
                if out.len() > max {
                    let n = out.len() - max;
                    out.drain(..n);
                }
            }
        });
        Mixer { stop, queue }
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------------------------
// Linux: PipeWire graph
// ---------------------------------------------------------------------------------------------

#[cfg(not(windows))]
pub mod sys {
    use super::Pick;
    use crate::proc;
    use serde_json::Value;
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    #[derive(Debug, Clone)]
    pub struct Node {
        pub id: u64,
        pub class: String,
        pub name: String,
        pub app: String,
        pub binary: String,
        pub media: String,
    }

    #[derive(Debug, Clone)]
    pub struct Port {
        pub id: u64,
        pub node: u64,
        pub output: bool,
        pub channel: String,
        pub monitor: bool,
    }

    fn s(v: &Value, k: &str) -> String {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    }

    /// Nodes and ports from `pw-dump` output.
    pub fn parse_dump(text: &str) -> (Vec<Node>, Vec<Port>) {
        let Ok(Value::Array(objs)) = serde_json::from_str::<Value>(text) else { return (vec![], vec![]) };
        let (mut nodes, mut ports) = (Vec::new(), Vec::new());
        for o in &objs {
            let (Some(id), Some(t)) = (o.get("id").and_then(|i| i.as_u64()), o.get("type").and_then(|t| t.as_str())) else { continue };
            let info = o.get("info").cloned().unwrap_or(Value::Null);
            let props = info.get("props").cloned().unwrap_or(Value::Null);
            match t {
                "PipeWire:Interface:Node" => nodes.push(Node {
                    id,
                    class: s(&props, "media.class"),
                    name: s(&props, "node.name"),
                    app: s(&props, "application.name"),
                    binary: s(&props, "application.process.binary"),
                    media: s(&props, "media.name"),
                }),
                "PipeWire:Interface:Port" => {
                    let Some(node) = props.get("node.id").and_then(|n| n.as_u64()) else { continue };
                    ports.push(Port {
                        id,
                        node,
                        output: info.get("direction").and_then(|d| d.as_str()) == Some("output"),
                        channel: s(&props, "audio.channel"),
                        monitor: props.get("port.monitor").and_then(|m| m.as_bool()).unwrap_or(false),
                    });
                }
                _ => {}
            }
        }
        (nodes, ports)
    }

    fn dump() -> (Vec<Node>, Vec<Port>) {
        match proc::run_capture("pw-dump", &[], Duration::from_secs(5)) {
            Some((true, t)) => parse_dump(&t),
            _ => (vec![], vec![]),
        }
    }

    /// Our own recordings (ffmpeg) are not offered.
    fn is_ours(n: &Node) -> bool {
        n.app.starts_with("Lavf") || n.app == "ffmpeg" || n.binary == "ffmpeg" || n.name.starts_with("archcast")
    }

    fn app_name(n: &Node) -> String {
        if !n.app.is_empty() { n.app.clone() } else { n.binary.clone() }
    }

    pub fn playing() -> Vec<Pick> {
        let (nodes, _) = dump();
        let mut v = Vec::new();
        let streams: Vec<&Node> = nodes.iter().filter(|n| n.class == "Stream/Output/Audio" && !is_ours(n)).collect();
        for n in &streams {
            let a = app_name(n);
            if !a.is_empty() && !v.contains(&Pick::App(a.clone())) {
                v.push(Pick::App(a));
            }
        }
        for n in streams {
            let a = app_name(n);
            if !a.is_empty() && !n.media.is_empty() && n.media != a {
                v.push(Pick::Stream { app: a, media: n.media.clone() });
            }
        }
        v
    }

    fn pactl(args: &[&str]) -> Option<String> {
        let a: Vec<String> = args.iter().map(|x| x.to_string()).collect();
        proc::run_capture("pactl", &a, Duration::from_secs(5)).filter(|(ok, _)| *ok).map(|(_, t)| t.trim().to_string())
    }

    /// Output ports to link for one pick (stream outputs, sink monitors, mic captures).
    pub fn sources_for<'a>(p: &Pick, nodes: &'a [Node], default_sink: &str, default_source: &str) -> Vec<&'a Node> {
        nodes
            .iter()
            .filter(|n| !is_ours(n))
            .filter(|n| match p {
                Pick::System => n.class == "Audio/Sink" && n.name == default_sink,
                Pick::Mic => n.class == "Audio/Source" && n.name == default_source,
                Pick::App(a) => n.class == "Stream/Output/Audio" && (app_name(n).eq_ignore_ascii_case(a) || n.binary.eq_ignore_ascii_case(a)),
                Pick::Stream { app, media } => {
                    n.class == "Stream/Output/Audio" && app_name(n).eq_ignore_ascii_case(app) && &n.media == media
                }
            })
            .collect()
    }

    /// (output port, input port) pairs: same channel; mono goes to both; else by order.
    pub fn pairs(outs: &[&Port], ins: &[&Port]) -> Vec<(u64, u64)> {
        let mut v = Vec::new();
        for (k, o) in outs.iter().enumerate() {
            let same: Vec<&&Port> = ins.iter().filter(|i| !o.channel.is_empty() && i.channel == o.channel).collect();
            if !same.is_empty() {
                v.extend(same.iter().map(|i| (o.id, i.id)));
            } else if o.channel == "MONO" || outs.len() == 1 {
                v.extend(ins.iter().map(|i| (o.id, i.id)));
            } else if let Some(i) = ins.get(k % ins.len().max(1)) {
                v.push((o.id, i.id));
            }
        }
        v
    }

    /// The private virtual device the chosen sounds are linked into; removed on drop.
    pub struct Mix {
        module: String,
        stop: Arc<AtomicBool>,
        pub monitor: String,
    }

    impl Mix {
        pub fn start(picks: Vec<Pick>) -> Result<Mix, String> {
            if proc::which("pw-link").is_none() || proc::which("pw-dump").is_none() {
                return Err("choosing single apps needs PipeWire's tools (pw-link, pw-dump): sudo pacman -S pipewire".into());
            }
            let sink = format!("archcast_share_{}", std::process::id());
            let before = pactl(&["get-default-sink"]).unwrap_or_default();
            let source = pactl(&["get-default-source"]).unwrap_or_default();
            let module = pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={sink}"),
                "sink_properties=device.description=archcast-private-mix",
            ])
            .ok_or("could not create archcast's private sound device (pactl load-module)")?;
            // a new device must never become the default output: put the user's back
            if !before.is_empty() && pactl(&["get-default-sink"]).as_deref() != Some(before.as_str()) {
                let _ = pactl(&["set-default-sink", &before]);
            }
            let stop = Arc::new(AtomicBool::new(false));
            let s2 = stop.clone();
            let sink2 = sink.clone();
            thread::spawn(move || {
                let mut linked: HashSet<(u64, u64)> = HashSet::new();
                let mut first = true;
                while !s2.load(Ordering::SeqCst) {
                    let (nodes, ports) = dump();
                    if let Some(target) = nodes.iter().find(|n| n.name == sink2) {
                        let ins: Vec<&Port> = ports.iter().filter(|p| p.node == target.id && !p.output).collect();
                        let mut found = 0;
                        for pick in &picks {
                            for n in sources_for(pick, &nodes, &before, &source) {
                                found += 1;
                                let monitor_wanted = n.class == "Audio/Sink";
                                let outs: Vec<&Port> =
                                    ports.iter().filter(|p| p.node == n.id && p.output && p.monitor == monitor_wanted).collect();
                                for pair in pairs(&outs, &ins) {
                                    if linked.insert(pair) {
                                        let a = vec![pair.0.to_string(), pair.1.to_string()];
                                        let _ = proc::run_capture("pw-link", &a, Duration::from_secs(3));
                                    }
                                }
                            }
                        }
                        if first {
                            eprintln!(
                                "[share] sound: {} ({found} source{} playing now; others are added when they start)",
                                picks.iter().map(Pick::label).collect::<Vec<_>>().join(" + "),
                                if found == 1 { "" } else { "s" }
                            );
                            first = false;
                        }
                        // forget links whose ports are gone (a stream ended)
                        let alive: HashSet<u64> = ports.iter().map(|p| p.id).collect();
                        linked.retain(|(o, i)| alive.contains(o) && alive.contains(i));
                    }
                    for _ in 0..10 {
                        if s2.load(Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            });
            Ok(Mix { module, stop, monitor: format!("{sink}.monitor") })
        }
    }

    impl Drop for Mix {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = pactl(&["unload-module", &self.module]);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Windows: process loopback per app
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
pub mod sys {
    use super::Pick;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };

    /// (pid, parent pid, program name lowercase)
    fn processes() -> Vec<(u32, u32, String)> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return vec![];
        }
        let mut v = Vec::new();
        let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = unsafe { Process32FirstW(snap, &mut e) } != 0;
        while ok {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            v.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n]).to_ascii_lowercase()));
            ok = unsafe { Process32NextW(snap, &mut e) } != 0;
        }
        unsafe { CloseHandle(snap) };
        v
    }

    /// Top processes of a program (its children are included by the capture).
    pub fn roots(exe: &str) -> Vec<u32> {
        let all = processes();
        let names: HashMap<u32, &str> = all.iter().map(|(p, _, n)| (*p, n.as_str())).collect();
        let exe = exe.to_ascii_lowercase();
        all.iter()
            .filter(|(_, parent, n)| *n == exe && names.get(parent).is_none_or(|pn| *pn != exe))
            .map(|(p, _, _)| *p)
            .collect()
    }

    /// Apps with a visible window (the ones that can be picked).
    pub fn playing() -> Vec<Pick> {
        let mut v: Vec<Pick> = Vec::new();
        for c in crate::source::list() {
            if let Some(w) = c.spec.strip_prefix("app:") {
                let p = Pick::App(w.to_string());
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
        v
    }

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

    /// Records one process tree (48 kHz stereo float) into a queue.
    #[allow(clippy::type_complexity)]
    pub fn app_capture(pid: u32) -> Result<(Arc<Mutex<VecDeque<f32>>>, Box<dyn Send>), String> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (q, s2) = (queue.clone(), stop.clone());
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let thread = thread::spawn(move || {
            let run = || -> Result<(wasapi::AudioClient, wasapi::AudioCaptureClient, wasapi::Handle), String> {
                let _ = wasapi::initialize_mta();
                let fmt = wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, 48000, 2, None);
                let mut c = wasapi::AudioClient::new_application_loopback_client(pid, true).map_err(|e| format!("{e}"))?;
                let mode = wasapi::StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
                c.initialize_client(&fmt, wasapi::Direction::Capture, mode, None).map_err(|e| format!("{e}"))?;
                let h = c.set_get_eventhandle().map_err(|e| format!("{e}"))?;
                let cap = c.get_audiocaptureclient().map_err(|e| format!("{e}"))?;
                c.start_stream().map_err(|e| format!("{e}"))?;
                Ok((c, cap, h))
            };
            match run() {
                Ok((client, cap, h)) => {
                    let _ = tx.send(Ok(()));
                    let mut bytes: VecDeque<u8> = VecDeque::new();
                    while !s2.load(Ordering::SeqCst) {
                        if cap.read_from_device_to_deque(&mut bytes).is_err() {
                            break;
                        }
                        let whole = bytes.len() - bytes.len() % 4;
                        let samples: Vec<f32> = bytes
                            .drain(..whole)
                            .collect::<Vec<u8>>()
                            .chunks_exact(4)
                            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                            .collect();
                        q.lock().unwrap_or_else(|e| e.into_inner()).extend(samples);
                        let _ = h.wait_for_event(200);
                    }
                    let _ = client.stop_stream();
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok((queue, Box::new(Stopper { stop, thread: Some(thread) }))),
            Ok(Err(e)) => Err(format!("cannot record that app's sound: {e}")),
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                Err("the app's sound capture did not start".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_round_trip() {
        let v = parse_list("system|app:Firefox|stream:Firefox:Lo-fi radio: live|mic|bogus|app:Firefox");
        assert_eq!(
            v,
            vec![
                Pick::System,
                Pick::App("Firefox".into()),
                Pick::Stream { app: "Firefox".into(), media: "Lo-fi radio: live".into() },
                Pick::Mic
            ]
        );
        assert_eq!(parse_list(&to_text(&v)), v);
        assert_eq!(parse_list(""), vec![Pick::System]);
    }

    fn q(v: Vec<f32>) -> Arc<Mutex<VecDeque<f32>>> {
        Arc::new(Mutex::new(v.into()))
    }

    #[test]
    fn mixer_sums_converts_and_clamps() {
        // stereo 48k: 0.5 everywhere; mono 24k: 0.25 -> both channels, half the input frames
        let mut a = Input::new(48_000, 2, q(vec![0.5; 200]));
        let mut b = Input::new(24_000, 1, q(vec![0.25; 50]));
        let mut mix = vec![0.0f32; 200];
        a.add_to(&mut mix, 100, 48_000);
        b.add_to(&mut mix, 100, 48_000);
        assert!((mix[0] - 0.75).abs() < 1e-6 && (mix[1] - 0.75).abs() < 1e-6, "{:?}", &mix[..4]);
        assert!((mix[180] - 0.75).abs() < 1e-6, "{}", mix[180]);
        assert!(a.queue.lock().unwrap().is_empty());
        // missing input = silence, not a stall
        let mut c = Input::new(48_000, 2, q(vec![]));
        let mut m2 = vec![0.0f32; 20];
        c.add_to(&mut m2, 10, 48_000);
        assert!(m2.iter().all(|x| *x == 0.0));
    }

    #[test]
    fn backlog_is_trimmed() {
        let mut a = Input::new(48_000, 2, q(vec![0.1; 48_000 * 2]));
        let mut mix = vec![0.0f32; 2];
        a.add_to(&mut mix, 1, 48_000);
        assert!(a.queue.lock().unwrap().len() <= 4800 * 2);
    }

    #[cfg(not(windows))]
    #[test]
    fn pipewire_graph() {
        let dump = r#"[
          {"id":40,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"alsa_output.hdmi"}}},
          {"id":41,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":40,"audio.channel":"FL","port.monitor":true}}},
          {"id":42,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":40,"audio.channel":"FR","port.monitor":true}}},
          {"id":50,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","application.name":"Firefox","application.process.binary":"firefox","media.name":"Lo-fi radio"}}},
          {"id":51,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":50,"audio.channel":"FL"}}},
          {"id":52,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":50,"audio.channel":"FR"}}},
          {"id":60,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","application.name":"Lavf61.7.100","media.name":"record"}}},
          {"id":70,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Source","node.name":"mic"}}},
          {"id":71,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"node.id":70,"audio.channel":"MONO"}}},
          {"id":80,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"archcast_share_1"}}},
          {"id":81,"type":"PipeWire:Interface:Port","info":{"direction":"input","props":{"node.id":80,"audio.channel":"FL"}}},
          {"id":82,"type":"PipeWire:Interface:Port","info":{"direction":"input","props":{"node.id":80,"audio.channel":"FR"}}}
        ]"#;
        let (nodes, ports) = sys::parse_dump(dump);
        assert_eq!(nodes.len(), 5);
        let app = sys::sources_for(&Pick::App("firefox".into()), &nodes, "alsa_output.hdmi", "mic");
        assert_eq!(app.iter().map(|n| n.id).collect::<Vec<_>>(), vec![50]);
        let st = sys::sources_for(&Pick::Stream { app: "Firefox".into(), media: "Lo-fi radio".into() }, &nodes, "", "");
        assert_eq!(st.len(), 1);
        assert_eq!(sys::sources_for(&Pick::System, &nodes, "alsa_output.hdmi", "mic")[0].id, 40);
        assert!(sys::sources_for(&Pick::App("Lavf61.7.100".into()), &nodes, "", "").is_empty(), "never our own recording");
        let ins: Vec<&sys::Port> = ports.iter().filter(|p| p.node == 80).collect();
        let outs: Vec<&sys::Port> = ports.iter().filter(|p| p.node == 50).collect();
        assert_eq!(sys::pairs(&outs, &ins), vec![(51, 81), (52, 82)]);
        let mic: Vec<&sys::Port> = ports.iter().filter(|p| p.node == 70).collect();
        assert_eq!(sys::pairs(&mic, &ins), vec![(71, 81), (71, 82)]);
    }
}
