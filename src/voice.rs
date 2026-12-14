//! Voice chat: talk to the friend while connected (with or without screen sharing).
//!
//! * Off by default. The microphone is only opened while you have voice chat on and are not
//!   muted; the friend's voice only plays while you have voice chat on too (like joining a call).
//! * My microphone -> ffmpeg (Opus, VoIP mode, 20 ms packets, RTP) -> a UDP socket on 127.0.0.1
//!   that only accepts ffmpeg's own source port -> every packet sealed with the end-to-end
//!   session keys (ChaCha20-Poly1305, keys from the X25519 + ML-KEM-1024 exchange, replay
//!   window) -> the friend. Nothing is sent before those keys exist, nothing in the clear.
//! * The friend's packets are checked (authentic, fresh, RTP Opus, small) before they reach
//!   ffplay on 127.0.0.1. No sound is ever written to disk; nothing is logged.

use crate::audio;
use crate::link::Link;
use crate::proc::{Graceful, Proc, event, hidden_cmd, tool};
use crate::sound::Pick;
use std::fs;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const PT: u8 = 97;
const MAX_PKT: usize = 1400;
/// Opus at 32 kbit/s mono is plenty for speech and survives poor connections.
const BITRATE: &str = "32k";

/// An RTP packet carrying our Opus stream (version 2, payload type 97), of sane size.
pub fn valid_rtp(p: &[u8]) -> bool {
    p.len() >= 12 && p.len() <= MAX_PKT && p[0] >> 6 == 2 && p[1] & 0x7f == PT
}

pub fn sdp(port: u16) -> String {
    format!(
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=archcast voice\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n\
         m=audio {port} RTP/AVP {PT}\r\na=rtpmap:{PT} opus/48000/2\r\n"
    )
}

fn free_port() -> std::io::Result<u16> {
    Ok(UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// My microphone, encoded and sent while alive.
struct Mic {
    _sound: audio::Live,
    _enc: Proc,
    sock: UdpSocket,
}

impl Mic {
    fn start() -> Result<Mic, String> {
        // ARCHCAST_TEST_VOICE=1: a test tone instead of the microphone (tests without a mic)
        let src = if std::env::var_os("ARCHCAST_TEST_VOICE").is_some() { audio::Source::Tone } else { audio::Source::Picked(vec![Pick::Mic]) };
        let sound = audio::Live::start(&src, &audio::Opts::voice()).map_err(|e| format!("microphone: {e}"))?;
        let sock = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = sock.local_addr().map_err(|e| e.to_string())?.port();
        let from = free_port().map_err(|e| e.to_string())?;
        // only ffmpeg's own packets are relayed: other local programs can't inject sound
        sock.connect(("127.0.0.1", from)).map_err(|e| e.to_string())?;
        sock.set_read_timeout(Some(Duration::from_millis(5))).ok();
        let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostats"].map(String::from).to_vec();
        a.extend(sound.pcm_input_args());
        a.extend(
            ["-c:a", "libopus", "-application", "voip", "-b:a", BITRATE, "-ac", "1", "-ar", "48000",
             "-frame_duration", "20", "-payload_type", "97", "-f", "rtp"]
                .map(String::from),
        );
        a.push(format!("rtp://127.0.0.1:{port}?localport={from}&pkt_size=1200"));
        let enc = Proc::spawn(hidden_cmd(tool("ffmpeg")).args(&a).stdout(Stdio::null()), Graceful::QuitKey)
            .map_err(|e| format!("cannot start ffmpeg: {e}"))?;
        Ok(Mic { _sound: sound, _enc: enc, sock })
    }

    /// Relays what ffmpeg produced since the last call.
    fn pump(&self, link: &Link) {
        let mut buf = [0u8; 2048];
        for _ in 0..64 {
            match self.sock.recv(&mut buf) {
                Ok(n) if valid_rtp(&buf[..n]) => {
                    link.send_voice(&buf[..n]);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
}

/// The friend's voice, played while alive.
struct Speaker {
    _player: Proc,
    sock: UdpSocket,
    to: u16,
    dir: PathBuf,
}

impl Speaker {
    fn start() -> Result<Speaker, String> {
        let to = free_port().map_err(|e| e.to_string())?;
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).map_err(|e| e.to_string())?;
        let dir = std::env::temp_dir().join(format!("archcast-voice-{}", crate::chat::hex(&rnd)));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut b = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        b.create(&dir).map_err(|e| e.to_string())?;
        let file = dir.join("voice.sdp");
        fs::write(&file, sdp(to)).map_err(|e| e.to_string())?;
        let a: Vec<String> = vec![
            "-hide_banner".into(), "-loglevel".into(), "error".into(), "-nodisp".into(), "-fflags".into(), "nobuffer".into(),
            "-flags".into(), "low_delay".into(), "-protocol_whitelist".into(), "file,udp,rtp".into(), "-i".into(),
            file.to_string_lossy().into_owned(),
        ];
        let player = Proc::spawn(hidden_cmd(tool("ffplay")).args(&a).stdin(Stdio::null()).stdout(Stdio::null()), Graceful::Kill)
            .map_err(|e| {
                let _ = fs::remove_dir_all(&dir);
                format!("cannot start ffplay: {e}")
            })?;
        let sock = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        Ok(Speaker { _player: player, sock, to, dir })
    }

    fn play(&self, p: &[u8]) {
        let _ = self.sock.send_to(p, ("127.0.0.1", self.to));
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Runs until the program stops. Commands: `on`, `off`, `mute`, `unmute`.
/// Reports `@voice <on|off> <muted 0|1> <hearing 0|1>` and `@voice error ...`.
pub fn voice_loop(link: &Link, cmds: Receiver<String>) {
    let rx = link.voice_rx();
    let (mut on, mut muted) = (false, false);
    let mut mic: Option<Mic> = None;
    let mut speaker: Option<Speaker> = None;
    let mut last_heard: Option<Instant> = None;
    let mut reported = String::new();
    while !crate::proc::stopping() {
        while let Ok(c) = cmds.try_recv() {
            match c.trim() {
                "on" => on = true,
                "off" => on = false,
                "mute" => muted = true,
                "unmute" => muted = false,
                _ => {}
            }
        }
        let talk = on && !muted && link.secure();
        if talk && mic.is_none() {
            match Mic::start() {
                Ok(m) => mic = Some(m),
                Err(e) => {
                    eprintln!("[voice] {e}");
                    event("voice", &format!("error {e}"));
                    muted = true;
                }
            }
        } else if !talk && mic.is_some() {
            mic = None; // closes the microphone at once
        }
        if !on {
            speaker = None;
        }
        if let Some(m) = &mic {
            m.pump(link);
        }
        let wait = if mic.is_some() { Duration::from_millis(1) } else { Duration::from_millis(100) };
        match rx.recv_timeout(wait) {
            Ok(p) => {
                if on && valid_rtp(&p) {
                    last_heard = Some(Instant::now());
                    if speaker.is_none() {
                        match Speaker::start() {
                            Ok(s) => speaker = Some(s),
                            Err(e) => event("voice", &format!("error {e}")),
                        }
                    }
                    if let Some(s) = &speaker {
                        s.play(&p);
                        while let Ok(p) = rx.try_recv() {
                            if valid_rtp(&p) {
                                s.play(&p);
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let hearing = last_heard.is_some_and(|t| t.elapsed() < Duration::from_millis(600));
        let state = format!("{} {} {}", if on { "on" } else { "off" }, u8::from(muted || !link.secure()), u8::from(on && hearing));
        if state != reported {
            event("voice", &state);
            reported = state;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_rtp_passes() {
        let mut p = vec![0x80, PT, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0xfc];
        assert!(valid_rtp(&p));
        p[1] = 0x80 | PT; // marker bit is fine
        assert!(valid_rtp(&p));
        p[1] = 96;
        assert!(!valid_rtp(&p));
        assert!(!valid_rtp(&[0x40, PT, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!valid_rtp(&[0x80, PT]));
        assert!(!valid_rtp(&vec![0x80; MAX_PKT + 1]));
        assert!(sdp(5004).contains("m=audio 5004 RTP/AVP 97"));
    }
}
