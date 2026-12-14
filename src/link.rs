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
//! * Both directions share one link: every packet carries a 1-byte channel tag. Video and sound
//!   packets are encrypted end to end by archcast itself (ChaCha20-Poly1305 with per-epoch keys
//!   from the post-quantum exchange in `chat`); nothing passes before those keys exist. SRT
//!   (AES-256, retransmissions) runs between the ffmpeg/ffplay processes inside that, as a
//!   second layer.
//! * HELLOs double as keepalives and carry what each side is doing (sharing, watching, streaming),
//!   so capture only starts when someone watches, and the video window opens only when there is
//!   something to show. BYE makes the other side notice a clean exit at once.

use crate::config;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, Payload};
use crate::proc::event;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::env;
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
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
/// Chat packets: already encrypted and authenticated end to end by `chat`.
const T_CHAT: u8 = 5;
/// Control messages (hardware info, speed test, clock comparison), sealed with the same
/// end-to-end keys as the video: nothing of it is readable or forgeable on the way.
const T_CTRL: u8 = 6;
/// Voice chat (Opus in RTP), sealed with the same end-to-end keys as the video.
const T_VOICE: u8 = 7;
/// Protocol 3 (0.5): video/sound encrypted by archcast with post-quantum session keys.
const MAGIC: &[u8; 3] = b"AC3";
/// 0.2-0.4: refused with a clear "update archcast" message.
const MAGIC_OLD: &[u8; 3] = b"AC2";
const HELLO_LEN: usize = 47;
const TAG_AT: usize = 31;

pub const WINDOW_SECS: u64 = 12;
const LOW_TTL_SECS: u64 = 3;
pub const PORT_SLOTS: u16 = 8;
const KEEPALIVE: Duration = Duration::from_secs(1);
/// Socket buffers for the media relay. The OS default (64 KB on Windows) holds only a few
/// milliseconds of a 20-50 Mbit/s stream: a keyframe, or a moment where this thread is not
/// scheduled, then overflows it and packets are lost before SRT ever sees them. Lost packets that
/// can't be resent in time are what made fast-moving pictures (videos, games) freeze and the
/// sound cut out. 8 MB holds over a second at 50 Mbit/s. Linux caps it at `net.core.rmem_max`.
pub const MEDIA_SOCKET_BUFFER: usize = 8 << 20;
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// archcast's wall clock: the system clock, corrected if it was found to be off (see timesync).
pub fn unix_now() -> Duration {
    crate::timesync::now()
}

fn punch_ttl() -> u32 {
    env::var("ARCHCAST_PUNCH_TTL").ok().and_then(|v| v.parse().ok()).unwrap_or(3)
}

// ---------------------------------------------------------------------------------------------
// HELLO / BYE packets (big endian):
//   [type][AC2][nonce 8][flags][window u64][ts u32][echo u32][hold u16][HMAC-SHA256 tag, first 16]
// ts = sender's monotonic ms clock (+1, 0 = none); echo = the last ts received from the peer and
// hold = ms since it arrived, so the peer can measure the round-trip time.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq, Clone, Copy)]
struct Hello {
    kind: u8,
    nonce: [u8; 8],
    flags: u8,
    window: u64,
    ts: u32,
    echo: u32,
    hold: u16,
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
    p[21..25].copy_from_slice(&h.ts.to_be_bytes());
    p[25..29].copy_from_slice(&h.echo.to_be_bytes());
    p[29..31].copy_from_slice(&h.hold.to_be_bytes());
    let t = tag(key, &p[..TAG_AT]).finalize().into_bytes();
    p[TAG_AT..].copy_from_slice(&t[..HELLO_LEN - TAG_AT]);
    p
}

enum Rx {
    Hello(Hello),
    /// Right format, wrong tag: the friend uses a different key.
    BadKey,
    /// An older archcast (0.1-0.4): incompatible.
    OldVersion,
    Other,
}

fn decode_hello(key: &[u8; 32], p: &[u8], now_window: u64) -> Rx {
    if p == b"archcast-punch-v1" || (p.len() == HELLO_LEN && &p[1..4] == MAGIC_OLD) {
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
    let u32_at = |i: usize| u32::from_be_bytes(p[i..i + 4].try_into().expect("4 bytes"));
    Rx::Hello(Hello {
        kind: p[0],
        nonce: p[4..12].try_into().expect("8 bytes"),
        flags: p[12],
        window,
        ts: u32_at(21),
        echo: u32_at(25),
        hold: u16::from_be_bytes([p[29], p[30]]),
    })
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

/// Keys for the video and sound packets of one epoch, from the post-quantum key exchange in
/// `chat`. One key and IV per direction; wiped from memory when dropped.
pub struct LinkKeys {
    epoch: u32,
    send: [u8; 32],
    recv: [u8; 32],
    send_iv: [u8; 12],
    recv_iv: [u8; 12],
}

impl LinkKeys {
    pub fn new(epoch: u32, send: &[u8], recv: &[u8], send_iv: [u8; 12], recv_iv: [u8; 12]) -> LinkKeys {
        LinkKeys { epoch, send: send.try_into().expect("32 bytes"), recv: recv.try_into().expect("32 bytes"), send_iv, recv_iv }
    }
}

impl Drop for LinkKeys {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.send.zeroize();
        self.recv.zeroize();
        self.send_iv.zeroize();
        self.recv_iv.zeroize();
    }
}

/// Media header: kind u8 | epoch u32 | counter u64, authenticated as associated data.
const MEDIA_HDR: usize = 13;
const AEAD_TAG: usize = 16;

/// End-to-end encryption of the video/sound packets: ChaCha20-Poly1305, nonce = IV XOR counter,
/// replays and reordered duplicates dropped (128-packet window).
struct Crypt {
    keys: LinkKeys,
    send: ChaCha20Poly1305,
    recv: ChaCha20Poly1305,
    counter: u64,
    top: u64,
    window: u128,
}

impl Crypt {
    fn new(keys: LinkKeys) -> Crypt {
        Crypt {
            send: ChaCha20Poly1305::new_from_slice(&keys.send).expect("32-byte key"),
            recv: ChaCha20Poly1305::new_from_slice(&keys.recv).expect("32-byte key"),
            keys,
            counter: 0,
            top: 0,
            window: 0,
        }
    }

    fn seal(&mut self, kind: u8, msg: &[u8]) -> Vec<u8> {
        self.counter += 1;
        let mut p = Vec::with_capacity(MEDIA_HDR + msg.len() + AEAD_TAG);
        p.push(kind);
        p.extend(self.keys.epoch.to_be_bytes());
        p.extend(self.counter.to_be_bytes());
        let n = crate::chat::nonce(&self.keys.send_iv, self.counter);
        let ct = self.send.encrypt(&n, Payload { msg, aad: &p }).expect("encrypt");
        p.extend(ct);
        p
    }

    fn open(&mut self, p: &[u8]) -> Option<Vec<u8>> {
        if p.len() < MEDIA_HDR + AEAD_TAG || u32::from_be_bytes(p[1..5].try_into().ok()?) != self.keys.epoch {
            return None;
        }
        let c = u64::from_be_bytes(p[5..13].try_into().ok()?);
        if c == 0 || (c <= self.top && (self.top - c >= 128 || self.window & (1u128 << (self.top - c)) != 0)) {
            return None; // replayed or too old
        }
        let n = crate::chat::nonce(&self.keys.recv_iv, c);
        let pt = self.recv.decrypt(&n, Payload { msg: &p[MEDIA_HDR..], aad: &p[..MEDIA_HDR] }).ok()?;
        if c > self.top {
            let shift = c - self.top;
            self.window = if shift >= 128 { 0 } else { self.window << shift };
            self.top = c;
        }
        self.window |= 1u128 << (self.top - c);
        Some(pt)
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
    epoch: Instant,
    /// Last ts received from the friend and when it arrived.
    peer_ts: Mutex<Option<(u32, Instant)>>,
    /// Smoothed round-trip time in ms (0 = not measured yet).
    rtt_ms: AtomicU32,
    /// Where chat packets from the friend go.
    chat: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
    /// None until the key exchange is done: no video/sound passes without it.
    crypt: Mutex<Option<Crypt>>,
    /// Where control messages from the friend go (already decrypted and checked).
    ctrl: Mutex<Option<std::sync::mpsc::Sender<Vec<u8>>>>,
    voice: Mutex<Option<std::sync::mpsc::SyncSender<Vec<u8>>>>,
}

impl Shared {
    fn now_ms(&self) -> u32 {
        (self.epoch.elapsed().as_millis() as u32).wrapping_add(1)
    }

    fn hello(&self, kind: u8) -> [u8; HELLO_LEN] {
        let window = unix_now().as_secs() / WINDOW_SECS;
        let flags = self.my_flags.load(Ordering::SeqCst);
        let (echo, hold) = match *self.peer_ts.lock().unwrap() {
            Some((ts, at)) => (ts, at.elapsed().as_millis().min(u16::MAX as u128) as u16),
            None => (0, 0),
        };
        encode_hello(&self.key, &Hello { kind, nonce: self.nonce, flags, window, ts: self.now_ms(), echo, hold })
    }

    /// Bookkeeping for every authenticated HELLO from the friend: keep its ts for echoing, and
    /// take an RTT sample from its echo of ours.
    fn on_hello(&self, h: &Hello) {
        *self.peer_ts.lock().unwrap() = Some((h.ts, Instant::now()));
        if h.echo == 0 {
            return;
        }
        let sample = self.now_ms().wrapping_sub(h.echo).wrapping_sub(h.hold as u32);
        if sample > 10_000 {
            return; // nonsense (clock wrap, reordering)
        }
        let old = self.rtt_ms.load(Ordering::SeqCst);
        let new = if old == 0 { sample.max(1) } else { ((old * 7 + sample) / 8).max(1) };
        self.rtt_ms.store(new, Ordering::SeqCst);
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
            epoch: Instant::now(),
            peer_ts: Mutex::new(None),
            rtt_ms: AtomicU32::new(0),
            ctrl: Mutex::new(None),
            voice: Mutex::new(None),
            chat: Mutex::new(None),
            crypt: Mutex::new(None),
        });
        let share_port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
        let share_sock = UdpSocket::bind("127.0.0.1:0")?;
        let view_sock = UdpSocket::bind("127.0.0.1:0")?;
        big_buffers(&share_sock);
        big_buffers(&view_sock);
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

    /// Smoothed round-trip time to the friend, once measured.
    pub fn rtt_ms(&self) -> Option<u32> {
        Some(self.sh.rtt_ms.load(Ordering::SeqCst)).filter(|r| *r > 0)
    }

    /// Waits up to `d` for a first round-trip measurement.
    pub fn wait_rtt(&self, d: Duration) -> Option<u32> {
        let end = Instant::now() + d;
        while self.rtt_ms().is_none() && Instant::now() < end && !self.sh.closed.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
        self.rtt_ms()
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
                wan_send(wan, &self.sh.hello(T_HELLO), *to);
            }
            self.sh.changed.notify_all();
        }
    }

    /// Chat packets from the friend arrive on the returned receiver.
    pub fn chat_rx(&self) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.sh.chat.lock().unwrap() = Some(tx);
        rx
    }

    /// Sends one chat packet to the friend; dropped while the path is down (the chat resends).
    pub fn send_chat(&self, p: &[u8]) {
        if let Some((wan, to)) = &*self.sh.wan.lock().unwrap() {
            let mut b = Vec::with_capacity(1 + p.len());
            b.push(T_CHAT);
            b.extend_from_slice(p);
            let _ = wan.send_to(&b, *to);
        }
    }

    /// Control messages from the friend arrive on the returned receiver.
    pub fn ctrl_rx(&self) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        *self.sh.ctrl.lock().unwrap() = Some(tx);
        rx
    }

    /// Sends one control message, end-to-end encrypted. False while there are no keys yet or
    /// the path is down (nothing is ever sent in the clear).
    pub fn send_ctrl(&self, msg: &[u8]) -> bool {
        let Some(p) = self.sh.crypt.lock().unwrap().as_mut().map(|c| c.seal(T_CTRL, msg)) else { return false };
        match &*self.sh.wan.lock().unwrap() {
            Some((wan, to)) => {
                wan_send(wan, &p, *to);
                true
            }
            None => false,
        }
    }

    /// Voice packets from the friend (decrypted) arrive on the returned receiver. Bounded: if
    /// nobody reads, packets are dropped instead of piling up.
    pub fn voice_rx(&self) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(256);
        *self.sh.voice.lock().unwrap() = Some(tx);
        rx
    }

    /// Sends one voice packet, end-to-end encrypted. False without keys or path (never in the clear).
    pub fn send_voice(&self, pkt: &[u8]) -> bool {
        let Some(p) = self.sh.crypt.lock().unwrap().as_mut().map(|c| c.seal(T_VOICE, pkt)) else { return false };
        match &*self.sh.wan.lock().unwrap() {
            Some((wan, to)) => {
                wan_send(wan, &p, *to);
                true
            }
            None => false,
        }
    }

    /// New keys for the video and sound (a new epoch); the old ones are destroyed.
    pub fn set_keys(&self, k: LinkKeys) {
        *self.sh.crypt.lock().unwrap() = Some(Crypt::new(k));
        self.sh.changed.notify_all();
    }

    /// Destroys the keys: video and sound stop until the next key exchange.
    pub fn clear_keys(&self) {
        *self.sh.crypt.lock().unwrap() = None;
        self.sh.changed.notify_all();
    }

    /// True while video/sound can flow (end-to-end keys in place).
    pub fn secure(&self) -> bool {
        self.sh.crypt.lock().unwrap().is_some()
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
        // never in the clear: dropped until the end-to-end keys exist
        let Some(p) = sh.crypt.lock().unwrap().as_mut().map(|c| c.seal(kind, &buf[1..n + 1])) else { continue };
        if let Some((wan, to)) = &*sh.wan.lock().unwrap() {
            wan_send(wan, &p, *to);
        }
    }
}

/// Test only: ARCHCAST_TEST_IMPAIR="delay_ms:loss_percent[:mbit:queue_kb]" delays and drops our
/// outgoing packets once the link is open, to check behaviour on a bad connection without kernel
/// netem. With `mbit`, the packets also go through a model of a home upload: that rate, and a
/// router queue of `queue_kb` that drops what doesn't fit (a burst sent faster than the upload).
type Delayed = (Instant, Vec<u8>, UdpSocket, SocketAddr);

struct Impair {
    delay: Duration,
    loss: u32,
    /// Upload model: bytes per second and queue size in bytes.
    uplink: Option<(f64, f64)>,
    /// When the modelled upload is free again.
    busy_until: Mutex<Instant>,
    tx: Mutex<mpsc::Sender<Delayed>>,
}

fn impair() -> Option<&'static Impair> {
    static I: OnceLock<Option<Impair>> = OnceLock::new();
    I.get_or_init(|| {
        let v = env::var("ARCHCAST_TEST_IMPAIR").ok()?;
        let f: Vec<&str> = v.split(':').collect();
        let (delay, loss): (u64, u32) = (f.first()?.parse().ok()?, f.get(1)?.parse().ok()?);
        let uplink = match (f.get(2).and_then(|x| x.parse::<f64>().ok()), f.get(3).and_then(|x| x.parse::<f64>().ok())) {
            (Some(mbit), Some(kb)) if mbit > 0.0 => Some((mbit * 1e6 / 8.0, kb * 1024.0)),
            _ => None,
        };
        let (tx, rx) = mpsc::channel::<Delayed>();
        thread::spawn(move || {
            for (due, data, sock, to) in rx {
                thread::sleep(due.saturating_duration_since(Instant::now()));
                let _ = sock.send_to(&data, to);
            }
        });
        eprintln!(
            "[link] TEST MODE: outgoing packets delayed {delay} ms, {loss}% dropped{}",
            uplink.map(|(r, q)| format!(", upload {} Mbit/s with a {} KB router queue", r * 8.0 / 1e6, q / 1024.0)).unwrap_or_default()
        );
        Some(Impair {
            delay: Duration::from_millis(delay),
            loss,
            uplink,
            busy_until: Mutex::new(Instant::now()),
            tx: Mutex::new(tx),
        })
    })
    .as_ref()
}

fn wan_send(sock: &UdpSocket, data: &[u8], to: SocketAddr) {
    let Some(i) = impair() else {
        let _ = sock.send_to(data, to);
        return;
    };
    let mut r = [0u8; 2];
    let _ = getrandom::fill(&mut r);
    if (u16::from_le_bytes(r) as u32) * 100 < i.loss * 65536 {
        return;
    }
    let now = Instant::now();
    let mut due = now + i.delay;
    if let Some((rate, queue)) = i.uplink {
        let mut busy = i.busy_until.lock().unwrap();
        let start = (*busy).max(now);
        if start.duration_since(now).as_secs_f64() * rate > queue {
            return; // the router's queue is full: tail drop
        }
        *busy = start + Duration::from_secs_f64(data.len() as f64 / rate);
        due = *busy + i.delay;
    }
    if let Ok(s) = sock.try_clone() {
        let _ = i.tx.lock().unwrap().send((due, data.to_vec(), s, to));
    }
}

/// Asks for [`MEDIA_SOCKET_BUFFER`]-sized send and receive buffers. Returns what the OS granted
/// (receive, send); the OS may give less (Linux: `net.core.rmem_max` / `wmem_max`).
pub fn big_buffers(sock: &UdpSocket) -> (usize, usize) {
    let s = socket2::SockRef::from(sock);
    let _ = s.set_recv_buffer_size(MEDIA_SOCKET_BUFFER);
    let _ = s.set_send_buffer_size(MEDIA_SOCKET_BUFFER);
    (s.recv_buffer_size().unwrap_or(0), s.send_buffer_size().unwrap_or(0))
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
    let mut warned_buf = false;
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
        let (rcv, snd) = big_buffers(&sock);
        if !warned_buf && rcv.min(snd) < 1 << 20 {
            eprintln!(
                "[link] the OS gave only {} KB of socket buffer (asked for {} MB): fast-moving video may stutter at high \
                 bitrates.{}",
                rcv.min(snd) / 1024,
                MEDIA_SOCKET_BUFFER >> 20,
                if cfg!(windows) {
                    ""
                } else {
                    " The Arch package allows more; else: sudo sysctl -w net.core.rmem_max=8388608 net.core.wmem_max=8388608"
                }
            );
            warned_buf = true;
        }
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
                    sh.on_hello(&h);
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
                    eprintln!("[link] {peer_ip} runs an older archcast (0.4 or earlier). Both PCs need 0.5 or newer.");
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
        wan_send(&sock, &sh.hello(T_HELLO), remote);
        *sh.wan.lock().unwrap() = sock.try_clone().ok().map(|s| (s, remote));
        sh.set_peer(Peer { open: true, flags: peer_flags });

        let mut last_rx = Instant::now();
        let mut last_tx = Instant::now();
        let mut last_rtt_event = Instant::now() - Duration::from_secs(4);
        let mut bye = false;
        while last_rx.elapsed() < LINK_TIMEOUT && !closed() {
            if last_tx.elapsed() >= KEEPALIVE {
                wan_send(&sock, &sh.hello(T_HELLO), remote);
                last_tx = Instant::now();
            }
            let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
            if src.ip() != peer_ip || n == 0 {
                continue; // only the friend may talk to us
            }
            match buf[0] {
                T_FROM_SHARER | T_FROM_VIEWER => {
                    let Some(pt) = sh.crypt.lock().unwrap().as_mut().and_then(|c| c.open(&buf[..n])) else {
                        continue; // forged, replayed, old keys, or no keys yet
                    };
                    last_rx = Instant::now();
                    if buf[0] == T_FROM_SHARER {
                        if let Some(app) = *sh.view_app.lock().unwrap() {
                            let _ = view_sock.send_to(&pt, app);
                        }
                    } else {
                        let _ = share_sock.send_to(&pt, listener);
                    }
                }
                T_CTRL => {
                    let Some(pt) = sh.crypt.lock().unwrap().as_mut().and_then(|c| c.open(&buf[..n])) else {
                        continue;
                    };
                    last_rx = Instant::now();
                    if let Some(tx) = &*sh.ctrl.lock().unwrap() {
                        let _ = tx.send(pt);
                    }
                }
                T_VOICE => {
                    let Some(pt) = sh.crypt.lock().unwrap().as_mut().and_then(|c| c.open(&buf[..n])) else {
                        continue;
                    };
                    last_rx = Instant::now();
                    if let Some(tx) = &*sh.voice.lock().unwrap() {
                        let _ = tx.try_send(pt);
                    }
                }
                T_CHAT => {
                    last_rx = Instant::now();
                    if let Some(tx) = &*sh.chat.lock().unwrap() {
                        let _ = tx.send(buf[1..n].to_vec());
                    }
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
                    sh.on_hello(&h);
                    let rtt = sh.rtt_ms.load(Ordering::SeqCst);
                    if rtt > 0 && last_rtt_event.elapsed() >= Duration::from_secs(5) {
                        event("rtt", &rtt.to_string());
                        last_rtt_event = Instant::now();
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

    /// Random bytes built straight from the OS generator, no fixed starting buffer.
    fn random<const N: usize>() -> [u8; N] {
        std::array::from_fn(|_| getrandom::u32().unwrap() as u8)
    }

    fn keys_pair() -> (LinkKeys, LinkKeys) {
        let (k0, k1): ([u8; 32], [u8; 32]) = (random(), random());
        let (iv0, iv1): ([u8; 12], [u8; 12]) = (random(), random());
        (LinkKeys::new(7, &k0, &k1, iv0, iv1), LinkKeys::new(7, &k1, &k0, iv1, iv0))
    }

    fn pair() -> (Crypt, Crypt) {
        let (a, b) = keys_pair();
        (Crypt::new(a), Crypt::new(b))
    }

    #[test]
    fn media_packets_are_sealed_and_checked() {
        let (mut a, mut b) = pair();
        let p1 = a.seal(T_FROM_SHARER, b"video packet 1");
        let p2 = a.seal(T_FROM_SHARER, b"video packet 2");
        assert!(!p1.windows(5).any(|w| w == b"video"), "plaintext on the wire");
        assert_eq!(b.open(&p2).as_deref(), Some(&b"video packet 2"[..]));
        assert_eq!(b.open(&p1).as_deref(), Some(&b"video packet 1"[..]), "reordering is fine");
        assert!(b.open(&p1).is_none(), "replay accepted");
        let mut bad = a.seal(T_FROM_SHARER, b"x");
        *bad.last_mut().unwrap() ^= 1;
        assert!(b.open(&bad).is_none(), "tampered packet accepted");
        let mut other_epoch = a.seal(T_FROM_SHARER, b"x");
        other_epoch[4] ^= 1;
        assert!(b.open(&other_epoch).is_none());
        for _ in 0..200 {
            a.seal(T_FROM_SHARER, b"skip");
        }
        let late = p1.clone();
        let newest = a.seal(T_FROM_SHARER, b"new");
        assert!(b.open(&newest).is_some());
        assert!(b.open(&late).is_none(), "far too old");
        // my own packets reflected back do not decrypt (other direction's key)
        let mine = a.seal(T_FROM_SHARER, b"me");
        assert!(a.open(&mine).is_none());
    }

    fn h(flags: u8, window: u64) -> Hello {
        Hello { kind: T_HELLO, nonce: [7; 8], flags, window, ts: 1234, echo: 99, hold: 7 }
    }

    #[test]
    fn hello_roundtrip() {
        let k = config::link_key(&config::new_key().unwrap());
        let p = encode_hello(&k, &h(FLAG_SHARE | FLAG_VIEW, 1000));
        match decode_hello(&k, &p, 1001) {
            Rx::Hello(got) => assert_eq!(got, h(FLAG_SHARE | FLAG_VIEW, 1000)),
            _ => panic!("valid hello rejected"),
        }
    }

    #[test]
    fn hello_wrong_key_tampered_stale() {
        let k = config::link_key(&config::new_key().unwrap());
        let p = encode_hello(&k, &h(1, 1000));
        let mut wrong_k = k;
        wrong_k[0] ^= 1;
        assert!(matches!(decode_hello(&wrong_k, &p, 1000), Rx::BadKey));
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
        let key = config::new_key().unwrap();
        let mk = |me: [u8; 4], peer: [u8; 4], flags| {
            Link::start(
                LinkCfg { peer_ip: IpAddr::from(peer), base_port: base, bind: Some(IpAddr::from(me)), key: key.clone() },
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
        let rtt = a.wait_rtt(Duration::from_secs(5)).expect("RTT measured");
        assert!(rtt < 1000, "loopback RTT {rtt} ms");
        assert!(b.wait_rtt(Duration::from_secs(5)).is_some());

        // A's "listener" and B's "caller"
        let a_listener = UdpSocket::bind(("127.0.0.1", a.share_port)).unwrap();
        a_listener.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let b_caller = UdpSocket::bind("127.0.0.1:0").unwrap();
        b_caller.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut got = [0u8; 64];
        // no end-to-end keys yet: nothing passes
        b_caller.send_to(b"too early", ("127.0.0.1", b.view_port)).unwrap();
        a_listener.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
        assert!(a_listener.recv_from(&mut got).is_err(), "media passed without keys");
        a_listener.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (ka, kb) = keys_pair();
        a.set_keys(ka);
        b.set_keys(kb);
        assert!(a.secure() && b.secure());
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
