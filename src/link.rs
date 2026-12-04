//! Direct P2P link: UDP hole punching, authentication, and a two-channel forwarder.
//!
//! ```text
//!  my ffmpeg (SRT listener) ─┐                                        ┌─ friend's ffplay (SRT caller)
//!                            ├─ 127.0.0.1 ─ archcast ══ UDP, direct ══ archcast ─ 127.0.0.1 ─┤
//!  my ffplay (SRT caller)  ──┘                                        └─ friend's ffmpeg (SRT listener)
//! ```
//!
//! * Both sides hop over the same UDP ports `base..base+7`, picked from the wall clock (12 s
//!   windows), so they always try the same port at the same moment. The first 3 s of each window
//!   use a low TTL: our packets open our own NAT but die before the friend's router (an early
//!   unsolicited packet would make that NAT pick a random port and the punch would fail).
//! * The link only opens on a HELLO carrying an HMAC-SHA256 tag made with the shared key (and the
//!   current time window): a stranger at the friend's IP, or a friend with a different key, never
//!   gets a link. Packets from any other IP are dropped.
//! * Both directions share one link: every packet carries a 1-byte channel tag. SRT (AES-256,
//!   retransmissions) runs end-to-end between the ffmpeg/ffplay processes on top of it.
//! * HELLOs double as keepalives and carry what each side is doing (sharing, watching, streaming),
//!   so capture only starts when someone watches, and the video window opens only when there is
//!   something to show. BYE makes the other side notice a clean exit at once.

use crate::config;
use crate::proc::event;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::env;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// I want to share my screen.
pub const FLAG_SHARE: u8 = 1;
/// I want to watch the friend's screen.
pub const FLAG_VIEW: u8 = 2;
/// My SRT listener is up: a viewer can connect now.
pub const FLAG_STREAMING: u8 = 4;

const T_HELLO: u8 = 1;
/// Packet from the sender's SRT listener (its share) -> goes to the receiver's viewer.
const T_FROM_SHARER: u8 = 2;
/// Packet from the sender's SRT caller (its viewer) -> goes to the receiver's listener.
const T_FROM_VIEWER: u8 = 3;
const T_BYE: u8 = 4;
const MAGIC: &[u8; 3] = b"AC2";
const HELLO_LEN: usize = 37;
const TAG_AT: usize = 21;

pub const WINDOW_SECS: u64 = 12;
const LOW_TTL_SECS: u64 = 3;
pub const PORT_SLOTS: u16 = 8;
const KEEPALIVE: Duration = Duration::from_secs(1);
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

pub fn unix_now() -> Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

fn punch_ttl() -> u32 {
    env::var("ARCHCAST_PUNCH_TTL").ok().and_then(|v| v.parse().ok()).unwrap_or(3)
}

// ---------------------------------------------------------------------------------------------
// HELLO / BYE packets: [type][AC2][nonce 8][flags][window u64 BE][HMAC-SHA256 tag, first 16]
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Clone, Copy)]
struct Hello {
    kind: u8,
    nonce: [u8; 8],
    flags: u8,
    window: u64,
}

fn tag(key: &[u8; 32], body: &[u8]) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("any key length");
    m.update(body);
    m
}

fn encode_hello(key: &[u8; 32], h: &Hello) -> [u8; HELLO_LEN] {
    let mut p = [0u8; HELLO_LEN];
    p[0] = h.kind;
    p[1..4].copy_from_slice(MAGIC);
    p[4..12].copy_from_slice(&h.nonce);
    p[12] = h.flags;
    p[13..21].copy_from_slice(&h.window.to_be_bytes());
    let t = tag(key, &p[..TAG_AT]).finalize().into_bytes();
    p[TAG_AT..].copy_from_slice(&t[..HELLO_LEN - TAG_AT]);
    p
}

enum Rx {
    Hello(Hello),
    /// Right format, wrong tag: the friend uses a different key.
    BadKey,
    /// archcast 0.1.x punch packet.
    OldVersion,
    Other,
}

fn decode_hello(key: &[u8; 32], p: &[u8], now_window: u64) -> Rx {
    if p == b"archcast-punch-v1" {
        return Rx::OldVersion;
    }
    if p.len() != HELLO_LEN || !matches!(p[0], T_HELLO | T_BYE) || &p[1..4] != MAGIC {
        return Rx::Other;
    }
    if tag(key, &p[..TAG_AT]).verify_truncated_left(&p[TAG_AT..]).is_err() {
        return Rx::BadKey;
    }
    let window = u64::from_be_bytes(p[13..21].try_into().expect("8 bytes"));
    if window.abs_diff(now_window) > 1 {
        return Rx::Other; // stale (replayed) or clocks far apart
    }
    Rx::Hello(Hello { kind: p[0], nonce: p[4..12].try_into().expect("8 bytes"), flags: p[12], window })
}

// ---------------------------------------------------------------------------------------------
// The link
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Peer {
    pub open: bool,
    pub flags: u8,
}

impl Peer {
    pub fn has(&self, f: u8) -> bool {
        self.open && self.flags & f != 0
    }
}

struct Shared {
    key: [u8; 32],
    nonce: [u8; 8],
    my_flags: AtomicU8,
    peer: Mutex<Peer>,
    changed: Condvar,
    wan: Mutex<Option<(UdpSocket, SocketAddr)>>,
    view_app: Mutex<Option<SocketAddr>>,
    closed: AtomicBool,
}

impl Shared {
    fn hello(&self, kind: u8) -> [u8; HELLO_LEN] {
        let window = unix_now().as_secs() / WINDOW_SECS;
        let flags = self.my_flags.load(Ordering::SeqCst);
        encode_hello(&self.key, &Hello { kind, nonce: self.nonce, flags, window })
    }

    fn set_peer(&self, p: Peer) {
        let mut cur = self.peer.lock().unwrap();
        if *cur != p {
            *cur = p;
            self.changed.notify_all();
        }
    }
}

pub struct Link {
    sh: Arc<Shared>,
    /// Port my ffmpeg SRT listener must listen on (127.0.0.1).
    pub share_port: u16,
    /// Port my ffplay/ffmpeg SRT caller must connect to (127.0.0.1).
    pub view_port: u16,
}

pub struct LinkCfg {
    pub peer_ip: IpAddr,
    pub base_port: u16,
    pub bind: Option<IpAddr>,
    pub key: String,
}

impl Link {
    pub fn start(cfg: LinkCfg, flags: u8) -> io::Result<Link> {
        let mut nonce = [0u8; 8];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(format!("OS random generator: {e}")))?;
        let sh = Arc::new(Shared {
            key: config::link_key(&cfg.key),
            nonce,
            my_flags: AtomicU8::new(flags),
            peer: Mutex::new(Peer::default()),
            changed: Condvar::new(),
            wan: Mutex::new(None),
            view_app: Mutex::new(None),
            closed: AtomicBool::new(false),
        });
        let share_port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
        let share_sock = UdpSocket::bind("127.0.0.1:0")?;
        let view_sock = UdpSocket::bind("127.0.0.1:0")?;
        let view_port = view_sock.local_addr()?.port();
        let listener: SocketAddr = ([127, 0, 0, 1], share_port).into();

        for (sock, kind, learn) in [(share_sock.try_clone()?, T_FROM_SHARER, false), (view_sock.try_clone()?, T_FROM_VIEWER, true)] {
            let sh = sh.clone();
            thread::spawn(move || pump_local(sock, kind, learn, sh));
        }
        let sh2 = sh.clone();
        thread::spawn(move || manager(cfg, sh2, share_sock, listener, view_sock));
        Ok(Link { sh, share_port, view_port })
    }

    pub fn peer(&self) -> Peer {
        *self.sh.peer.lock().unwrap()
    }

    /// Waits until the friend's state changes (or `d` passes).
    pub fn wait_change(&self, d: Duration) {
        let g = self.sh.peer.lock().unwrap();
        let _ = self.sh.changed.wait_timeout(g, d);
    }

    pub fn flags(&self) -> u8 {
        self.sh.my_flags.load(Ordering::SeqCst)
    }

    /// Turns one of my flags on/off and tells the friend right away.
    pub fn set_flag(&self, flag: u8, on: bool) {
        let old = if on {
            self.sh.my_flags.fetch_or(flag, Ordering::SeqCst)
        } else {
            self.sh.my_flags.fetch_and(!flag, Ordering::SeqCst)
        };
        if (old & flag != 0) != on {
            if let Some((wan, to)) = &*self.sh.wan.lock().unwrap() {
                let _ = wan.send_to(&self.sh.hello(T_HELLO), *to);
            }
            self.sh.changed.notify_all();
        }
    }

    /// Clean exit: tell the friend (BYE) and stop the threads.
    pub fn close(&self) {
        if self.sh.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some((wan, to)) = &*self.sh.wan.lock().unwrap() {
            let bye = self.sh.hello(T_BYE);
            for _ in 0..3 {
                let _ = wan.send_to(&bye, *to);
            }
        }
        self.sh.changed.notify_all();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

/// local ffmpeg/ffplay -> friend, tagged with the channel.
fn pump_local(sock: UdpSocket, kind: u8, learn_app: bool, sh: Arc<Shared>) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = vec![0u8; 65536];
    buf[0] = kind;
    while !sh.closed.load(Ordering::SeqCst) {
        let Ok((n, src)) = sock.recv_from(&mut buf[1..]) else { continue };
        if !src.ip().is_loopback() {
            continue;
        }
        if learn_app {
            *sh.view_app.lock().unwrap() = Some(src);
        }
        if let Some((wan, to)) = &*sh.wan.lock().unwrap() {
            let _ = wan.send_to(&buf[..n + 1], *to);
        }
    }
}

fn describe(flags: u8) -> String {
    let mut v = Vec::new();
    if flags & FLAG_STREAMING != 0 {
        v.push("sharing their screen");
    } else if flags & FLAG_SHARE != 0 {
        v.push("ready to share");
    }
    if flags & FLAG_VIEW != 0 {
        v.push("wants to watch");
    }
    if v.is_empty() { "idle".into() } else { v.join(", ") }
}

fn manager(cfg: LinkCfg, sh: Arc<Shared>, share_sock: UdpSocket, listener: SocketAddr, view_sock: UdpSocket) {
    let (peer_ip, base) = (cfg.peer_ip, cfg.base_port);
    let closed = || sh.closed.load(Ordering::SeqCst);
    let started = Instant::now();
    let mut last_log = Instant::now();
    let mut warned_key = false;
    let mut warned_old = false;
    let mut last_nonce: Option<[u8; 8]> = None;
    let mut buf = vec![0u8; 65536];
    eprintln!(
        "[link] looking for {peer_ip} on UDP {base}-{} (direct, no servers; both clocks must be in sync)",
        base + PORT_SLOTS - 1
    );
    event("link", "searching");

    while !closed() {
        let now = unix_now();
        let window = now.as_secs() / WINDOW_SECS;
        let window_start = Duration::from_secs(window * WINDOW_SECS);
        let window_end = window_start + Duration::from_secs(WINDOW_SECS);
        let port = base + (window % PORT_SLOTS as u64) as u16;
        let bind: SocketAddr = match cfg.bind {
            Some(ip) => SocketAddr::new(ip, port),
            None if peer_ip.is_ipv6() => ([0u16; 8], port).into(),
            None => ([0, 0, 0, 0], port).into(),
        };
        let sock = match UdpSocket::bind(bind) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[link] cannot use UDP port {port}: {e} (skipping it this round)");
                sleep_until(window_end, &closed);
                continue;
            }
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
        let normal_ttl = sock.ttl().unwrap_or(64);
        let peer_addr = SocketAddr::new(peer_ip, port);

        // ---- punching
        let mut found = None;
        let mut last_punch = Instant::now() - Duration::from_secs(1);
        while unix_now() < window_end && !closed() {
            if last_punch.elapsed() >= Duration::from_millis(200) {
                let low = unix_now() < window_start + Duration::from_secs(LOW_TTL_SECS);
                let _ = sock.set_ttl(if low { punch_ttl() } else { normal_ttl });
                let _ = sock.send_to(&sh.hello(T_HELLO), peer_addr);
                last_punch = Instant::now();
            }
            let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
            if src.ip() != peer_ip {
                continue;
            }
            match decode_hello(&sh.key, &buf[..n], unix_now().as_secs() / WINDOW_SECS) {
                Rx::Hello(h) if h.kind == T_HELLO && h.nonce != sh.nonce => {
                    found = Some((src, h));
                    break;
                }
                Rx::BadKey if !warned_key => {
                    eprintln!(
                        "[link] {peer_ip} answers, but with a DIFFERENT shared key. Compare the key \
                         check codes (`archcast key show`, or the GUI) and use the same key on both PCs."
                    );
                    event("link", "badkey");
                    warned_key = true;
                }
                Rx::OldVersion if !warned_old => {
                    eprintln!("[link] {peer_ip} runs an older archcast (0.1.x). Both PCs need the same version.");
                    event("link", "oldversion");
                    warned_old = true;
                }
                _ => {}
            }
        }
        let _ = sock.set_ttl(normal_ttl);
        let Some((mut remote, h)) = found else {
            if last_log.elapsed() >= Duration::from_secs(30) && !closed() {
                eprintln!(
                    "[link] no answer from {peer_ip} yet ({}s). Is archcast running there, with your IP \
                     and the same port? Clocks in sync? See README > If it doesn't connect.",
                    started.elapsed().as_secs()
                );
                last_log = Instant::now();
            }
            continue;
        };

        // ---- open
        eprintln!("[link] direct path OPEN: local UDP {port} <-> {remote} (friend proved the shared key)");
        event("link", &format!("open {remote}"));
        if last_nonce.is_some_and(|n| n != h.nonce) {
            eprintln!("[link] (friend restarted archcast)");
        }
        last_nonce = Some(h.nonce);
        let mut peer_flags = h.flags;
        eprintln!("[link] friend: {}", describe(peer_flags));
        event("peer", &peer_flags.to_string());
        let _ = sock.send_to(&sh.hello(T_HELLO), remote);
        *sh.wan.lock().unwrap() = sock.try_clone().ok().map(|s| (s, remote));
        sh.set_peer(Peer { open: true, flags: peer_flags });

        let mut last_rx = Instant::now();
        let mut last_tx = Instant::now();
        let mut bye = false;
        while last_rx.elapsed() < LINK_TIMEOUT && !closed() {
            if last_tx.elapsed() >= KEEPALIVE {
                let _ = sock.send_to(&sh.hello(T_HELLO), remote);
                last_tx = Instant::now();
            }
            let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
            if src.ip() != peer_ip || n == 0 {
                continue; // only the friend may talk to us
            }
            match buf[0] {
                T_FROM_SHARER => {
                    last_rx = Instant::now();
                    if let Some(app) = *sh.view_app.lock().unwrap() {
                        let _ = view_sock.send_to(&buf[1..n], app);
                    }
                }
                T_FROM_VIEWER => {
                    last_rx = Instant::now();
                    let _ = share_sock.send_to(&buf[1..n], listener);
                }
                _ => {
                    let Rx::Hello(h) = decode_hello(&sh.key, &buf[..n], unix_now().as_secs() / WINDOW_SECS) else {
                        continue;
                    };
                    if h.nonce == sh.nonce {
                        continue; // our own packet reflected back
                    }
                    last_rx = Instant::now();
                    if h.kind == T_BYE {
                        bye = true;
                        break;
                    }
                    if src != remote {
                        remote = src; // NAT rebinding, only trusted from an authenticated HELLO
                        *sh.wan.lock().unwrap() = sock.try_clone().ok().map(|s| (s, remote));
                    }
                    if last_nonce != Some(h.nonce) {
                        eprintln!("[link] (friend restarted archcast)");
                        last_nonce = Some(h.nonce);
                    }
                    if h.flags != peer_flags {
                        peer_flags = h.flags;
                        eprintln!("[link] friend: {}", describe(peer_flags));
                        event("peer", &peer_flags.to_string());
                        sh.set_peer(Peer { open: true, flags: peer_flags });
                    }
                }
            }
        }
        *sh.wan.lock().unwrap() = None;
        sh.set_peer(Peer::default());
        event("peer", "0");
        if closed() {
            break;
        }
        if bye {
            eprintln!("[link] friend disconnected; waiting for them to come back");
            event("link", "left");
        } else {
            eprintln!("[link] no packets from the friend for {}s: link lost, reconnecting", LINK_TIMEOUT.as_secs());
            event("link", "lost");
        }
        last_log = Instant::now();
    }
    // wake anyone waiting so they notice the close
    sh.set_peer(Peer::default());
    sh.changed.notify_all();
}

fn sleep_until(end: Duration, closed: &impl Fn() -> bool) {
    while unix_now() < end && !closed() {
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(flags: u8, window: u64) -> Hello {
        Hello { kind: T_HELLO, nonce: [7; 8], flags, window }
    }

    #[test]
    fn hello_roundtrip() {
        let k = config::link_key("a-shared-key");
        let p = encode_hello(&k, &h(FLAG_SHARE | FLAG_VIEW, 1000));
        match decode_hello(&k, &p, 1001) {
            Rx::Hello(got) => assert_eq!(got, h(FLAG_SHARE | FLAG_VIEW, 1000)),
            _ => panic!("valid hello rejected"),
        }
    }

    #[test]
    fn hello_wrong_key_tampered_stale() {
        let k = config::link_key("a-shared-key");
        let p = encode_hello(&k, &h(1, 1000));
        assert!(matches!(decode_hello(&config::link_key("other-key-123"), &p, 1000), Rx::BadKey));
        let mut t = p;
        t[12] ^= 4; // flip a flag
        assert!(matches!(decode_hello(&k, &t, 1000), Rx::BadKey));
        assert!(matches!(decode_hello(&k, &p, 1002), Rx::Other)); // replay from 24 s ago
        assert!(matches!(decode_hello(&k, &p[..20], 1000), Rx::Other));
        assert!(matches!(decode_hello(&k, b"archcast-punch-v1", 1000), Rx::OldVersion));
    }

    /// Two links over loopback: authenticate, exchange flags, carry data both ways, see BYE.
    #[test]
    fn loopback_link_end_to_end() {
        let base = 39000 + (std::process::id() % 1000) as u16 * 10;
        let mk = |me: [u8; 4], peer: [u8; 4], flags| {
            Link::start(
                LinkCfg { peer_ip: IpAddr::from(peer), base_port: base, bind: Some(IpAddr::from(me)), key: "test-key-123".into() },
                flags,
            )
            .unwrap()
        };
        let a = mk([127, 0, 0, 1], [127, 0, 0, 2], FLAG_SHARE);
        let b = mk([127, 0, 0, 2], [127, 0, 0, 1], FLAG_VIEW);
        let deadline = Instant::now() + Duration::from_secs(40);
        while !(a.peer().open && b.peer().open) {
            assert!(Instant::now() < deadline, "link did not open");
            a.wait_change(Duration::from_millis(200));
        }
        assert!(a.peer().has(FLAG_VIEW) && b.peer().has(FLAG_SHARE));

        // A's "listener" and B's "caller"
        let a_listener = UdpSocket::bind(("127.0.0.1", a.share_port)).unwrap();
        a_listener.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let b_caller = UdpSocket::bind("127.0.0.1:0").unwrap();
        b_caller.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut got = [0u8; 64];
        b_caller.send_to(b"handshake", ("127.0.0.1", b.view_port)).unwrap();
        let (n, from) = a_listener.recv_from(&mut got).unwrap();
        assert_eq!(&got[..n], b"handshake");
        a_listener.send_to(b"video", from).unwrap();
        let (n, _) = b_caller.recv_from(&mut got).unwrap();
        assert_eq!(&got[..n], b"video");

        a.set_flag(FLAG_STREAMING, true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !b.peer().has(FLAG_STREAMING) {
            assert!(Instant::now() < deadline, "flag change not seen");
            b.wait_change(Duration::from_millis(100));
        }
        a.close();
        let deadline = Instant::now() + Duration::from_secs(5);
        while b.peer().open {
            assert!(Instant::now() < deadline, "BYE not seen");
            b.wait_change(Duration::from_millis(100));
        }
    }
}
