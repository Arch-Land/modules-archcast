//! archcast-proto: throwaway local prototype. NOT for distribution.
//!
//! share: captures the Wayland output with `grim` (wlroots screencopy, e.g. Hyprland)
//!        and streams raw PPM frames to 127.0.0.1:7777.
//! view:  connects to 127.0.0.1:7777 and pipes the frames into `ffplay`.
//!
//! No network beyond loopback. No config, no telemetry, no persistence.
//! Stop with Ctrl+C on the sharer, or close the viewer window.

use std::env;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

const ADDR: &str = "127.0.0.1:7777";
const FPS_DELAY: Duration = Duration::from_millis(200); // ~5 fps, deliberately simple

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("share") => share(args.get(2).and_then(|n| n.parse().ok())),
        Some("view") => view(),
        Some("record") => record(args.get(2).map(String::as_str).unwrap_or("viewer.mp4")),
        _ => {
            eprintln!("usage: archcast-proto <share [frames]|view|record [out.mp4]>");
            Ok(())
        }
    }
}

/// `max_frames`: stop cleanly after N frames (lets the test finalize the MP4 via EOF).
fn share(max_frames: Option<u64>) -> io::Result<()> {
    let listener = TcpListener::bind(ADDR)?; // loopback only
    eprintln!("[share] listening on {ADDR} (loopback). Start the viewer now.");
    let (stream, peer) = listener.accept()?;
    eprintln!("[share] viewer connected from {peer}. Ctrl+C to stop.");

    let mut out = BufWriter::new(stream);
    let mut sent = 0u64;
    loop {
        if max_frames.is_some_and(|m| sent >= m) {
            eprintln!("[share] sent {sent} frames, done");
            return Ok(());
        }
        sent += 1;
        let frame = Command::new("grim").args(["-t", "ppm", "-"]).output()?;
        if !frame.status.success() {
            return Err(io::Error::other("grim failed; is it installed and are you on wlroots/Hyprland?"));
        }
        // PPM is self-delimiting, so frames can be concatenated without extra framing.
        out.write_all(&frame.stdout)?;
        out.flush()?; // a write error here means the viewer went away
        sleep(FPS_DELAY);
    }
}

fn view() -> io::Result<()> {
    let ffplay = Command::new("ffplay")
        .args(["-loglevel", "warning", "-window_title", "archcast-proto",
               "-f", "image2pipe", "-framerate", "5", "-i", "-"])
        .stdin(Stdio::piped())
        .spawn()?;
    pump(ffplay)
}

/// Viewer that writes exactly what it receives to an MP4 (used by the automated test).
fn record(out: &str) -> io::Result<()> {
    let ffmpeg = Command::new("ffmpeg")
        .args(["-loglevel", "warning", "-y", "-f", "image2pipe", "-framerate", "5", "-i", "-",
               "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", out])
        .stdin(Stdio::piped())
        .spawn()?;
    pump(ffmpeg)
}

fn pump(mut child: std::process::Child) -> io::Result<()> {
    let stream = TcpStream::connect(ADDR)?;
    eprintln!("[view] connected to {ADDR}");
    let mut sink = child.stdin.take().expect("child stdin");
    let mut ffplay = child;

    let mut src = BufReader::new(stream);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            eprintln!("[view] sharer closed the stream");
            break;
        }
        if sink.write_all(&buf[..n]).is_err() {
            eprintln!("[view] window closed");
            break;
        }
    }
    drop(sink); // EOF to ffplay so it exits
    ffplay.wait()?;
    Ok(())
}
