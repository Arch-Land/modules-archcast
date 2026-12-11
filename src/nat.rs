//! Getting through home routers.
//!
//! * [`PortMap`]: optional (opt-in) UPnP port forwarding. While connected, the router forwards
//!   the link's UDP ports to this PC, so the friend can reach us even when hole punching fails
//!   (port-changing or "symmetric" NAT on their side). Short leases, renewed while running and
//!   removed on exit: if archcast is killed, the router drops them by itself within minutes.
//! * [`test`]: the connection test. Asks two public STUN servers which public address/port they
//!   see, to tell whether this router keeps ports (hole punching works), changes them, or changes
//!   them per destination; plus carrier-grade NAT, UPnP and IPv6 checks. Only runs when asked.

use igd_next::{PortMappingProtocol, SearchOptions};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Router lease for each forwarded port; renewed well before it runs out.
const LEASE_S: u32 = 900;
const RENEW: Duration = Duration::from_secs(300);
const DESCRIPTION: &str = "archcast (P2P screen sharing)";

// ---------------------------------------------------------------------------------------------
// UPnP port forwarding
// ---------------------------------------------------------------------------------------------

pub struct PortMap {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PortMap {
    /// Starts forwarding UDP `base..base+slots` to this PC in the background (the link does not
    /// wait for it). Logs what happened; failures only mean "no help from the router".
    pub fn open(base: u16, slots: u16, bind: Option<IpAddr>) -> PortMap {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let worker = thread::spawn(move || forward(base, slots, bind, &stop2));
        PortMap { stop, worker: Some(worker) }
    }
}

impl Drop for PortMap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn find_gateway() -> Result<igd_next::Gateway, String> {
    let mut o = SearchOptions::default();
    o.timeout = Some(Duration::from_secs(3));
    o.single_search_timeout = Some(Duration::from_secs(2));
    // tests: send the discovery to a fake router instead of the LAN multicast group
    if let Some(a) = std::env::var("ARCHCAST_TEST_SSDP").ok().and_then(|a| a.parse::<SocketAddr>().ok()) {
        o.broadcast_address = a;
        o.allowed_gateway_ips = vec![a.ip()]; // the library refuses loopback routers otherwise
    }
    igd_next::search_gateway(o).map_err(|e| e.to_string())
}

/// This PC's LAN address towards `to` (no packet is sent).
fn local_ip_towards(to: SocketAddr) -> Option<IpAddr> {
    let any: SocketAddr = if to.is_ipv6() { (Ipv6Addr::UNSPECIFIED, 0).into() } else { (Ipv4Addr::UNSPECIFIED, 0).into() };
    let s = UdpSocket::bind(any).ok()?;
    s.connect(to).ok()?;
    Some(s.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

fn forward(base: u16, slots: u16, bind: Option<IpAddr>, stop: &AtomicBool) {
    let last = base + slots - 1;
    let gw = match find_gateway() {
        Ok(g) => g,
        Err(e) => {
            eprintln!(
                "[upnp] no UPnP router answered ({e}). It may be switched off in the router settings; \
                 forward UDP {base}-{last} to this PC by hand, or run `archcast nat-test`."
            );
            return;
        }
    };
    let Some(lan_ip) = bind.filter(|b| b.is_ipv4() && !b.is_unspecified()).or_else(|| local_ip_towards(gw.addr)) else {
        eprintln!("[upnp] router found at {}, but this PC's LAN address is unknown", gw.addr.ip());
        return;
    };
    match gw.get_external_ip() {
        Ok(ext) if is_shared_v4(ext) => eprintln!(
            "[upnp] warning: your router's internet address {ext} is itself behind your ISP's NAT \
             (carrier-grade NAT): forwarding on your router cannot make you reachable. See `archcast nat-test`."
        ),
        Ok(ext) => eprintln!("[upnp] router {} (internet address {ext})", gw.addr.ip()),
        Err(e) => eprintln!("[upnp] router {} (could not read its internet address: {e})", gw.addr.ip()),
    }

    let add_all = |quiet: bool| -> Vec<u16> {
        let mut ok = Vec::new();
        for p in base..=last {
            match gw.add_port(PortMappingProtocol::UDP, p, SocketAddr::new(lan_ip, p), LEASE_S, DESCRIPTION) {
                Ok(()) => ok.push(p),
                Err(e) if !quiet => eprintln!("[upnp] router refused to forward UDP {p}: {e}"),
                Err(_) => {}
            }
        }
        ok
    };
    let mut mapped = add_all(false);
    if mapped.is_empty() {
        return;
    }
    eprintln!(
        "[upnp] router forwards UDP {} to {lan_ip} while archcast runs (removed when you disconnect)",
        if mapped.len() == slots as usize { format!("{base}-{last}") } else { format!("{mapped:?}") }
    );

    let mut renewed = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(200));
        if renewed.elapsed() >= RENEW {
            mapped = add_all(true);
            renewed = Instant::now();
        }
    }
    for p in &mapped {
        let _ = gw.remove_port(PortMappingProtocol::UDP, *p);
    }
    eprintln!("[upnp] router port forwarding removed");
}

/// Private, shared (carrier-grade NAT, 100.64/10) or otherwise non-public IPv4.
pub fn is_shared_v4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private() || v.is_loopback() || v.is_link_local() || v.is_unspecified() || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(_) => false,
    }
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xe000) == 0x2000 // 2000::/3, global unicast
}

// ---------------------------------------------------------------------------------------------
// STUN (RFC 8489 Binding request, the minimum needed to read our public address)
// ---------------------------------------------------------------------------------------------

const MAGIC: u32 = 0x2112_A442;
const STUN_SERVERS: &[&str] = &["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

fn binding_request(tid: &[u8; 12]) -> [u8; 20] {
    let mut r = [0u8; 20];
    r[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    r[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    r[8..20].copy_from_slice(tid);
    r
}

/// Reads the mapped address from a Binding success response with our transaction id.
pub fn parse_binding_response(b: &[u8], tid: &[u8; 12]) -> Option<SocketAddr> {
    if b.len() < 20 || b[0..2] != [0x01, 0x01] || b[4..8] != MAGIC.to_be_bytes() || b[8..20] != tid[..] {
        return None;
    }
    let end = (20 + u16::from_be_bytes([b[2], b[3]]) as usize).min(b.len());
    let (mut i, mut plain) = (20, None);
    while i + 4 <= end {
        let t = u16::from_be_bytes([b[i], b[i + 1]]);
        let l = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        let v = b.get(i + 4..i + 4 + l)?;
        match t {
            0x0020 => return decode_addr(v, Some(tid)),
            0x0001 => plain = decode_addr(v, None),
            _ => {}
        }
        i += 4 + l.div_ceil(4) * 4;
    }
    plain
}

fn decode_addr(v: &[u8], xor_tid: Option<&[u8; 12]>) -> Option<SocketAddr> {
    let mut key = [0u8; 16];
    if let Some(tid) = xor_tid {
        key[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        key[4..16].copy_from_slice(tid);
    }
    let port = u16::from_be_bytes([*v.get(2)?, *v.get(3)?]) ^ u16::from_be_bytes([key[0], key[1]]);
    match v.get(1)? {
        1 => {
            let a: [u8; 4] = v.get(4..8)?.try_into().ok()?;
            let a: Vec<u8> = a.iter().zip(&key).map(|(x, k)| x ^ k).collect();
            Some(SocketAddr::new(IpAddr::from([a[0], a[1], a[2], a[3]]), port))
        }
        2 => {
            let a: [u8; 16] = v.get(4..20)?.try_into().ok()?;
            let mut o = [0u8; 16];
            for (n, x) in o.iter_mut().enumerate() {
                *x = a[n] ^ key[n];
            }
            Some(SocketAddr::new(IpAddr::from(o), port))
        }
        _ => None,
    }
}

/// Asks one STUN server which address it sees `sock` as.
fn stun(sock: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    let mut tid = [0u8; 12];
    getrandom::fill(&mut tid).ok()?;
    let req = binding_request(&tid);
    let mut buf = [0u8; 1500];
    sock.set_read_timeout(Some(Duration::from_millis(250))).ok()?;
    for _ in 0..4 {
        sock.send_to(&req, server).ok()?;
        let until = Instant::now() + Duration::from_millis(700);
        while Instant::now() < until {
            if let Ok((n, from)) = sock.recv_from(&mut buf)
                && from == server
                && let Some(a) = parse_binding_response(&buf[..n], &tid)
            {
                return Some(a);
            }
        }
    }
    None
}

fn resolve(host: &str, v6: bool) -> Option<SocketAddr> {
    host.to_socket_addrs().ok()?.find(|a| a.is_ipv6() == v6)
}

// ---------------------------------------------------------------------------------------------
// archcast nat-test
// ---------------------------------------------------------------------------------------------

/// What this router does to outgoing UDP ports, from the STUN answers.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    NoAnswer,
    NoNat,
    KeepsPorts,
    ChangesPort,
    PerDestination,
}

pub fn verdict(local: SocketAddr, mapped: &[SocketAddr]) -> Verdict {
    let Some(first) = mapped.first() else { return Verdict::NoAnswer };
    if mapped.iter().any(|m| m != first) {
        Verdict::PerDestination
    } else if first.ip() == local.ip() {
        Verdict::NoNat
    } else if first.port() == local.port() {
        Verdict::KeepsPorts
    } else {
        Verdict::ChangesPort
    }
}

pub fn test(port: u16) -> Result<(), String> {
    let last = port + crate::link::PORT_SLOTS - 1;
    eprintln!(
        "[nat] asking public STUN servers (Google, Cloudflare) which address they see. They learn your \
         public IP, like any website; nothing about archcast, your friend or the key."
    );
    let sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
        Ok(s) => s,
        Err(_) => {
            eprintln!("[nat] UDP {port} is busy (archcast running?): testing from another port instead");
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?
        }
    };
    let lport = sock.local_addr().map_err(|e| e.to_string())?.port();
    let lan_ip = local_ip_towards(([192, 0, 2, 1], 9).into()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let local = SocketAddr::new(lan_ip, lport);

    let test_servers = std::env::var("ARCHCAST_TEST_STUN").ok(); // tests: fake servers, comma-separated
    let servers: Vec<&str> = match &test_servers {
        Some(t) => t.split(',').collect(),
        None => STUN_SERVERS.to_vec(),
    };
    let mut mapped = Vec::new();
    for host in servers {
        match resolve(host, false).and_then(|srv| stun(&sock, srv)) {
            Some(m) => {
                eprintln!("[nat] {host:<26} sees this PC (UDP {lport}) as {m}");
                mapped.push(m);
            }
            None => eprintln!("[nat] {host:<26} no answer"),
        }
    }
    let public = mapped.first().map(|m| m.ip());
    eprintln!("[nat] this PC: {lan_ip}; public IPv4: {}", public.map(|p| p.to_string()).unwrap_or("unknown".into()));
    let v = verdict(local, &mapped);
    let verdict_text = match v {
        Verdict::NoAnswer => "no STUN server answered: outgoing UDP looks blocked (firewall?). archcast \
            cannot connect over IPv4 from this network as it is."
            .to_string(),
        Verdict::NoNat => format!(
            "no NAT: this PC has the public address itself. Only its firewall matters: allow UDP {port}-{last}."
        ),
        Verdict::KeepsPorts => "your router keeps port numbers: hole punching should work from this side \
            (your friend's router must cooperate too: ask them to run this test)."
            .to_string(),
        Verdict::ChangesPort => format!(
            "your router CHANGES the port ({lport} -> {}), but the same for every destination. Hole punching \
             only works if your friend's router is easy-going. Reliable fix: UPnP or forwarding UDP {port}-{last} \
             to this PC (on this side or your friend's).",
            mapped[0].port()
        ),
        Verdict::PerDestination => format!(
            "your router uses a DIFFERENT port for each destination (symmetric NAT): hole punching from this \
             side fails unless your friend's side is reachable. Fix: UPnP or forwarding UDP {port}-{last} on \
             one side, or IPv6."
        ),
    };
    eprintln!("[nat] => {verdict_text}");

    // the router itself (LAN only)
    match find_gateway() {
        Ok(gw) => match gw.get_external_ip() {
            Ok(ext) if is_shared_v4(ext) => eprintln!(
                "[nat] UPnP router found, but its internet address {ext} is a shared/private one: your ISP \
                 has its own NAT in front of your router (carrier-grade NAT). Forwarding ports on your router \
                 (or UPnP) CANNOT make you reachable. Use IPv6, ask the ISP for a public IPv4, or let your \
                 friend's side be the reachable one."
            ),
            Ok(ext) if public.is_some_and(|p| p != ext) => eprintln!(
                "[nat] UPnP router reports {ext}, but the internet sees {}: there is another router/NAT in \
                 between (double NAT). Forwarding on this router alone will not be enough.",
                public.unwrap()
            ),
            Ok(ext) => eprintln!(
                "[nat] UPnP router found ({}internet address {ext}): turning on \"Open the ports on my router \
                 automatically (UPnP)\" in the advanced settings (or --upnp) should make this side reachable.",
                if public == Some(ext) { "it has your public address, " } else { "" }
            ),
            Err(e) => eprintln!("[nat] UPnP router found at {}, but it did not answer ({e})", gw.addr.ip()),
        },
        Err(_) => eprintln!(
            "[nat] no UPnP router answered (switched off or unsupported). Manual alternative: forward UDP \
             {port}-{last} to {lan_ip} in the router's settings, if it has a public address."
        ),
    }

    // IPv6: no NAT at all when both sides have it
    let v6 = local_ip_towards(SocketAddr::new(IpAddr::V6("2001:4860:4860::8888".parse().unwrap()), 53))
        .and_then(|ip| match ip {
            IpAddr::V6(a) if is_global_v6(a) => Some(a),
            _ => None,
        });
    match v6 {
        Some(a) => {
            let works = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
                .ok()
                .and_then(|s| resolve(STUN_SERVERS[0], true).and_then(|srv| stun(&s, srv)));
            if works.is_some() {
                eprintln!(
                    "[nat] IPv6 works ({a}). If your friend has IPv6 too, connect with each other's IPv6 \
                     address: no NAT involved, only firewalls (allow UDP {port}-{last})."
                );
            } else {
                eprintln!("[nat] IPv6 address {a} present, but the IPv6 internet did not answer");
            }
        }
        None => eprintln!("[nat] no IPv6 internet address on this PC"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(tid: &[u8; 12], addr: SocketAddr) -> Vec<u8> {
        let mut key = [0u8; 16];
        key[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        key[4..16].copy_from_slice(tid);
        let mut v = vec![0, if addr.is_ipv4() { 1 } else { 2 }];
        v.extend((addr.port() ^ 0x2112).to_be_bytes());
        let raw: Vec<u8> = match addr.ip() {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        v.extend(raw.iter().zip(&key).map(|(x, k)| x ^ k));
        // an unknown attribute with padding first, then XOR-MAPPED-ADDRESS
        let mut attrs = vec![0x80, 0x22, 0, 3, b'a', b'b', b'c', 0];
        attrs.extend([0x00, 0x20]);
        attrs.extend((v.len() as u16).to_be_bytes());
        attrs.extend(&v);
        let mut m = vec![0x01, 0x01];
        m.extend((attrs.len() as u16).to_be_bytes());
        m.extend(MAGIC.to_be_bytes());
        m.extend(tid);
        m.extend(attrs);
        m
    }

    #[test]
    fn stun_response_parsing() {
        let tid = [7u8; 12];
        for a in ["203.0.113.9:51234", "[2001:db8::42]:7001"] {
            let a: SocketAddr = a.parse().unwrap();
            assert_eq!(parse_binding_response(&response(&tid, a), &tid), Some(a));
        }
        let a: SocketAddr = "203.0.113.9:1".parse().unwrap();
        let r = response(&tid, a);
        assert_eq!(parse_binding_response(&r, &[8u8; 12]), None, "other transaction");
        assert_eq!(parse_binding_response(&r[..30], &tid), None, "truncated");
        assert_eq!(binding_request(&tid)[4..8], MAGIC.to_be_bytes());
    }

    #[test]
    fn verdicts() {
        let l: SocketAddr = "192.168.1.5:7001".parse().unwrap();
        let p = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(verdict(l, &[]), Verdict::NoAnswer);
        assert_eq!(verdict(l, &[p("203.0.113.9:7001"), p("203.0.113.9:7001")]), Verdict::KeepsPorts);
        assert_eq!(verdict(l, &[p("203.0.113.9:40000"), p("203.0.113.9:40000")]), Verdict::ChangesPort);
        assert_eq!(verdict(l, &[p("203.0.113.9:40000"), p("203.0.113.9:40001")]), Verdict::PerDestination);
        assert_eq!(verdict(p("203.0.113.9:7001"), &[p("203.0.113.9:7001")]), Verdict::NoNat);
    }

    #[test]
    fn shared_addresses() {
        for a in ["100.64.0.1", "100.127.255.254", "10.1.2.3", "192.168.0.1", "172.16.5.5"] {
            assert!(is_shared_v4(a.parse().unwrap()), "{a}");
        }
        for a in ["100.128.0.1", "100.63.255.255", "203.0.113.9", "8.8.8.8"] {
            assert!(!is_shared_v4(a.parse().unwrap()), "{a}");
        }
        assert!(is_global_v6("2804:14c::1".parse().unwrap()));
        assert!(!is_global_v6("fe80::1".parse().unwrap()) && !is_global_v6("fd00::1".parse().unwrap()));
    }
}
