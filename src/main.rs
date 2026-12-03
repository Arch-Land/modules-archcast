// Windows: a GUI program, so double-clicking never opens a console window. From a terminal the
// CLI attaches to that terminal's console (see attach_parent_console).
#![cfg_attr(windows, windows_subsystem = "windows")]
//! archcast: closed-alpha prototype. NOT for distribution.
//!
//! Direct peer-to-peer screen sharing between two machines, no servers, no relays.
//!
//! Transport: SRT (UDP) built into ffmpeg/ffplay, AES-256 encrypted with a shared passphrase
//! (`--key` / ARCHCAST_KEY). Wrong key => SRT handshake rejected.
//!
//! NAT traversal: ffmpeg's own SRT "rendezvous" mode is unusable (it binds the *remote* IP), so
//! this program does the UDP hole punching itself and forwards packets:
//!
//!   ffmpeg/ffplay <-SRT-> 127.0.0.1 <-> [archcast UDP :PORT] <=== internet, direct ===> peer
//!
//! Both sides bind the same UDP port and fire small "punch" packets at each other until one
//! arrives; both NATs then have a mapping and SRT flows directly. Packets whose source IP is not
//! `--peer` are dropped. If both NATs are strict (symmetric/CGNAT), forward the UDP port on one
//! router, or use a mesh VPN (Tailscale/ZeroTier) and give its IP as --peer.
//!
//! Capture:
//!   - Windows: ffmpeg `gdigrab` (whole desktop, or `--region WxH+X+Y` for one monitor).
//!   - Linux (wlroots/Hyprland): one long-lived `wf-recorder` piped into ffmpeg
//!     (Hyprland asks for screencopy once: "Allow until the app exits").
//!   - `--test-source`: synthetic test pattern, no capture at all (for connectivity tests).
//!
//! Watch: `ffplay` window. Record: ffmpeg stream copy to a file.
//!
//! Two-way = run `share` and `view` at the same time on two different ports.
//! No arguments = GUI (src/gui.rs). External tools: ffmpeg/ffplay (+ wf-recorder on Linux).

use std::env;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};

mod gui;

const DEFAULT_PORT: u16 = 7001;

const USAGE: &str = "\
archcast (closed alpha) - direct P2P screen share over encrypted SRT

USAGE:
  archcast                                      (no arguments) open the GUI
  archcast share  --peer HOST [options]   send your screen to HOST
  archcast view   --peer HOST [options]   watch HOST's screen
  archcast record --peer HOST [options] [--out FILE]   save HOST's stream
  archcast doctor                         check ffmpeg/ffplay/capture tools

CONNECTION:
  --peer HOST        the other person's public IP (or Tailscale/LAN IP). REQUIRED
  --port N           base UDP port, same on both sides (default 7001). Uses N..N+7
                     (ports hop every 12 s in sync with the clock until the peers meet)
  --key SECRET       shared passphrase, 10..64 chars, MUST match on both sides
                     (or set env ARCHCAST_KEY)
  --latency MS       SRT buffer for retransmits (default 300)
  --bind IP          local IP to bind (default all). Mainly for same-machine tests

SHARE OPTIONS:
  --fps N            frames per second (default 30)
  --bitrate RATE     max video bitrate (default 4M)
  --max-width N      downscale if wider (default 1920)
  --region WxH+X+Y   Windows: capture only this rectangle (e.g. one monitor 1920x1080+1920+0)
  --output NAME      Linux: monitor name for wf-recorder (e.g. DP-1)
  --test-source      send a synthetic test pattern instead of the screen
  --seconds N        stop after N seconds

OTHER:
  --out FILE         record: output file (default archcast-<unix time>.mkv)
  --dry-run          print the ffmpeg/ffplay commands instead of running them

TWO-WAY: run share AND view at once with ports at least 8 apart, e.g.
  A: share --peer B --port 7001     A: view --peer B --port 7101
  B: view  --peer A --port 7001     B: share --peer A --port 7101

Both computers' clocks must be in sync (normal NTP is fine; a few seconds off breaks it).
";

struct Opts {
    peer: Option<String>,
    port: u16,
    key: String,
    latency_ms: u64,
    bind: Option<IpAddr>,
    fps: u32,
    bitrate: String,
    max_width: u32,
    region: Option<String>,
    output: Option<String>,
    test_source: bool,
    seconds: Option<u64>,
    out: Option<String>,
    dry_run: bool,
    /// Started by the GUI: stop everything when our stdin closes (the GUI's Stop button).
    gui_child: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().cloned() else {
        // No arguments (double-click, start menu, desktop entry): open the GUI.
        return match gui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("GUI failed to start: {e}\n\n{USAGE}");
                ExitCode::FAILURE
            }
        };
    };
    #[cfg(windows)]
    attach_parent_console();
    if matches!(cmd.as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if cmd == "doctor" {
        return if doctor() { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    let opts = match parse(&args[1..]) {
        Ok(o) => {
            if o.gui_child {
                stop_when_stdin_closes();
            }
            o
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let res = match cmd.as_str() {
        "share" => share(&opts),
        "view" => view(&opts),
        "record" => record(&opts),
        other => {
            eprintln!("unknown command '{other}'\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            if e.kind() == io::ErrorKind::NotFound {
                eprintln!("hint: is ffmpeg/ffplay{} installed and on PATH?",
                          if cfg!(windows) { "" } else { "/wf-recorder" });
            }
            ExitCode::FAILURE
        }
    }
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        peer: None,
        port: DEFAULT_PORT,
        key: env::var("ARCHCAST_KEY").unwrap_or_default(),
        latency_ms: 300,
        bind: None,
        fps: 30,
        bitrate: "4M".into(),
        max_width: 1920,
        region: None,
        output: None,
        test_source: false,
        seconds: None,
        out: None,
        dry_run: false,
        gui_child: false,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--peer" => o.peer = Some(val(a)?),
            "--port" => o.port = num(&val(a)?, a)?,
            "--key" => o.key = val(a)?,
            "--latency" => o.latency_ms = num(&val(a)?, a)?,
            "--bind" => o.bind = Some(num(&val(a)?, a)?),
            "--fps" => o.fps = num(&val(a)?, a)?,
            "--bitrate" => o.bitrate = val(a)?,
            "--max-width" => o.max_width = num(&val(a)?, a)?,
            "--region" => o.region = Some(val(a)?),
            "--output" => o.output = Some(val(a)?),
            "--test-source" => o.test_source = true,
            "--seconds" => o.seconds = Some(num(&val(a)?, a)?),
            "--out" => o.out = Some(val(a)?),
            "--dry-run" => o.dry_run = true,
            "--gui-child" => o.gui_child = true,
            x => return Err(format!("unknown option '{x}'")),
        }
    }
    let klen = o.key.chars().count();
    if !(10..=64).contains(&klen) {
        return Err("a shared key of 10..64 characters is required (--key or ARCHCAST_KEY)".into());
    }
    if o.peer.is_none() {
        return Err("--peer HOST is required".into());
    }
    Ok(o)
}

fn num<T: std::str::FromStr>(s: &str, name: &str) -> Result<T, String> {
    s.parse().map_err(|_| format!("{name}: '{s}' is not a valid number"))
}

/// Percent-encode everything except unreserved chars, so any passphrase survives the URL.
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Direct P2P link: UDP hole punching + local forwarder. SRT (encryption, retransmits) runs
// end-to-end between the two ffmpeg/ffplay processes; this only moves opaque UDP packets.
// ---------------------------------------------------------------------------------------------

const PUNCH: &[u8] = b"archcast-punch-v1";
/// Port hopping schedule (both sides compute it from the wall clock, so keep clocks NTP-synced).
const WINDOW_SECS: u64 = 12;
/// First part of each window: punch with a small TTL, so packets open OUR NAT but die before
/// reaching the peer's router (an unsolicited packet arriving there would make its NAT remap the
/// peer's port and break the punch).
const LOW_TTL_SECS: u64 = 3;
const PORT_SLOTS: u64 = 8;
const KEEPALIVE: Duration = Duration::from_secs(1);
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

fn unix_now() -> Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

fn punch_ttl() -> u32 {
    env::var("ARCHCAST_PUNCH_TTL").ok().and_then(|v| v.parse().ok()).unwrap_or(3)
}

/// The established WAN path, shared with the local->peer thread.
type Path = Arc<Mutex<Option<(UdpSocket, SocketAddr)>>>;

/// Starts the link in background threads. `app` = local address of the SRT listener to deliver
/// incoming packets to (share side); None = learn it from the first local packet (view side).
/// Returns the 127.0.0.1 port the local ffmpeg/ffplay must talk to.
fn start_link(o: &Opts, app: Option<SocketAddr>) -> io::Result<u16> {
    let host = o.peer.as_deref().expect("peer checked in parse");
    let peer_ip: IpAddr = (host, o.port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("cannot resolve {host}")))?
        .ip();
    let local = UdpSocket::bind("127.0.0.1:0")?;
    let local_port = local.local_addr()?.port();
    let app = Arc::new(Mutex::new(app));
    let path: Path = Arc::new(Mutex::new(None));

    // local app -> peer
    {
        let (local, app, path) = (local.try_clone()?, app.clone(), path.clone());
        thread::spawn(move || {
            let mut buf = vec![0u8; 65536];
            loop {
                let Ok((n, src)) = local.recv_from(&mut buf) else { continue };
                if !src.ip().is_loopback() {
                    continue;
                }
                *app.lock().unwrap() = Some(src);
                if let Some((wan, to)) = &*path.lock().unwrap() {
                    let _ = wan.send_to(&buf[..n], *to);
                }
            }
        });
    }
    // peer -> local app, plus punching / port hopping / keepalive
    let (base, bind_ip) = (o.port, o.bind);
    thread::spawn(move || link_manager(base, bind_ip, peer_ip, local, app, path));
    eprintln!(
        "[link] punching to {peer_ip} on UDP {base}..{} (clock-synced port hopping, keep clocks NTP-synced)",
        base as u64 + PORT_SLOTS - 1
    );
    Ok(local_port)
}

fn link_manager(base: u16, bind_ip: Option<IpAddr>, peer_ip: IpAddr, local: UdpSocket, app: Arc<Mutex<Option<SocketAddr>>>, path: Path) {
    let started = Instant::now();
    let mut last_log = Instant::now();
    let mut buf = vec![0u8; 65536];
    loop {
        let now = unix_now();
        let window = now.as_secs() / WINDOW_SECS;
        let window_start = Duration::from_secs(window * WINDOW_SECS);
        let window_end = window_start + Duration::from_secs(WINDOW_SECS);
        let port = base + (window % PORT_SLOTS) as u16;
        let bind: SocketAddr = match bind_ip {
            Some(ip) => SocketAddr::new(ip, port),
            None if peer_ip.is_ipv6() => ([0u16; 8], port).into(),
            None => ([0, 0, 0, 0], port).into(),
        };
        let sock = match UdpSocket::bind(bind) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[link] cannot bind UDP {port}: {e} (skipping this slot)");
                thread::sleep(window_end.saturating_sub(unix_now()));
                continue;
            }
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        let normal_ttl = sock.ttl().unwrap_or(64);
        let peer = SocketAddr::new(peer_ip, port);

        // ---- punching phase
        let mut remote = None;
        let mut last_punch = Instant::now() - Duration::from_secs(1);
        while unix_now() < window_end {
            let low = unix_now() < window_start + Duration::from_secs(LOW_TTL_SECS);
            if last_punch.elapsed() >= Duration::from_millis(200) {
                let _ = sock.set_ttl(if low { punch_ttl() } else { normal_ttl });
                let _ = sock.send_to(PUNCH, peer);
                last_punch = Instant::now();
            }
            if let Ok((_, src)) = sock.recv_from(&mut buf) {
                if src.ip() == peer_ip {
                    remote = Some(src);
                    break;
                }
            }
        }
        let _ = sock.set_ttl(normal_ttl);
        let Some(mut remote) = remote else {
            if last_log.elapsed() >= Duration::from_secs(20) {
                eprintln!(
                    "[link] no answer from {peer_ip} yet ({}s). Other side running? Same --port? \
                     Clocks in sync? Firewall?",
                    started.elapsed().as_secs()
                );
                last_log = Instant::now();
            }
            continue;
        };

        // ---- connected: forward until the peer goes silent
        eprintln!("[link] direct path OPEN: local UDP {port} <-> {remote}");
        let _ = sock.send_to(PUNCH, remote);
        *path.lock().unwrap() = sock.try_clone().ok().map(|s| (s, remote));
        let mut last_rx = Instant::now();
        let mut last_tx = Instant::now();
        while last_rx.elapsed() < LINK_TIMEOUT {
            if last_tx.elapsed() >= KEEPALIVE {
                let _ = sock.send_to(PUNCH, remote);
                last_tx = Instant::now();
            }
            let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
            if src.ip() != peer_ip {
                continue; // only the peer may talk to us
            }
            last_rx = Instant::now();
            if src != remote {
                remote = src; // NAT rebinding
                *path.lock().unwrap() = sock.try_clone().ok().map(|s| (s, remote));
            }
            if &buf[..n] == PUNCH {
                continue;
            }
            if let Some(a) = *app.lock().unwrap() {
                let _ = local.send_to(&buf[..n], a);
            }
        }
        *path.lock().unwrap() = None;
        eprintln!("[link] peer silent for {}s, link lost; re-punching", LINK_TIMEOUT.as_secs());
        last_log = Instant::now();
    }
}

fn free_local_port() -> io::Result<u16> {
    Ok(UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn srt_params(o: &Opts) -> String {
    format!(
        "transtype=live&latency={}&pbkeylen=32&enforced_encryption=1&passphrase={}",
        o.latency_ms * 1000,
        pct(&o.key)
    )
}

/// Share side: local ffmpeg is the SRT listener (it waits as long as needed, so wf-recorder and
/// its Hyprland permission are never restarted).
fn share_url(o: &Opts, port: u16) -> String {
    format!("srt://127.0.0.1:{port}?mode=listener&{}", srt_params(o))
}

/// View side: local ffplay/ffmpeg is the SRT caller, retried until the sharer is up.
fn view_url(o: &Opts, port: u16) -> String {
    format!("srt://127.0.0.1:{port}?mode=caller&connect_timeout=15000&{}", srt_params(o))
}

fn describe(o: &Opts, what: &str) {
    eprintln!(
        "[{what}] peer {} UDP port {}, SRT AES-256 encrypted",
        o.peer.as_deref().unwrap_or("-"),
        o.port
    );
}

/// Shared encoder args (H.264, low latency, frequent keyframes so packet loss recovers fast).
fn x264_args(o: &Opts) -> Vec<String> {
    let w = o.max_width;
    let mut v: Vec<String> = vec![
        "-vf".into(),
        format!("scale='trunc(min({w},iw)/2)*2':-2,format=yuv420p"),
        "-c:v".into(), "libx264".into(),
        "-preset".into(), "veryfast".into(),
        "-tune".into(), "zerolatency".into(),
        "-g".into(), (o.fps * 2).to_string(),
        "-maxrate".into(), o.bitrate.clone(),
        "-bufsize".into(), o.bitrate.clone(),
        "-crf".into(), "23".into(),
    ];
    if let Some(s) = o.seconds {
        v.extend(["-t".into(), s.to_string()]);
    }
    v
}

fn share(o: &Opts) -> io::Result<bool> {
    describe(o, "share");
    let app_port = free_local_port()?;
    if !o.dry_run {
        // ffmpeg listens on app_port; the link delivers peer packets there and ffmpeg's replies
        // come back to the link socket automatically (it answers the packet source).
        start_link(o, Some(([127, 0, 0, 1], app_port).into()))?;
    }
    let out = vec!["-f".into(), "mpegts".into(), share_url(o, app_port)];
    if !o.dry_run {
        eprintln!("[share] waiting for the viewer to connect...");
    }
    if o.test_source {
        let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats", "-re", "-f", "lavfi", "-i"]);
        a.push(format!("testsrc2=size=1280x720:rate={}", o.fps));
        a.extend(x264_args(o));
        a.extend(out);
        return run("ffmpeg", a, o.dry_run);
    }
    if cfg!(windows) { share_windows(o, out) } else { share_wayland(o, out) }
}

fn share_windows(o: &Opts, out: Vec<String>) -> io::Result<bool> {
    let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats",
                    "-f", "gdigrab", "-draw_mouse", "1"]);
    a.extend(["-framerate".into(), o.fps.to_string()]);
    if let Some(r) = &o.region {
        let (size, x, y) = parse_region(r).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "--region must look like 1920x1080+0+0")
        })?;
        a.extend(["-offset_x".into(), x, "-offset_y".into(), y, "-video_size".into(), size]);
    }
    a.extend(["-i".into(), "desktop".into()]);
    a.extend(x264_args(o));
    a.extend(out);
    run("ffmpeg", a, o.dry_run)
}

/// "1920x1080+1920+0" -> ("1920x1080", "1920", "0"). Offsets may be negative ("+-1920").
fn parse_region(r: &str) -> Option<(String, String, String)> {
    let mut parts = r.splitn(3, '+');
    let size = parts.next()?;
    let x: i64 = parts.next()?.parse().ok()?;
    let y: i64 = parts.next()?.parse().ok()?;
    let (w, h) = size.split_once('x')?;
    w.parse::<u32>().ok()?;
    h.parse::<u32>().ok()?;
    Some((size.to_string(), x.to_string(), y.to_string()))
}

/// wf-recorder (one long-lived process => one Hyprland prompt) encodes, ffmpeg only remuxes to SRT.
fn share_wayland(o: &Opts, out: Vec<String>) -> io::Result<bool> {
    let mut rec = s(&["-y", "-r"]);
    rec.push(o.fps.to_string());
    if let Some(output) = &o.output {
        rec.extend(["-o".into(), output.clone()]);
    }
    rec.extend(s(&["-c", "libx264", "-x", "yuv420p",
                   "-p", "preset=veryfast", "-p", "tune=zerolatency", "-p", "crf=23"]));
    rec.extend(["-p".into(), format!("g={}", o.fps * 2)]);
    rec.extend(["-p".into(), format!("maxrate={}", o.bitrate)]);
    rec.extend(["-p".into(), format!("bufsize={}", o.bitrate)]);
    rec.extend(s(&["-m", "mpegts", "-f", "/dev/stdout"]));

    let mut ff = s(&["-hide_banner", "-loglevel", "warning", "-stats",
                     "-fflags", "nobuffer", "-f", "mpegts", "-i", "-", "-c", "copy"]);
    if let Some(sec) = o.seconds {
        ff.extend(["-t".into(), sec.to_string()]);
    }
    ff.extend(out);

    if o.dry_run {
        println!("{} | {}", show("wf-recorder", &rec), show("ffmpeg", &ff));
        return Ok(true);
    }
    eprintln!("[share] Hyprland will ask ONCE: pick 'Allow until the app exits'.");
    let mut wf = hidden_cmd(tool("wf-recorder"))
        .args(&rec)
        .stdin(Stdio::null()) // never block on wf-recorder's interactive output picker
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pipe = wf.stdout.take().expect("wf-recorder stdout");
    track(wf.id());
    let st = wait_tracked(hidden_cmd(tool("ffmpeg")).args(&ff).stdin(Stdio::from(pipe)))?;
    stop(&mut wf);
    CHILDREN.lock().unwrap().retain(|p| *p != wf.id());
    eprintln!("[share] ended: {st}");
    Ok(st.success())
}

fn stop(c: &mut Child) {
    #[cfg(unix)]
    {
        // SIGINT lets wf-recorder release the screencopy session cleanly.
        let _ = hidden_cmd("kill").args(["-INT", &c.id().to_string()]).status();
        for _ in 0..20 {
            if matches!(c.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = c.kill();
    let _ = c.wait();
}

fn view(o: &Opts) -> io::Result<bool> {
    describe(o, "view");
    let port = if o.dry_run { 0 } else { start_link(o, None)? };
    let mut a = s(&["-hide_banner", "-loglevel", "warning",
                    "-window_title", "archcast", "-fflags", "nobuffer", "-flags", "low_delay",
                    "-framedrop", "-f", "mpegts", "-i"]);
    a.push(view_url(o, port));
    run_retry("ffplay", a, o.dry_run)
}

fn record(o: &Opts) -> io::Result<bool> {
    describe(o, "record");
    let out = o.out.clone().unwrap_or_else(|| {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("archcast-{t}.mkv")
    });
    let port = if o.dry_run { 0 } else { start_link(o, None)? };
    let mut a = s(&["-hide_banner", "-loglevel", "warning", "-stats", "-y", "-f", "mpegts", "-i"]);
    a.push(view_url(o, port));
    a.extend(s(&["-c", "copy"]));
    a.push(out.clone());
    eprintln!("[record] writing {out} (Ctrl+C to stop, file stays valid)");
    run_retry("ffmpeg", a, o.dry_run)
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn show(prog: &str, args: &[String]) -> String {
    let q: Vec<String> = args
        .iter()
        .map(|a| if a.contains(|c: char| " &?'*;|()".contains(c)) { format!("\"{a}\"") } else { a.clone() })
        .collect();
    format!("{prog} {}", q.join(" "))
}

fn run(prog: &str, args: Vec<String>, dry: bool) -> io::Result<bool> {
    if dry {
        println!("{}", show(prog, &args));
        return Ok(true);
    }
    let st = wait_tracked(hidden_cmd(tool(prog)).args(&args).stdin(Stdio::null()))?;
    eprintln!("[{prog}] exited: {st}");
    Ok(st.success())
}

/// Viewer side: the SRT caller gives up after its connect timeout, so keep retrying until the
/// sharer appears. A run that lasted a while (= real session that ended) is not retried.
fn run_retry(prog: &str, args: Vec<String>, dry: bool) -> io::Result<bool> {
    if dry {
        return run(prog, args, dry);
    }
    loop {
        let t = Instant::now();
        let st = wait_tracked(hidden_cmd(tool(prog)).args(&args).stdin(Stdio::null()))?;
        if st.success() || t.elapsed() > Duration::from_secs(30) {
            eprintln!("[{prog}] exited: {st}");
            return Ok(st.success());
        }
        eprintln!("[{prog}] could not connect yet ({st}); retrying. Same --key on both sides? Ctrl+C to quit.");
        thread::sleep(Duration::from_secs(1));
    }
}

/// Checks the external tools this prototype needs, with install hints.
fn doctor() -> bool {
    let mut ok = true;
    let out = |prog: &str, args: &[&str]| -> Option<String> {
        let o = hidden_cmd(tool(prog)).args(args).stdin(Stdio::null()).output().ok()?;
        Some(String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
    };
    let hint = if cfg!(windows) {
        "install the FULL build: winget install Gyan.FFmpeg  (then open a new terminal)"
    } else {
        "sudo pacman -S --needed ffmpeg"
    };
    match out("ffmpeg", &["-hide_banner", "-protocols"]) {
        None => { eprintln!("[doctor] ffmpeg: NOT FOUND -> {hint}"); ok = false; }
        Some(p) if !p.lines().any(|l| l.trim() == "srt") => {
            eprintln!("[doctor] ffmpeg: found but WITHOUT SRT support -> {hint}"); ok = false;
        }
        Some(_) => eprintln!("[doctor] ffmpeg: ok (SRT supported)"),
    }
    match out("ffplay", &["-version"]) {
        None => { eprintln!("[doctor] ffplay: NOT FOUND (needed to watch) -> {hint}"); ok = false; }
        Some(_) => eprintln!("[doctor] ffplay: ok"),
    }
    if cfg!(windows) {
        match out("ffmpeg", &["-hide_banner", "-devices"]) {
            Some(d) if d.contains("gdigrab") => eprintln!("[doctor] gdigrab screen capture: ok"),
            _ => { eprintln!("[doctor] gdigrab missing (needed to share) -> {hint}"); ok = false; }
        }
    } else {
        match out("wf-recorder", &["--version"]) {
            None => eprintln!("[doctor] wf-recorder: NOT FOUND (only needed to share) -> sudo pacman -S wf-recorder"),
            Some(_) => eprintln!("[doctor] wf-recorder: ok"),
        }
    }
    eprintln!("[doctor] local clock (UTC unix): {}s  <- compare with your peer, must be within ~2 s",
              unix_now().as_secs());
    eprintln!("[doctor] {}", if ok { "all good" } else { "fix the items above" });
    ok
}

// ---------------------------------------------------------------------------------------------
// External tools and child process control
// ---------------------------------------------------------------------------------------------

/// Finds an external tool: next to our own executable first (portable folder with ffmpeg.exe
/// dropped in), then winget's link folder on Windows (a PATH change from `winget install` is not
/// visible to already-running processes), then plain PATH lookup.
pub fn tool(name: &str) -> PathBuf {
    let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    if let Some(dir) = env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        let p = dir.join(&file);
        if p.is_file() {
            return p;
        }
    }
    #[cfg(feature = "bundle-ffmpeg")]
    if name.starts_with("ff") {
        match bundle::ensure() {
            Ok(dir) => {
                let p = dir.join(&file);
                if p.is_file() {
                    return p;
                }
            }
            Err(e) => eprintln!("[archcast] could not unpack the bundled ffmpeg: {e}"),
        }
    }
    #[cfg(windows)]
    if let Ok(l) = env::var("LOCALAPPDATA") {
        let p = PathBuf::from(l).join("Microsoft").join("WinGet").join("Links").join(&file);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// True when ffmpeg ships with this build (embedded in the exe, or installed next to it by the
/// MSI), so the user never has to install it.
pub fn ffmpeg_shipped() -> bool {
    let file = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    cfg!(feature = "bundle-ffmpeg")
        || env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(file).is_file())).unwrap_or(false)
}

/// Portable Windows build: ffmpeg/ffplay (+ DLLs) are embedded as a zip and unpacked once to
/// %LOCALAPPDATA%\archcast\ffmpeg-<version>-<size> on first use.
#[cfg(feature = "bundle-ffmpeg")]
mod bundle {
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    static ZIP: &[u8] = include_bytes!(env!("ARCHCAST_FFMPEG_ZIP"));

    pub fn ensure() -> io::Result<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("archcast");
        let dir = base.join(format!("ffmpeg-{}-{}", env!("CARGO_PKG_VERSION"), ZIP.len()));
        if dir.join(".complete").is_file() {
            return Ok(dir);
        }
        eprintln!("[archcast] unpacking bundled ffmpeg (first run only, a few seconds)...");
        let tmp = base.join(format!("unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        let zip = tmp.join("bundle.zip");
        fs::write(&zip, ZIP)?;
        // Windows 10+ ships bsdtar (reads zip). Full path: a GNU tar on PATH can't.
        let sys_tar = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
            .unwrap_or_else(|| PathBuf::from("tar"));
        let quiet = |c: &mut Command| c.current_dir(&tmp).stdin(Stdio::null()).stdout(Stdio::null()).status();
        let ok = quiet(crate::hidden_cmd(&sys_tar).args(["-xf", "bundle.zip"]))
            .map(|s| s.success())
            .unwrap_or(false)
            || quiet(crate::hidden_cmd("powershell").args([
                "-NoProfile", "-Command", "Expand-Archive -Force -LiteralPath bundle.zip -DestinationPath .",
            ]))
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = fs::remove_file(&zip);
        if !ok {
            let _ = fs::remove_dir_all(&tmp);
            return Err(io::Error::other("could not extract (tar.exe and Expand-Archive both failed)"));
        }
        fs::write(tmp.join(".complete"), b"")?;
        if fs::rename(&tmp, &dir).is_err() {
            // another archcast process finished first: use its copy
            let _ = fs::remove_dir_all(&tmp);
            if !dir.join(".complete").is_file() {
                return Err(io::Error::other("unpacked ffmpeg folder is incomplete"));
            }
        }
        Ok(dir)
    }
}

static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn track(pid: u32) {
    CHILDREN.lock().unwrap().push(pid);
}

fn wait_tracked(c: &mut Command) -> io::Result<ExitStatus> {
    let mut child = c.spawn()?;
    let pid = child.id();
    track(pid);
    let st = child.wait();
    CHILDREN.lock().unwrap().retain(|p| *p != pid);
    st
}

/// GUI mode: the GUI holds our stdin open; when it closes it (Stop button, GUI exit or crash),
/// stop ffmpeg/ffplay/wf-recorder gracefully and exit.
fn stop_when_stdin_closes() {
    thread::spawn(|| {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        eprintln!("[archcast] stop requested");
        let pids = CHILDREN.lock().unwrap().clone();
        for pid in &pids {
            #[cfg(unix)]
            let _ = hidden_cmd("kill").args(["-INT", &pid.to_string()]).status();
            #[cfg(windows)]
            let _ = hidden_cmd("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        // let ffmpeg finalize a recording, then make sure nothing is left behind
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !CHILDREN.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(100));
        }
        #[cfg(unix)]
        for pid in CHILDREN.lock().unwrap().iter() {
            let _ = hidden_cmd("kill").args(["-KILL", &pid.to_string()]).status();
        }
        std::process::exit(0);
    });
}

/// Every helper process (ffmpeg, ffplay, taskkill, tar, ...) starts without a console window.
/// Their output still goes wherever ours goes (terminal, or the GUI's pipes). ffplay's video
/// window is a normal window and still shows.
pub fn hidden_cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// CLI started from a terminal: we are a GUI-subsystem exe, so attach to the terminal's console
/// to print there. Skipped when our output is already redirected (GUI child, pipes, files).
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> isize;
        fn AttachConsole(pid: u32) -> i32;
    }
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: plain Win32 calls without pointers.
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if h == 0 || h == -1 {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
