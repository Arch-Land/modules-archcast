//! Control messages between the two PCs over the end-to-end encrypted control channel
//! (`link::send_ctrl`): clock comparison, hardware summary and a network speed test.
//!
//! Formats (text; the probe adds padding):
//! * `t1 <ms>` -> `t2 <t1> <t2> <t3>`: NTP-style clock comparison (see timesync).
//! * `info <hex>`: the sender's hardware/display summary (see perf), shown to the friend.
//! * `stream <width> <fps> <kbit> <codec>`: the stream the sharer is about to send (see media).
//! * `probe <id> <seq> <pad...>`, `probe-end <id> <sent>` -> `probe-report <id> <got> <bytes> <ms>`.

use crate::link::Link;
use crate::proc::event;
use crate::timesync;
use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant};

/// Size of one speed-test packet (fits in one UDP datagram on every path).
const PROBE_SIZE: usize = 1100;
/// How long a speed test sends.
const PROBE_TIME: Duration = Duration::from_secs(3);
/// Speed tests are capped: the friend's download must not be flooded.
pub const PROBE_MAX_MBIT: u32 = 400;

struct Incoming {
    first: Instant,
    last: Instant,
    got: u64,
    bytes: u64,
}

/// Runs until the program stops. `cmds`: lines from the window ("info HEX", "speedtest MBIT").
pub fn control_loop(link: &Link, cmds: Receiver<String>) {
    let rx = link.ctrl_rx();
    let mut last_ping = Instant::now() - Duration::from_secs(60);
    let mut my_info: Option<String> = None;
    let mut info_sent = false;
    let mut incoming: HashMap<u32, Incoming> = HashMap::new();
    let mut was_secure = false;
    while !crate::proc::stopping() {
        let secure = link.secure();
        if secure && !was_secure {
            info_sent = false;
            last_ping = Instant::now() - Duration::from_secs(60);
        }
        was_secure = secure;
        while let Ok(c) = cmds.try_recv() {
            if let Some(h) = c.strip_prefix("info ") {
                my_info = Some(h.to_string());
                info_sent = false;
            } else if let Some(m) = c.strip_prefix("speedtest ") {
                let mbit = m.trim().parse::<u32>().unwrap_or(50).clamp(1, PROBE_MAX_MBIT);
                speed_test(link, mbit, &rx, &mut incoming);
            }
        }
        if secure {
            if !info_sent && let Some(i) = &my_info {
                info_sent = link.send_ctrl(format!("info {i}").as_bytes());
            }
            if last_ping.elapsed() >= Duration::from_secs(15) {
                link.send_ctrl(format!("t1 {}", timesync::now_ms()).as_bytes());
                last_ping = Instant::now();
            }
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(p) => handle(link, &p, &mut incoming),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
        incoming.retain(|_, v| v.last.elapsed() < Duration::from_secs(30));
    }
}

fn words(p: &[u8], n: usize) -> Vec<String> {
    let end = p.iter().enumerate().filter(|(_, b)| **b == b' ').nth(n.saturating_sub(1)).map(|(i, _)| i).unwrap_or(p.len());
    String::from_utf8_lossy(&p[..end.min(200)]).split(' ').map(str::to_string).collect()
}

fn handle(link: &Link, p: &[u8], incoming: &mut HashMap<u32, Incoming>) {
    let w = words(p, 6);
    let num = |i: usize| w.get(i).and_then(|x| x.parse::<i64>().ok());
    match w.first().map(String::as_str) {
        Some("t1") => {
            if let Some(t1) = num(1) {
                let t2 = timesync::now_ms();
                link.send_ctrl(format!("t2 {t1} {t2} {}", timesync::now_ms()).as_bytes());
            }
        }
        Some("t2") => {
            if let (Some(t1), Some(t2), Some(t3)) = (num(1), num(2), num(3)) {
                let (off, rtt) = timesync::peer_offset(t1, t2, t3, timesync::now_ms());
                if (0..10_000).contains(&rtt) {
                    if off.abs() >= 2000 {
                        eprintln!("[clock] the friend's clock is {} compared with this PC's", timesync::describe(-off));
                    }
                    event("peerclock", &format!("{off} {rtt}"));
                }
            }
        }
        Some("stream") => {
            if let Some(i) = crate::media::StreamInfo::parse(&w) {
                crate::media::set_peer_stream(i);
            }
        }
        Some("info") => {
            let h = w.get(1).cloned().unwrap_or_default();
            if h.len() <= 4096 && h.bytes().all(|b| b.is_ascii_hexdigit()) {
                event("peerinfo", &h);
            }
        }
        Some("probe") => {
            if let Some(id) = num(1) {
                let e = incoming.entry(id as u32).or_insert(Incoming { first: Instant::now(), last: Instant::now(), got: 0, bytes: 0 });
                e.last = Instant::now();
                e.got += 1;
                e.bytes += p.len() as u64;
            }
        }
        Some("probe-end") => {
            if let Some(id) = num(1) {
                let (got, bytes, ms) = incoming
                    .get(&(id as u32))
                    .map(|e| (e.got, e.bytes, e.last.duration_since(e.first).as_millis() as u64))
                    .unwrap_or((0, 0, 0));
                for _ in 0..3 {
                    link.send_ctrl(format!("probe-report {id} {got} {bytes} {ms}").as_bytes());
                }
            }
        }
        Some("probe-report") => {
            if let (Some(id), Some(got), Some(bytes), Some(ms)) = (num(1), num(2), num(3), num(4)) {
                REPORTS.lock().unwrap().get_or_insert_with(HashMap::new).insert(id as u32, (got as u64, bytes as u64, ms as u64));
            }
        }
        _ => {}
    }
}

/// Speed-test answers from the friend, by test id: (packets, bytes, ms between first and last).
type Reports = HashMap<u32, (u64, u64, u64)>;
static REPORTS: std::sync::Mutex<Option<Reports>> = std::sync::Mutex::new(None);

/// Sends `mbit` Mbit/s of encrypted padding for a few seconds and asks how much arrived.
/// Result as event "speed <asked_mbit> <received_mbit> <loss_percent>" or "speed error ...".
fn speed_test(link: &Link, mbit: u32, rx: &Receiver<Vec<u8>>, incoming: &mut HashMap<u32, Incoming>) {
    if !link.secure() {
        event("speed", "error not connected yet");
        return;
    }
    let mut r = [0u8; 4];
    let _ = getrandom::fill(&mut r);
    let id = u32::from_le_bytes(r) & 0x7fff_ffff;
    let per_sec = (mbit as u64 * 1_000_000 / 8) / PROBE_SIZE as u64;
    let start = Instant::now();
    let mut sent = 0u64;
    eprintln!("[speed] sending {mbit} Mbit/s of encrypted test data for {} s", PROBE_TIME.as_secs());
    while start.elapsed() < PROBE_TIME && !crate::proc::stopping() {
        let due = (start.elapsed().as_secs_f64() * per_sec as f64) as u64;
        while sent < due {
            let mut p = format!("probe {id} {sent} ").into_bytes();
            p.resize(PROBE_SIZE, 0);
            link.send_ctrl(&p);
            sent += 1;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let wait_from = Instant::now();
    let mut report = None;
    while wait_from.elapsed() < Duration::from_secs(3) && report.is_none() {
        link.send_ctrl(format!("probe-end {id} {sent}").as_bytes());
        // answers come in on the same channel this loop normally reads
        let until = Instant::now() + Duration::from_millis(300);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(p) => handle(link, &p, incoming),
                Err(_) => break,
            }
        }
        report = REPORTS.lock().unwrap().as_mut().and_then(|m| m.remove(&id));
    }
    match report {
        Some((got, bytes, _ms)) => {
            // over the time I sent: UDP beyond what the path carries is dropped, not delayed
            let send_ms = PROBE_TIME.as_millis().max(1) as f64;
            let got_mbit = bytes as f64 * 8.0 / send_ms / 1000.0;
            let loss = if sent > 0 { 100.0 * (sent.saturating_sub(got)) as f64 / sent as f64 } else { 0.0 };
            eprintln!("[speed] sent {mbit} Mbit/s, the friend received {got_mbit:.1} Mbit/s, {loss:.1}% lost");
            event("speed", &format!("{mbit} {got_mbit:.1} {loss:.1}"));
        }
        None => event("speed", "error the friend did not answer (both PCs need archcast 0.5 or newer)"),
    }
}
