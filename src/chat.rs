//! Chat and secret sharing over the link, end-to-end encrypted with post-quantum keys.
//!
//! **Keys.** Each "epoch" starts with a fresh hybrid key exchange: X25519 + ML-KEM-1024 (NIST
//! FIPS 203, the highest security level). The chat key is HKDF-SHA256 over both shared secrets, salted with a key derived
//! from the shared key you agreed on, and bound to the whole exchange. Breaking it needs both
//! the elliptic-curve and the lattice secret (safe even if one of them falls, including to a
//! future quantum computer). The handshake is authenticated with the shared key (HMAC), so nobody
//! without it can sit in the middle. Messages: ChaCha20-Poly1305, one key per direction,
//! nonce = per-direction secret IV XOR message counter (as in TLS 1.3), replays dropped.
//! The same exchange also gives the keys that encrypt the video and sound on the link (see
//! `link::LinkKeys`), so everything rotates together.
//!
//! **Rotation.** Either side can rotate at any time: it starts a new epoch, the other side must
//! follow (any authenticated offer for a newer epoch forces it), and BOTH sides destroy every
//! message and the old keys. A side can also *ask*: the friend accepts (then rotation happens)
//! or declines. A new connection (archcast restarted) also starts a new epoch.
//!
//! **Self-destruct.** A message can carry a lifetime; each side deletes it that long after it
//! was sent / received (the GUI does the deleting; this side keeps no copies once delivered).
//!
//! Wire format inside the link's chat channel (`T_CHAT`):
//!   OFFER  = 1 | epoch u32 | time u64 | sid[8] | x25519 pub[32] | ML-KEM ek[1568] | tag[16]
//!   ANSWER = 2 | epoch u32 | sid[8] | x25519 pub[32] | ML-KEM ct[1568] | dropped sid[8] | tag[16]
//!   DATA   = 3 | epoch u32 | dir u8 | counter u64 | AEAD(inner)            (header = AAD)
//!   inner  = kind u8 | id u64 | body
//!   FRAG   = 9 | id[4] | index u8 | count u8 | bytes   (offers and answers are larger than one
//!            UDP packet can safely be: they travel in pieces and are checked once whole)

use crate::config;
use crate::link::LinkKeys;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use hkdf::Hkdf;
use ml_kem::{Ciphertext, Decapsulate, Encapsulate, Kem, KeyExport, MlKem1024, TryKeyInit};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

type DecapsulationKey = ml_kem::DecapsulationKey<MlKem1024>;
type EncapsulationKey = ml_kem::EncapsulationKey<MlKem1024>;

const P_OFFER: u8 = 1;
const P_ANSWER: u8 = 2;
const P_DATA: u8 = 3;
const EK_LEN: usize = 1568;
const CT_LEN: usize = 1568;
const P_FRAG: u8 = 9;
/// Largest piece sent: fits in one packet on any normal path (MTU 1280+).
const FRAG_MAX: usize = 1000;
const TAG: usize = 16;
pub const OFFER_LEN: usize = 1 + 4 + 8 + 8 + 32 + EK_LEN + TAG;
/// ... | the answerer's own offer id it gives up (zeros if none) | tag
pub const ANSWER_LEN: usize = 1 + 4 + 8 + 32 + CT_LEN + 8 + TAG;
/// An offer older than this (or from the future) is refused: no replaying old offers.
const OFFER_MAX_AGE_S: u64 = 60;

pub const K_TEXT: u8 = 1;
pub const K_SECRET: u8 = 2;
const K_ACK: u8 = 3;
const K_ROTATE_ASK: u8 = 4;
const K_ROTATE_YES: u8 = 5;
const K_ROTATE_NO: u8 = 6;

/// Longest text / secret value accepted (one UDP packet).
pub const MAX_TEXT: usize = 900;
pub const MAX_LABEL: usize = 100;
pub const MAX_SECRET: usize = 700;

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random generator");
    b
}

fn tag(key: &[u8; 32], parts: &[&[u8]]) -> [u8; TAG] {
    let full = config::hmac(key, parts);
    full[..TAG].try_into().unwrap()
}

/// Constant-time comparison.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------------------------
// Key exchange
// ---------------------------------------------------------------------------------------------

/// My half of a key exchange I offered, kept until the answer arrives.
struct Pending {
    epoch: u32,
    sid: [u8; 8],
    offer: Vec<u8>,
    x: StaticSecret,
    dk: DecapsulationKey,
}

/// Keys of one epoch.
pub struct Session {
    pub epoch: u32,
    send: ChaCha20Poly1305,
    recv: ChaCha20Poly1305,
    send_iv: [u8; 12],
    recv_iv: [u8; 12],
    /// 0 = I offered, 1 = I answered: tells my own packets from the friend's
    dir: u8,
    /// Keys for the video/sound on the link, handed over once.
    link: Option<LinkKeys>,
    counter: u64,
    seen: HashSet<u64>,
    /// Same on both PCs: shown so the users can compare it if they want.
    pub code: String,
}

fn derive(psk: &[u8; 32], ss_x: &[u8], ss_pq: &[u8], offer: &[u8], answer_head: &[u8], offerer: bool, epoch: u32) -> Session {
    let mut ikm = Zeroizing::new(Vec::with_capacity(64));
    ikm.extend_from_slice(ss_x);
    ikm.extend_from_slice(ss_pq);
    let transcript = Sha256::new().chain_update(offer).chain_update(answer_head).finalize();
    let hk = Hkdf::<Sha256>::new(Some(psk), &ikm);
    let mut okm = Zeroizing::new(vec![0u8; OKM_LEN]);
    hk.expand_multi_info(&[b"archcast/v3/session-keys", &transcript], &mut okm[..]).expect("valid HKDF length");
    // offerer -> answerer half, answerer -> offerer half: (key 32 | iv 12) for chat, then link
    let part = |at: usize| -> (&[u8], &[u8]) { (&okm[at..at + 32], &okm[at + 32..at + 44]) };
    let (c_ab, c_ba, l_ab, l_ba) = (part(0), part(44), part(88), part(132));
    let ((cs, csi), (cr, cri)) = if offerer { (c_ab, c_ba) } else { (c_ba, c_ab) };
    let ((ls, lsi), (lr, lri)) = if offerer { (l_ab, l_ba) } else { (l_ba, l_ab) };
    let code = okm[176..180].iter().map(|x| format!("{x:02x}")).collect::<String>();
    let arr = |b: &[u8]| -> [u8; 12] { b.try_into().expect("12 bytes") };
    let link = LinkKeys::new(epoch, ls, lr, arr(lsi), arr(lri));
    Session {
        epoch,
        send: ChaCha20Poly1305::new_from_slice(cs).expect("32-byte key"),
        recv: ChaCha20Poly1305::new_from_slice(cr).expect("32-byte key"),
        send_iv: arr(csi),
        recv_iv: arr(cri),
        link: Some(link),
        dir: if offerer { 0 } else { 1 },
        counter: 0,
        seen: HashSet::new(),
        code: format!("{}-{}", &code[..4], &code[4..]),
    }
}

/// Bytes of key material per epoch: 4 x (key 32 + IV 12) + safety code 4.
const OKM_LEN: usize = 4 * 44 + 4;

/// Per-message nonce: the secret per-direction IV with the counter XORed into its last 8 bytes.
pub fn nonce(iv: &[u8; 12], counter: u64) -> chacha20poly1305::Nonce {
    let mut n = *iv;
    for (b, c) in n[4..].iter_mut().zip(counter.to_be_bytes()) {
        *b ^= c;
    }
    n.into()
}

pub struct Keys {
    /// Authenticates key exchanges (derived from the shared key).
    auth: [u8; 32],
    /// HKDF salt (derived from the shared key).
    salt: [u8; 32],
}

impl Keys {
    pub fn new(shared_key: &str) -> Keys {
        let k = shared_key.trim().as_bytes();
        Keys { auth: config::hmac(k, &[b"archcast/v2/chat-auth"]), salt: config::hmac(k, &[b"archcast/v2/chat-salt"]) }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.auth.zeroize();
        self.salt.zeroize();
    }
}

fn make_offer(keys: &Keys, epoch: u32) -> Pending {
    let x = StaticSecret::from(random::<32>());
    let (dk, ek) = MlKem1024::generate_keypair();
    let sid = random::<8>();
    let mut o = Vec::with_capacity(OFFER_LEN);
    o.push(P_OFFER);
    o.extend(epoch.to_be_bytes());
    o.extend(now_s().to_be_bytes());
    o.extend(sid);
    o.extend(PublicKey::from(&x).as_bytes());
    o.extend(ek.to_bytes().as_slice());
    let t = tag(&keys.auth, &[&o]);
    o.extend(t);
    debug_assert_eq!(o.len(), OFFER_LEN);
    Pending { epoch, sid, offer: o, x, dk }
}

struct Offer<'a> {
    epoch: u32,
    sid: [u8; 8],
    raw: &'a [u8],
}

fn check_offer<'a>(keys: &Keys, p: &'a [u8]) -> Option<Offer<'a>> {
    if p.len() != OFFER_LEN || p[0] != P_OFFER || !same(&tag(&keys.auth, &[&p[..OFFER_LEN - TAG]]), &p[OFFER_LEN - TAG..]) {
        return None;
    }
    let t = u64::from_be_bytes(p[5..13].try_into().ok()?);
    if now_s().abs_diff(t) > OFFER_MAX_AGE_S {
        return None;
    }
    Some(Offer { epoch: u32::from_be_bytes(p[1..5].try_into().ok()?), sid: p[13..21].try_into().ok()?, raw: p })
}

/// Answers an authenticated offer: returns the answer packet and the new session.
fn answer(keys: &Keys, o: &Offer, dropped: [u8; 8]) -> Option<(Vec<u8>, Session)> {
    let their_x: [u8; 32] = o.raw[21..53].try_into().ok()?;
    let ek = EncapsulationKey::new_from_slice(&o.raw[53..53 + EK_LEN]).ok()?;
    let (ct, ss_pq) = ek.encapsulate();
    let x = StaticSecret::from(random::<32>());
    let ss_x = x.diffie_hellman(&PublicKey::from(their_x));
    if !ss_x.was_contributory() {
        return None;
    }
    let mut a = Vec::with_capacity(ANSWER_LEN);
    a.push(P_ANSWER);
    a.extend(o.epoch.to_be_bytes());
    a.extend(o.sid);
    a.extend(PublicKey::from(&x).as_bytes());
    a.extend(ct.as_slice());
    a.extend(dropped);
    let t = tag(&keys.auth, &[o.raw, &a]);
    let s = derive(&keys.salt, ss_x.as_bytes(), ss_pq.as_slice(), o.raw, &a, false, o.epoch);
    a.extend(t);
    Some((a, s))
}

/// Completes my offer with the friend's answer.
fn finish(keys: &Keys, mine: &Pending, p: &[u8]) -> Option<(Session, [u8; 8])> {
    if p.len() != ANSWER_LEN || p[0] != P_ANSWER {
        return None;
    }
    let head = &p[..ANSWER_LEN - TAG];
    if u32::from_be_bytes(p[1..5].try_into().ok()?) != mine.epoch || p[5..13] != mine.sid
        || !same(&tag(&keys.auth, &[&mine.offer, head]), &p[ANSWER_LEN - TAG..])
    {
        return None;
    }
    let their_x: [u8; 32] = p[13..45].try_into().ok()?;
    let ct = Ciphertext::<MlKem1024>::try_from(&p[45..45 + CT_LEN]).ok()?;
    let ss_pq = mine.dk.decapsulate(&ct);
    let ss_x = mine.x.diffie_hellman(&PublicKey::from(their_x));
    if !ss_x.was_contributory() {
        return None;
    }
    let dropped: [u8; 8] = p[45 + CT_LEN..53 + CT_LEN].try_into().ok()?;
    Some((derive(&keys.salt, ss_x.as_bytes(), ss_pq.as_slice(), &mine.offer, head, true, mine.epoch), dropped))
}

impl Drop for Session {
    fn drop(&mut self) {
        self.send_iv.zeroize();
        self.recv_iv.zeroize();
    }
}

impl Session {
    fn seal(&mut self, inner: &[u8]) -> Vec<u8> {
        self.counter += 1;
        let mut h = Vec::with_capacity(14 + inner.len() + 16);
        h.push(P_DATA);
        h.extend(self.epoch.to_be_bytes());
        h.push(self.dir);
        h.extend(self.counter.to_be_bytes());
        let ct = self.send.encrypt(&nonce(&self.send_iv, self.counter), Payload { msg: inner, aad: &h }).expect("encrypt");
        h.extend(ct);
        h
    }

    /// Decrypts a DATA packet of this epoch from the friend; None if forged, replayed or not ours.
    fn open(&mut self, p: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        if p.len() < 14 + 16 || p[0] != P_DATA || u32::from_be_bytes(p[1..5].try_into().ok()?) != self.epoch || p[5] == self.dir {
            return None;
        }
        let counter = u64::from_be_bytes(p[6..14].try_into().ok()?);
        let pt = self.recv.decrypt(&nonce(&self.recv_iv, counter), Payload { msg: &p[14..], aad: &p[..14] }).ok()?;
        if !self.seen.insert(counter) {
            return None; // replay (or our own retransmission arriving twice)
        }
        Some(Zeroizing::new(pt))
    }
}

// ---------------------------------------------------------------------------------------------
// The chat engine (one per connection, runs in the background process)
// ---------------------------------------------------------------------------------------------

/// What the engine asks its owner to do.
#[derive(Debug, PartialEq)]
pub enum Out {
    /// Send this packet to the friend.
    Packet(Vec<u8>),
    /// Tell the GUI (an `@chat ...` line).
    Event(String),
}

struct Outgoing {
    packet: Vec<u8>,
    sent: Instant,
    first: Instant,
}

pub struct Chat {
    keys: Keys,
    epoch: u32,
    pending: Option<Pending>,
    session: Option<Session>,
    last_offer: Option<Instant>,
    outbox: HashMap<u64, Outgoing>,
    delivered: HashSet<u64>,
    next_id: u64,
    asked_rotation: bool,
    /// The last offer I answered and my answer: a repeated offer gets the same answer again.
    answered: Option<([u8; 8], Vec<u8>)>,
    /// Offers of the friend that lost to mine when both offered at once: late copies of them
    /// must not look like a restart.
    lost: Vec<[u8; 8]>,
    /// Pieces of offers/answers still being collected.
    frags: Vec<Frag>,
}

struct Frag {
    id: [u8; 4],
    parts: Vec<Option<Vec<u8>>>,
    at: Instant,
}

/// Splits a packet that is too large for one UDP datagram into FRAG pieces.
pub fn split(p: Vec<u8>) -> Vec<Vec<u8>> {
    if p.len() <= FRAG_MAX {
        return vec![p];
    }
    let id = random::<4>();
    let chunks: Vec<&[u8]> = p.chunks(FRAG_MAX).collect();
    let n = chunks.len() as u8;
    chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut f = Vec::with_capacity(7 + c.len());
            f.push(P_FRAG);
            f.extend(id);
            f.push(i as u8);
            f.push(n);
            f.extend_from_slice(c);
            f
        })
        .collect()
}

const RESEND: Duration = Duration::from_millis(700);
const GIVE_UP: Duration = Duration::from_secs(120);
const OFFER_EVERY: Duration = Duration::from_secs(2);

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

impl Chat {
    pub fn new(shared_key: &str) -> Chat {
        Chat {
            keys: Keys::new(shared_key),
            epoch: 0,
            pending: None,
            session: None,
            last_offer: None,
            outbox: HashMap::new(),
            delivered: HashSet::new(),
            next_id: 1,
            asked_rotation: false,
            answered: None,
            lost: Vec::new(),
            frags: Vec::new(),
        }
    }

    pub fn ready(&self) -> bool {
        self.session.is_some()
    }

    /// Destroys everything of the current epoch (keys and undelivered messages) and starts the
    /// exchange for `epoch`.
    fn new_epoch(&mut self, epoch: u32, why: &str, out: &mut Vec<Out>) {
        self.session = None; // the old keys are dropped here
        for (_, mut o) in self.outbox.drain() {
            o.packet.zeroize();
        }
        self.delivered.clear();
        self.asked_rotation = false;
        self.epoch = epoch;
        self.pending = None;
        self.answered = None;
        self.lost.clear();
        self.last_offer = None;
        out.push(Out::Event(format!("wipe {epoch} {why}")));
    }

    fn offer(&mut self, out: &mut Vec<Out>) {
        let p = make_offer(&self.keys, self.epoch);
        out.push(Out::Packet(p.offer.clone()));
        self.pending = Some(p);
        self.last_offer = Some(Instant::now());
    }

    /// Call every ~100 ms: (re)sends the key offer until keys exist, resends unacknowledged
    /// messages, drops ones that never got through.
    pub fn tick(&mut self, out: &mut Vec<Out>) {
        if self.session.is_none() {
            if self.epoch == 0 {
                self.new_epoch(1, "connected", out);
            }
            if self.last_offer.is_none_or(|t| t.elapsed() >= OFFER_EVERY) {
                // re-send the same offer while it is fresh; a new one when it gets old
                match &self.pending {
                    Some(p) if self.last_offer.is_some_and(|t| t.elapsed() < Duration::from_secs(OFFER_MAX_AGE_S / 2)) => {
                        out.push(Out::Packet(p.offer.clone()));
                        self.last_offer = Some(Instant::now());
                    }
                    _ => self.offer(out),
                }
            }
            return;
        }
        let mut gone = Vec::new();
        for (id, o) in self.outbox.iter_mut() {
            if o.first.elapsed() > GIVE_UP {
                gone.push(*id);
            } else if o.sent.elapsed() >= RESEND {
                out.push(Out::Packet(o.packet.clone()));
                o.sent = Instant::now();
            }
        }
        for id in gone {
            if let Some(mut o) = self.outbox.remove(&id) {
                o.packet.zeroize();
            }
            out.push(Out::Event(format!("failed {id}")));
        }
    }

    /// A packet from the friend's chat channel.
    pub fn on_packet(&mut self, p: &[u8], out: &mut Vec<Out>) {
        match p.first() {
            Some(&P_FRAG) => {
                if let Some(whole) = self.collect(p)
                    && whole.first() != Some(&P_FRAG)
                {
                    self.on_packet(&whole, out);
                }
            }
            Some(&P_OFFER) => {
                let Some(o) = check_offer(&self.keys, p) else { return };
                if let Some((sid, a)) = &self.answered
                    && *sid == o.sid {
                        out.push(Out::Packet(a.clone())); // my answer was lost: same answer again
                        return;
                    }
                if o.epoch == self.epoch && self.lost.contains(&o.sid) {
                    return;
                }
                if o.epoch < self.epoch || (o.epoch == self.epoch && self.session.is_some()) {
                    // the friend restarted (or is behind): move both to a newer epoch
                    if o.epoch < self.epoch || self.pending.is_none() {
                        let e = self.epoch.max(o.epoch) + 1;
                        self.new_epoch(e, "friend reconnected", out);
                        self.offer(out);
                    }
                    return;
                }
                if o.epoch > self.epoch {
                    // the friend rotated: forced on this side too
                    self.new_epoch(o.epoch, "friend rotated the keys", out);
                }
                // both offered at once: the lower session id wins, the other one answers
                if let Some(mine) = &self.pending
                    && mine.sid < o.sid {
                        if self.lost.len() < 8 {
                            self.lost.push(o.sid);
                        }
                        return;
                    }
                let dropped = self.pending.as_ref().map_or([0; 8], |p| p.sid);
                if let Some((a, s)) = answer(&self.keys, &o, dropped) {
                    out.push(Out::Packet(a.clone()));
                    self.answered = Some((o.sid, a));
                    self.pending = None;
                    out.push(Out::Event(format!("ready {} {}", s.epoch, s.code)));
                    self.session = Some(s);
                }
            }
            Some(&P_ANSWER) => {
                let Some(mine) = &self.pending else { return };
                if let Some((s, dropped)) = finish(&self.keys, mine, p) {
                    self.pending = None;
                    if dropped != [0; 8] && self.lost.len() < 8 {
                        self.lost.push(dropped); // late copies of it are not a restart
                    }
                    out.push(Out::Event(format!("ready {} {}", s.epoch, s.code)));
                    self.session = Some(s);
                }
            }
            Some(&P_DATA) => {
                let Some(s) = self.session.as_mut() else { return };
                let Some(inner) = s.open(p) else { return };
                self.on_inner(&inner, out);
            }
            _ => {}
        }
    }

    /// Collects FRAG pieces; returns the packet once all pieces are in. Bounded: at most 4
    /// packets in progress, 4 pieces each, forgotten after 10 s (the whole is authenticated
    /// afterwards, so junk pieces only cost a little memory).
    fn collect(&mut self, p: &[u8]) -> Option<Vec<u8>> {
        if p.len() < 8 || p.len() > 7 + FRAG_MAX {
            return None;
        }
        let id: [u8; 4] = p[1..5].try_into().ok()?;
        let (i, n) = (p[5] as usize, p[6] as usize);
        if !(2..=4).contains(&n) || i >= n {
            return None;
        }
        self.frags.retain(|f| f.at.elapsed() < Duration::from_secs(10));
        let pos = match self.frags.iter().position(|f| f.id == id) {
            Some(x) if self.frags[x].parts.len() == n => x,
            Some(_) => return None,
            None => {
                if self.frags.len() >= 4 {
                    self.frags.remove(0);
                }
                self.frags.push(Frag { id, parts: vec![None; n], at: Instant::now() });
                self.frags.len() - 1
            }
        };
        self.frags[pos].parts[i] = Some(p[7..].to_vec());
        if self.frags[pos].parts.iter().any(Option::is_none) {
            return None;
        }
        let f = self.frags.remove(pos);
        Some(f.parts.into_iter().flatten().flatten().collect())
    }

    /// The keys for the video and sound of the current epoch, once (the link keeps them).
    pub fn take_link_keys(&mut self) -> Option<LinkKeys> {
        self.session.as_mut()?.link.take()
    }

    fn on_inner(&mut self, inner: &[u8], out: &mut Vec<Out>) {
        if inner.len() < 9 {
            return;
        }
        let kind = inner[0];
        let id = u64::from_be_bytes(inner[1..9].try_into().unwrap());
        let body = &inner[9..];
        if kind == K_ACK {
            if let Some(mut o) = self.outbox.remove(&id) {
                o.packet.zeroize();
                out.push(Out::Event(format!("delivered {id}")));
            }
            return;
        }
        // acknowledge everything else (also repeats: our ack may have been lost)
        self.send_inner(K_ACK, id, &[], false, out);
        if !self.delivered.insert(id) {
            return;
        }
        match kind {
            K_TEXT if body.len() >= 4 => {
                let ttl = u32::from_be_bytes(body[..4].try_into().unwrap());
                out.push(Out::Event(format!("text {id} friend {ttl} {}", hex(&body[4..]))));
            }
            K_SECRET if body.len() >= 6 => {
                let ttl = u32::from_be_bytes(body[..4].try_into().unwrap());
                let ll = u16::from_be_bytes(body[4..6].try_into().unwrap()) as usize;
                if body.len() >= 6 + ll {
                    let (label, value) = body[6..].split_at(ll);
                    out.push(Out::Event(format!("secret {id} friend {ttl} {} {}", hex(label), hex(value))));
                }
            }
            K_ROTATE_ASK => out.push(Out::Event("asked".into())),
            K_ROTATE_YES if self.asked_rotation => self.rotate(out),
            K_ROTATE_NO if self.asked_rotation => {
                self.asked_rotation = false;
                out.push(Out::Event("declined".into()));
            }
            _ => {}
        }
    }

    fn send_inner(&mut self, kind: u8, id: u64, body: &[u8], reliable: bool, out: &mut Vec<Out>) -> bool {
        let Some(s) = self.session.as_mut() else { return false };
        let mut inner = Zeroizing::new(Vec::with_capacity(9 + body.len()));
        inner.push(kind);
        inner.extend(id.to_be_bytes());
        inner.extend_from_slice(body);
        let p = s.seal(&inner);
        out.push(Out::Packet(p.clone()));
        if reliable {
            let now = Instant::now();
            self.outbox.insert(id, Outgoing { packet: p, sent: now, first: now });
        }
        true
    }

    fn next(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Sends a text; returns its id (None: no keys yet, or too long).
    pub fn send_text(&mut self, text: &str, ttl_s: u32, out: &mut Vec<Out>) -> Option<u64> {
        if text.is_empty() || text.len() > MAX_TEXT || !self.ready() {
            return None;
        }
        let id = self.next();
        let mut body = Zeroizing::new(ttl_s.to_be_bytes().to_vec());
        body.extend_from_slice(text.as_bytes());
        self.send_inner(K_TEXT, id, &body, true, out).then_some(id)
    }

    /// The id the next message will get (read it before sending: the result of
    /// [`Chat::send_secret`] carries no data from the secret, only whether it went out).
    pub fn next_message_id(&self) -> u64 {
        self.next_id + 1
    }

    /// Sends a secret with the id [`Chat::next_message_id`] gave; false: not sent.
    pub fn send_secret(&mut self, label: &str, value: &[u8], ttl_s: u32, out: &mut Vec<Out>) -> bool {
        if value.is_empty() || value.len() > MAX_SECRET || label.len() > MAX_LABEL || !self.ready() {
            return false;
        }
        let id = self.next();
        let mut body = Zeroizing::new(ttl_s.to_be_bytes().to_vec());
        body.extend((label.len() as u16).to_be_bytes());
        body.extend_from_slice(label.as_bytes());
        body.extend_from_slice(value);
        self.send_inner(K_SECRET, id, &body, true, out)
    }

    /// Rotates now: both sides destroy the chat and the keys, new keys are made.
    pub fn rotate(&mut self, out: &mut Vec<Out>) {
        let e = self.epoch + 1;
        self.new_epoch(e, "keys rotated", out);
        self.offer(out);
    }

    pub fn ask_rotation(&mut self, out: &mut Vec<Out>) -> bool {
        let id = self.next();
        let ok = self.send_inner(K_ROTATE_ASK, id, &[], true, out);
        self.asked_rotation = ok;
        ok
    }

    pub fn answer_rotation(&mut self, yes: bool, out: &mut Vec<Out>) {
        let id = self.next();
        self.send_inner(if yes { K_ROTATE_YES } else { K_ROTATE_NO }, id, &[], true, out);
        // the asking side starts the rotation when it gets the yes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// A random shared key per test (each test runs on its own thread).
        static KEY: String = crate::config::new_key().unwrap();
    }

    fn test_key() -> String {
        KEY.with(|k| k.clone())
    }

    fn pump(a: &mut Chat, b: &mut Chat, out_a: Vec<Out>) -> (Vec<String>, Vec<String>) {
        // deliver a's packets to b, b's replies back to a, until quiet; collect events
        let (mut ev_a, mut ev_b) = (Vec::new(), Vec::new());
        let mut to_b: Vec<Vec<u8>> = Vec::new();
        for o in out_a {
            match o {
                Out::Packet(p) => to_b.extend(split(p)),
                Out::Event(e) => ev_a.push(e),
            }
        }
        for _ in 0..10 {
            let mut to_a = Vec::new();
            for p in to_b.drain(..) {
                let mut o = Vec::new();
                b.on_packet(&p, &mut o);
                for x in o {
                    match x {
                        Out::Packet(p) => to_a.extend(split(p)),
                        Out::Event(e) => ev_b.push(e),
                    }
                }
            }
            for p in to_a.drain(..) {
                let mut o = Vec::new();
                a.on_packet(&p, &mut o);
                for x in o {
                    match x {
                        Out::Packet(p) => to_b.extend(split(p)),
                        Out::Event(e) => ev_a.push(e),
                    }
                }
            }
            if to_b.is_empty() {
                break;
            }
        }
        (ev_a, ev_b)
    }

    fn connected() -> (Chat, Chat) {
        let (mut a, mut b) = (Chat::new(&test_key()), Chat::new(&test_key()));
        let (mut o, mut ob) = (Vec::new(), Vec::new());
        b.tick(&mut ob); // both offer at once; the lower session id wins
        a.tick(&mut o);
        let (_, mut ea) = pump(&mut b, &mut a, ob);
        let (ea2, eb) = pump(&mut a, &mut b, o);
        ea.extend(ea2);
        assert!(a.ready() && b.ready(), "{ea:?} {eb:?}");
        assert_eq!(a.session.as_ref().unwrap().code, b.session.as_ref().unwrap().code);
        (a, b)
    }

    #[test]
    fn exchange_text_and_secret() {
        let (mut a, mut b) = connected();
        let mut o = Vec::new();
        let id = a.send_text("hello", 30, &mut o).unwrap();
        let (ea, eb) = pump(&mut a, &mut b, o);
        assert_eq!(eb, vec![format!("text {id} friend 30 {}", hex(b"hello"))]);
        assert_eq!(ea, vec![format!("delivered {id}")]);
        let mut o = Vec::new();
        let id = b.next_message_id();
        assert!(b.send_secret("wifi", b"pa55", 0, &mut o));
        let (_, ea) = pump(&mut b, &mut a, o);
        assert_eq!(ea, vec![format!("secret {id} friend 0 {} {}", hex(b"wifi"), hex(b"pa55"))]);
    }

    #[test]
    fn wrong_key_tamper_and_replay_are_ignored() {
        let (mut a, mut b) = connected();
        let mut o = Vec::new();
        a.send_text("x", 0, &mut o);
        let Out::Packet(p) = &o[0] else { panic!() };
        let mut forged = p.clone();
        *forged.last_mut().unwrap() ^= 1;
        let mut ev = Vec::new();
        b.on_packet(&forged, &mut ev);
        assert!(ev.is_empty(), "tampered packet accepted");
        b.on_packet(p, &mut ev);
        assert_eq!(ev.iter().filter(|e| matches!(e, Out::Event(_))).count(), 1);
        let mut again = Vec::new();
        b.on_packet(p, &mut again);
        assert!(!again.iter().any(|e| matches!(e, Out::Event(_))), "replay delivered twice");
        // someone with another key cannot start an exchange
        let mut eve = Chat::new(&crate::config::new_key().unwrap());
        let mut o = Vec::new();
        eve.tick(&mut o);
        let offer = o.iter().find_map(|x| if let Out::Packet(p) = x { Some(p.clone()) } else { None }).unwrap();
        let mut ev = Vec::new();
        b.on_packet(&offer, &mut ev);
        assert!(ev.is_empty() && b.ready(), "offer with the wrong key was accepted");
    }

    #[test]
    fn rotation_is_forced_on_both_sides_and_wipes() {
        let (mut a, mut b) = connected();
        let old = a.session.as_ref().unwrap().code.clone();
        let mut o = Vec::new();
        let mut stale = Vec::new();
        a.send_text("old message", 0, &mut stale);
        a.rotate(&mut o);
        let (ea, eb) = pump(&mut a, &mut b, o);
        assert!(ea.iter().any(|e| e.starts_with("wipe 2")), "{ea:?}");
        assert!(eb.iter().any(|e| e.starts_with("wipe 2 friend rotated")), "{eb:?}");
        assert!(a.ready() && b.ready());
        assert_ne!(a.session.as_ref().unwrap().code, old);
        // a message from the old epoch cannot be read any more
        let Out::Packet(p) = &stale[0] else { panic!() };
        let mut ev = Vec::new();
        b.on_packet(p, &mut ev);
        assert!(ev.is_empty());
    }

    #[test]
    fn rotation_on_request() {
        let (mut a, mut b) = connected();
        let mut o = Vec::new();
        assert!(a.ask_rotation(&mut o));
        let (_, eb) = pump(&mut a, &mut b, o);
        assert!(eb.contains(&"asked".to_string()));
        let mut o = Vec::new();
        b.answer_rotation(false, &mut o);
        let (_, ea) = pump(&mut b, &mut a, o);
        assert!(ea.contains(&"declined".to_string()) && a.session.as_ref().unwrap().epoch == 1);
        let mut o = Vec::new();
        a.ask_rotation(&mut o);
        pump(&mut a, &mut b, o);
        let mut o = Vec::new();
        b.answer_rotation(true, &mut o);
        let (eb, ea) = pump(&mut b, &mut a, o);
        assert!(ea.iter().any(|e| e.starts_with("wipe 2")) && eb.iter().any(|e| e.starts_with("wipe 2")), "{ea:?} {eb:?}");
        assert!(a.ready() && b.ready() && b.session.as_ref().unwrap().epoch == 2);
    }

    #[test]
    fn friend_restart_starts_a_new_epoch() {
        let (mut a, _) = connected();
        let mut b2 = Chat::new(&test_key()); // archcast restarted on the other side
        let mut o = Vec::new();
        b2.tick(&mut o);
        let (eb, ea) = pump(&mut b2, &mut a, o);
        assert!(ea.iter().any(|e| e.starts_with("wipe 2 friend reconnected")), "{ea:?} {eb:?}");
        assert!(a.ready() && b2.ready() && a.session.as_ref().unwrap().epoch == 2);
    }

    #[test]
    fn repeated_offer_gets_the_same_answer() {
        let (mut a, mut b) = (Chat::new(&test_key()), Chat::new(&test_key()));
        let mut o = Vec::new();
        a.tick(&mut o);
        let offer = o.iter().find_map(|x| if let Out::Packet(p) = x { Some(p.clone()) } else { None }).unwrap();
        let (mut r1, mut r2) = (Vec::new(), Vec::new());
        b.on_packet(&offer, &mut r1);
        b.on_packet(&offer, &mut r2); // the answer was lost, a re-sent its offer
        let ans = |r: &Vec<Out>| r.iter().find_map(|x| if let Out::Packet(p) = x { Some(p.clone()) } else { None });
        assert_eq!(ans(&r1), ans(&r2));
        assert!(!r2.iter().any(|x| matches!(x, Out::Event(e) if e.starts_with("wipe"))));
        let mut ev = Vec::new();
        a.on_packet(&ans(&r2).unwrap(), &mut ev);
        assert!(a.ready() && b.ready());
    }

    #[test]
    fn handshake_pieces_fit_a_packet_and_arrive_in_any_order() {
        let (mut a, mut b) = (Chat::new(&test_key()), Chat::new(&test_key()));
        let mut o = Vec::new();
        a.tick(&mut o);
        let offer = o.into_iter().find_map(|x| if let Out::Packet(p) = x { Some(p) } else { None }).unwrap();
        assert_eq!(offer.len(), OFFER_LEN);
        let mut parts = split(offer);
        assert!(parts.len() >= 2 && parts.iter().all(|p| p.len() <= 7 + FRAG_MAX));
        parts.reverse();
        let mut ev = Vec::new();
        b.on_packet(&parts[0], &mut ev);
        b.on_packet(&parts[0], &mut ev); // duplicate piece
        for p in &parts[1..] {
            b.on_packet(p, &mut ev);
        }
        assert!(b.ready(), "{ev:?}");
        let ans = ev.into_iter().find_map(|x| if let Out::Packet(p) = x { Some(p) } else { None }).unwrap();
        let mut ev = Vec::new();
        for p in split(ans) {
            a.on_packet(&p, &mut ev);
        }
        assert!(a.ready());
        assert_eq!(a.session.as_ref().unwrap().code, b.session.as_ref().unwrap().code);
        assert!(a.take_link_keys().is_some() && a.take_link_keys().is_none());
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(unhex(&hex(b"\x00\xffab")).unwrap(), b"\x00\xffab");
        assert!(unhex("abc").is_none() && unhex("zz").is_none());
    }
}
