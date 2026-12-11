//! "tailscale" plugin: create a new shared key with a tailnet device inside archcast, so the key
//! never has to be sent through a chat app or e-mail.
//!
//! * The receiving PC listens on its own Tailscale address only (TCP 7099), for one exchange,
//!   at most 2 minutes, and only answers devices of its own tailnet (`tailscale status`).
//! * The two PCs run a fresh hybrid key exchange (X25519 + ML-KEM-1024) inside Tailscale's
//!   WireGuard tunnel. The new shared key comes from both secrets; it never crosses the network.
//! * Both people compare the check code. Only when you confirm that it matches is the key saved.
//!   A device in the middle would cause different codes.
//! * From then on, every connection uses archcast's normal handshake with that key, with or
//!   without Tailscale.

use crate::config;
use crate::proc::event;
use ml_kem::{Ciphertext, Decapsulate, Encapsulate, Kem, KeyExport, MlKem1024, TryKeyInit};
use std::io::{self, BufRead, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

pub const PORT: u16 = 7099;
const MAGIC: &[u8; 6] = b"ACTK1\n";
const EK_LEN: usize = 1568;
const CT_LEN: usize = 1568;
const WAIT: Duration = Duration::from_secs(120);

fn random32() -> Result<[u8; 32], String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| format!("OS random generator: {e}"))?;
    Ok(b)
}

/// A shared key (archcast's key alphabet) drawn from a 32-byte secret.
pub fn key_from_secret(secret: &[u8; 32]) -> Zeroizing<String> {
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let limit = 256 - (256 % CHARS.len());
    let mut out = Zeroizing::new(String::new());
    let mut block = 0u32;
    while out.len() < config::NEW_KEY_LEN {
        let bytes = Zeroizing::new(config::hmac(secret, &[b"archcast/v1/tailnet-key/chars", &block.to_be_bytes()]));
        for &b in bytes.iter() {
            if (b as usize) < limit && out.len() < config::NEW_KEY_LEN {
                out.push(CHARS[b as usize % CHARS.len()] as char);
            }
        }
        block += 1;
    }
    out
}

fn derive(ss_x: &[u8], ss_pq: &[u8], offer: &[u8], answer: &[u8]) -> Zeroizing<String> {
    use sha2::{Digest, Sha256};
    // transcript hash (public), then both shared secrets keyed together
    let th = Sha256::new().chain_update(b"archcast/v1/tailnet-key/transcript").chain_update(offer).chain_update(answer).finalize();
    let ikm = Zeroizing::new([ss_x, ss_pq].concat());
    let secret = Zeroizing::new(config::hmac(&ikm, &[b"archcast/v1/tailnet-key", th.as_slice()]));
    key_from_secret(&secret)
}

fn read_exact_timeout(s: &mut TcpStream, n: usize) -> io::Result<Vec<u8>> {
    let mut b = vec![0u8; n];
    s.read_exact(&mut b)?;
    Ok(b)
}

/// The tailnet device with this address, if it is one.
fn tailnet_name(ip: &IpAddr) -> Option<String> {
    let st = crate::tailscale::status();
    st.peers.into_iter().find(|p| p.ip == ip.to_string()).map(|p| p.name)
}

fn my_tailnet_ip() -> Result<IpAddr, String> {
    let st = crate::tailscale::status();
    if !st.running() {
        return Err("Tailscale is not running or not logged in".into());
    }
    st.my_ips.iter().filter_map(|i| i.parse().ok()).find(IpAddr::is_ipv4).ok_or("no Tailscale address".into())
}

/// Sends a new key to the tailnet device `peer` (it must be waiting: `archcast tailnet-key receive`).
pub fn send(peer: &str) -> Result<(Zeroizing<String>, String), String> {
    let ip: IpAddr = peer.trim().parse().map_err(|_| format!("not an IP address: {peer}"))?;
    let name = tailnet_name(&ip).ok_or(format!("{ip} is not a device in your tailnet"))?;
    eprintln!("[tailnet-key] contacting {name} ({ip}) through Tailscale...");
    let mut s = TcpStream::connect_timeout(&SocketAddr::new(ip, PORT), Duration::from_secs(10))
        .map_err(|e| format!("{name} is not waiting for a key ({e}); ask them to click \"Receive a key\" first"))?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    Ok((offer_side(&mut s).map_err(|e| format!("{name}: {e}"))?, name))
}

fn offer_side(s: &mut TcpStream) -> Result<Zeroizing<String>, String> {
    let x = StaticSecret::from(random32()?);
    let (dk, ek) = MlKem1024::generate_keypair();
    let mut offer = MAGIC.to_vec();
    offer.extend(PublicKey::from(&x).as_bytes());
    offer.extend(ek.to_bytes().as_slice());
    s.write_all(&offer).map_err(|e| e.to_string())?;
    let answer = read_exact_timeout(s, MAGIC.len() + 32 + CT_LEN).map_err(|e| format!("no answer: {e}"))?;
    if &answer[..MAGIC.len()] != MAGIC {
        return Err("unexpected answer".into());
    }
    let their: [u8; 32] = answer[6..38].try_into().expect("length checked");
    let ct = Ciphertext::<MlKem1024>::try_from(&answer[38..]).map_err(|_| "bad answer")?;
    let ss_pq = dk.decapsulate(&ct);
    let ss_x = x.diffie_hellman(&PublicKey::from(their));
    if !ss_x.was_contributory() {
        return Err("bad answer".into());
    }
    Ok(derive(ss_x.as_bytes(), ss_pq.as_slice(), &offer, &answer))
}

/// Waits (up to 2 minutes) for one tailnet device to send a new key.
pub fn receive(stop: &dyn Fn() -> bool) -> Result<(Zeroizing<String>, String, String), String> {
    let me = my_tailnet_ip()?;
    let l = TcpListener::bind(SocketAddr::new(me, PORT)).map_err(|e| format!("cannot listen on {me}:{PORT}: {e}"))?;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    eprintln!("[tailnet-key] waiting on {me} (Tailscale only) for a tailnet device to send a key...");
    event("tailkey", &format!("waiting {me}"));
    let t0 = Instant::now();
    let (mut s, from) = loop {
        if stop() || t0.elapsed() > WAIT {
            return Err("no key arrived (stopped waiting)".into());
        }
        match l.accept() {
            Ok((s, a)) => match tailnet_name(&a.ip()) {
                Some(_) => break (s, a),
                None => eprintln!("[tailnet-key] ignored {}: not in your tailnet", a.ip()),
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e.to_string()),
        }
    };
    drop(l); // one exchange only
    let name = tailnet_name(&from.ip()).unwrap_or_default();
    s.set_nonblocking(false).ok();
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    Ok((answer_side(&mut s)?, name, from.ip().to_string()))
}

fn answer_side(s: &mut TcpStream) -> Result<Zeroizing<String>, String> {
    let offer = read_exact_timeout(s, MAGIC.len() + 32 + EK_LEN).map_err(|e| e.to_string())?;
    if &offer[..MAGIC.len()] != MAGIC {
        return Err("unexpected data".into());
    }
    let their: [u8; 32] = offer[6..38].try_into().expect("length checked");
    let ek = ml_kem::EncapsulationKey::<MlKem1024>::new_from_slice(&offer[38..]).map_err(|_| "bad offer")?;
    let (ct, ss_pq) = ek.encapsulate();
    let x = StaticSecret::from(random32()?);
    let mut answer = MAGIC.to_vec();
    answer.extend(PublicKey::from(&x).as_bytes());
    answer.extend(ct.as_slice());
    s.write_all(&answer).map_err(|e| e.to_string())?;
    let ss_x = x.diffie_hellman(&PublicKey::from(their));
    if !ss_x.was_contributory() {
        return Err("bad offer".into());
    }
    Ok(derive(ss_x.as_bytes(), ss_pq.as_slice(), &offer, &answer))
}

/// Shows the check code and saves the key (and the friend's address) only after "yes".
pub fn confirm_and_save(key: &str, name: &str, ip: &str, answers: &mut dyn BufRead) -> Result<(), String> {
    let code = config::fingerprint(key);
    eprintln!("[tailnet-key] new key with {name}: check code {code}. Compare it with your friend's screen.");
    event("tailkey", &format!("code {code} {ip} {name}"));
    eprint!("Does your friend see the same code {code}? Type yes to save it: ");
    let mut line = String::new();
    answers.read_line(&mut line).map_err(|e| e.to_string())?;
    if line.trim() != "yes" {
        event("tailkey", "cancelled");
        return Err("not saved".into());
    }
    let mut s = config::Settings::load();
    s.key = key.to_string();
    s.peer = ip.to_string();
    s.save().map_err(|e| e.to_string())?;
    eprintln!("[tailnet-key] saved: shared key (check code {code}) and {name} ({ip}) as your friend");
    event("tailkey", &format!("saved {code}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_get_the_same_new_key() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || answer_side(&mut l.accept().unwrap().0).unwrap());
        let mine = offer_side(&mut TcpStream::connect(addr).unwrap()).unwrap();
        let theirs = t.join().unwrap();
        assert_eq!(*mine, *theirs);
        assert!(config::check_key(&mine).is_ok());
    }

    #[test]
    fn keys_are_valid_and_depend_on_every_input() {
        let k = derive(b"x", b"pq", b"offer", b"answer");
        assert!(config::check_key(&k).is_ok());
        assert_eq!(k.len(), config::NEW_KEY_LEN);
        assert_eq!(*k, *derive(b"x", b"pq", b"offer", b"answer"));
        for other in [derive(b"y", b"pq", b"offer", b"answer"), derive(b"x", b"pr", b"offer", b"answer"),
                      derive(b"x", b"pq", b"offes", b"answer"), derive(b"x", b"pq", b"offer", b"answes")] {
            assert_ne!(*k, *other);
        }
    }
}
