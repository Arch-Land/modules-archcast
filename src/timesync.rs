//! Clock checks, without admin rights and without touching the system clock.
//!
//! The link hops ports on a 12-second wall-clock schedule, so both PCs' clocks must agree to
//! within a few seconds. Two independent measurements:
//!
//! * **Trusted time** (before connecting): the `Date` of an HTTPS answer from GitHub, the host
//!   archcast already uses for its signed updates. TLS authenticates the answer, nothing about
//!   you is sent (no cookies, a generic user agent), and only the time is read. If my clock is off,
//!   archcast corrects *its own* time ([`set_correction`]); Windows/Linux time stays as it is.
//! * **Friend's clock** (while connected): NTP-style timestamps over the end-to-end encrypted
//!   control channel. Shown in the window and used to warn; never trusted to change my clock
//!   (the friend's clock may be the wrong one).

use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Correction added to the system clock, in ms (0 = none).
static CORRECTION_MS: AtomicI64 = AtomicI64::new(0);

/// Below this, the system clock is left alone (the link tolerates a few seconds).
pub const IGNORE_MS: i64 = 400;

pub fn correction_ms() -> i64 {
    CORRECTION_MS.load(Ordering::SeqCst)
}

pub fn set_correction(ms: i64) {
    CORRECTION_MS.store(effective(ms), Ordering::SeqCst);
}

fn effective(ms: i64) -> i64 {
    if ms.abs() < IGNORE_MS { 0 } else { ms }
}

/// System time in ms since 1970.
fn system_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// archcast's time: the system clock plus the correction.
pub fn now() -> Duration {
    Duration::from_millis((system_ms() + correction_ms()).max(0) as u64)
}

/// Trusted sources: TLS-authenticated HTTPS hosts archcast talks to anyway.
pub const SOURCES: &[&str] = &["https://github.com/", "https://api.github.com/"];

/// "Date: Tue, 15 Nov 1994 08:12:31 GMT" (RFC 9110 IMF-fixdate) -> ms since 1970.
pub fn parse_http_date(v: &str) -> Option<i64> {
    let p: Vec<&str> = v.split_whitespace().collect();
    if p.len() != 6 || p[5] != "GMT" {
        return None;
    }
    let day: i64 = p[1].parse().ok()?;
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
        .iter()
        .position(|m| *m == p[2])? as i64
        + 1;
    let year: i64 = p[3].parse().ok()?;
    let t: Vec<i64> = p[4].split(':').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    if t.len() != 3 || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) || t[0] > 23 || t[1] > 59 || t[2] > 60 {
        return None;
    }
    // days from civil (Howard Hinnant)
    let (y, m) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 86400) + t[0] * 3600 + t[1] * 60 + t[2]) * 1000)
}

/// One measurement: (offset in ms = trusted - mine, uncertainty in ms).
fn measure(url: &str) -> Result<(i64, i64), String> {
    let t0 = system_ms();
    let out = crate::proc::hidden_cmd(crate::update::curl())
        .args(["--silent", "--show-error", "--head", "--proto", "=https", "--tlsv1.2", "--max-time", "5",
               "--user-agent", "archcast", "--output", "-"])
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let t1 = system_ms();
    if !out.status.success() {
        return Err(format!("{url}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    offset_from_head(&String::from_utf8_lossy(&out.stdout), t0, t1).map_err(|e| format!("{url}: {e}"))
}

/// From the response headers and my send/receive times: (offset, uncertainty) in ms.
fn offset_from_head(head: &str, t0: i64, t1: i64) -> Result<(i64, i64), String> {
    // the last Date wins (a proxy's CONNECT answer may come first)
    let date = head
        .lines()
        .rev()
        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("date")).map(|(_, v)| v.trim().to_string()))
        .ok_or("no Date in the answer")?;
    let server = parse_http_date(&date).ok_or_else(|| format!("unreadable Date '{date}'"))?;
    // The Date is truncated to the second: its true time lies in [server, server + 1000).
    let mid = (t0 + t1) / 2;
    Ok((server + 500 - mid, 500 + (t1 - t0) / 2))
}

/// Asks the reference time sources (HTTPS); both must agree. Returns (offset ms, uncertainty ms).
pub fn reference_offset() -> Result<(i64, i64), String> {
    let mut got = Vec::new();
    let mut errs = Vec::new();
    for u in SOURCES {
        match measure(u) {
            Ok(x) => got.push(x),
            Err(e) => errs.push(e),
        }
    }
    match got.as_slice() {
        [] => Err(errs.join("; ")),
        [one] => Ok(*one),
        [a, b, ..] if (a.0 - b.0).abs() <= a.1 + b.1 + 1000 => Ok(((a.0 + b.0) / 2, a.1.max(b.1))),
        [a, b, ..] => Err(format!("the time sources disagree ({} ms vs {} ms): not correcting", a.0, b.0)),
    }
}

/// Plain-language summary of an offset.
pub fn describe(offset_ms: i64) -> String {
    let a = offset_ms.abs();
    let dir = if offset_ms > 0 { "behind" } else { "ahead" };
    if a < IGNORE_MS {
        "in sync".into()
    } else if a < 60_000 {
        format!("{:.1} s {dir}", a as f64 / 1000.0)
    } else if a < 3_600_000 {
        format!("{} min {dir}", a / 60_000)
    } else {
        format!("{:.1} h {dir}", a as f64 / 3_600_000.0)
    }
}

// ---------------------------------------------------------------------------------------------
// Friend's clock (NTP-style, over the encrypted control channel)
// ---------------------------------------------------------------------------------------------

/// Offset of the friend's clock relative to mine from one exchange:
/// t1 = my send, t2 = friend's receive, t3 = friend's send, t4 = my receive (all ms).
/// Returns (offset = friend - me, round trip).
pub fn peer_offset(t1: i64, t2: i64, t3: i64, t4: i64) -> (i64, i64) {
    (((t2 - t1) + (t3 - t4)) / 2, (t4 - t1) - (t3 - t2))
}

/// archcast time in ms, for the exchanges.
pub fn now_ms() -> i64 {
    now().as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates() {
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784111777000));
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Fri, 11 Dec 2026 12:35:29 GMT"), Some(1796992529000));
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"), None);
        assert_eq!(parse_http_date("Sun, 06 Foo 1994 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("garbage"), None);
    }

    #[test]
    fn offset_from_headers() {
        let head = "HTTP/1.1 200 Connection Established\r\n\r\nHTTP/2 200\r\ndate: Thu, 01 Jan 1970 00:00:10 GMT\r\n\r\n";
        // my clock says 2.0 s at the middle of a 200 ms request: about 8.5 s behind
        assert_eq!(offset_from_head(head, 1900, 2100), Ok((8500, 600)));
        assert!(offset_from_head("HTTP/2 400\r\n", 0, 10).is_err());
    }

    #[test]
    fn ntp_math() {
        // friend 5 s ahead, 40 ms each way, 2 ms processing
        let (o, rtt) = peer_offset(1000, 6040, 6042, 1082);
        assert_eq!((o, rtt), (5000, 80));
    }

    #[test]
    fn small_offsets_are_ignored() {
        // (the global correction is not touched: other tests use the clock in parallel)
        assert_eq!(effective(150), 0);
        assert_eq!(effective(-5000), -5000);
        assert!(describe(-5000).contains("ahead"));
        assert_eq!(describe(100), "in sync");
    }
}
