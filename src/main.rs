//! archcast-proto: throwaway local prototype. NOT for distribution.
//!
//! share:  ONE long-lived `wf-recorder` process captures the Wayland output (wlr-screencopy),
//!         encodes H.264 into MPEG-TS and streams it to 127.0.0.1:7777.
//!         One process for the whole session => Hyprland asks for screencopy permission ONCE
//!         ("Allow until the app exits"). The old grim loop spawned a new process per frame,
//!         so Hyprland asked per frame.
//! view:   connects and plays the stream in `ffplay`.
//! record: connects and remuxes the stream (no re-encode) into an MP4.
//!
//! No network beyond loopback. No config, no telemetry, no persistence.

use std::env;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

const ADDR: &str = "127.0.0.1:7777";

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("share") => share(args.get(2).and_then(|s| s.parse().ok()), args.get(3).cloned()),
        Some("view") => view(),
        Some("record") => record(args.get(2).map(String::as_str).unwrap_or("viewer.mp4")),
        _ => {
            eprintln!("usage: archcast-proto <share [seconds] [output]|view|record [out.mp4]>");
            Ok(())
        }
    }
}

/// `seconds`: stop cleanly after N seconds (SIGINT to wf-recorder => it flushes and exits => EOF).
/// `output`: monitor name (e.g. DP-1). Required on multi-monitor setups, else wf-recorder asks on stdin.
fn share(seconds: Option<u64>, output: Option<String>) -> io::Result<()> {
    let listener = TcpListener::bind(ADDR)?; // loopback only
    eprintln!("[share] listening on {ADDR} (loopback). Start the viewer now.");
    let (mut sock, peer) = listener.accept()?;
    eprintln!("[share] viewer {peer} connected. Hyprland will ask ONCE: pick 'Allow until the app exits'.");

    let mut cmd = Command::new("wf-recorder");
    if let Some(o) = &output {
        cmd.args(["-o", o]);
    }
    let mut rec = cmd
        .stdin(Stdio::null()) // never block on an interactive prompt
        .args([
            "-y", "-r", "15",
            "-c", "libx264", "-p", "preset=veryfast", "-p", "tune=zerolatency",
            "-x", "yuv420p",
            "-m", "mpegts", "-f", "/dev/stdout",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit()) // show wf-recorder errors; never hide failures
        .spawn()?;
    let mut src = rec.stdout.take().expect("wf-recorder stdout");

    if let Some(s) = seconds {
        let pid = rec.id().to_string();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(s));
            let _ = Command::new("kill").args(["-INT", &pid]).status();
        });
    }

    // Peek the first chunk: if wf-recorder printed text to stdout instead of video, show it.
    let mut head = vec![0u8; 4096];
    let n = src.read(&mut head)?;
    if n > 0 && head[0] != 0x47 {
        eprintln!("[share] WARNING: stream does not start with an MPEG-TS sync byte. First bytes as text:\n{}",
                  String::from_utf8_lossy(&head[..n]));
    }
    sock.write_all(&head[..n])?;
    let copied = io::copy(&mut src, &mut sock).unwrap_or(0) + n as u64;
    let status = rec.wait()?;
    eprintln!("[share] stopped ({copied} bytes sent), wf-recorder exit: {status}");
    Ok(())
}

fn view() -> io::Result<()> {
    pump(Command::new("ffplay")
        .args(["-loglevel", "warning", "-window_title", "archcast-proto",
               "-fflags", "nobuffer", "-f", "mpegts", "-i", "-"])
        .stdin(Stdio::piped())
        .spawn()?)
}

/// Viewer that saves exactly what it receives (stream copy, no re-encode).
fn record(out: &str) -> io::Result<()> {
    pump(Command::new("ffmpeg")
        .args(["-loglevel", "warning", "-y", "-f", "mpegts", "-i", "-",
               "-c", "copy", "-movflags", "+faststart", out])
        .stdin(Stdio::piped())
        .spawn()?)
}

fn pump(mut child: Child) -> io::Result<()> {
    let mut src = TcpStream::connect(ADDR)?;
    eprintln!("[view] connected to {ADDR}");
    let mut sink = child.stdin.take().expect("child stdin");
    let mut buf = [0u8; 64 * 1024];
    loop {
        match src.read(&mut buf)? {
            0 => { eprintln!("[view] stream ended"); break; }
            n => if sink.write_all(&buf[..n]).is_err() { eprintln!("[view] window closed"); break; },
        }
    }
    drop(sink); // EOF => ffmpeg finalizes the MP4
    child.wait()?;
    Ok(())
}
