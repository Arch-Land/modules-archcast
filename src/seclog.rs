//! The diagnostics log: kept only in memory, every line encrypted, never written to disk.
//!
//! Each line is sealed with ChaCha20-Poly1305 under a random key that exists only in this
//! process. A line is decrypted only while it is on screen (or copied by the user). `wipe`
//! destroys the key and all lines; it runs when a connection ends, when the window closes, and
//! when the system shuts down or restarts (the app closes then; nothing survives in any case,
//! since nothing is stored).

use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Error, Level::Warn, Level::Info, Level::Debug];

    pub fn name(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warning",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }

    pub fn parse(s: &str) -> Level {
        Level::ALL.into_iter().find(|l| l.name() == s).unwrap_or(Level::Info)
    }

    /// Guesses the level of a line from the background process.
    pub fn of(line: &str) -> Level {
        let l = line.to_ascii_lowercase();
        if l.starts_with("[debug]") || l.starts_with("frame=") || l.starts_with("size=") {
            Level::Debug
        } else if ["error", "cannot", "failed", "refused", "denied", "not found"].iter().any(|w| l.contains(w)) {
            Level::Error
        } else if ["warning", "lost", "no answer", "retry", "different key", "older archcast", "stopped ("].iter().any(|w| l.contains(w)) {
            Level::Warn
        } else {
            Level::Info
        }
    }
}

struct Line {
    level: Level,
    /// Seconds since the Unix epoch (shown as UTC clock time).
    at: u64,
    counter: u64,
    sealed: Vec<u8>,
}

pub struct SecLog {
    aead: ChaCha20Poly1305,
    iv: [u8; 12],
    counter: u64,
    lines: VecDeque<Line>,
    max: usize,
}

/// A decrypted line, wiped from memory when dropped.
pub struct Entry {
    pub level: Level,
    pub at: u64,
    pub text: Zeroizing<String>,
}

fn fresh() -> (ChaCha20Poly1305, [u8; 12]) {
    let mut k = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut k[..]).expect("OS random generator");
    let mut iv = [0u8; 12];
    getrandom::fill(&mut iv).expect("OS random generator");
    (ChaCha20Poly1305::new_from_slice(&k[..]).expect("32-byte key"), iv)
}

impl SecLog {
    pub fn new(max: usize) -> SecLog {
        let (aead, iv) = fresh();
        SecLog { aead, iv, counter: 0, lines: VecDeque::new(), max: max.max(50) }
    }

    pub fn set_max(&mut self, max: usize) {
        self.max = max.max(50);
        while self.lines.len() > self.max {
            self.lines.pop_front();
        }
    }

    pub fn push(&mut self, text: &str) {
        self.push_level(Level::of(text), text);
    }

    pub fn push_level(&mut self, level: Level, text: &str) {
        self.counter += 1;
        let n = crate::chat::nonce(&self.iv, self.counter);
        let sealed = self.aead.encrypt(&n, text.as_bytes()).expect("encrypt");
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        self.lines.push_back(Line { level, at, counter: self.counter, sealed });
        while self.lines.len() > self.max {
            self.lines.pop_front();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// Decrypts the lines at or above `level` (most important = lowest).
    pub fn read(&self, level: Level) -> Vec<Entry> {
        self.lines
            .iter()
            .filter(|l| l.level <= level)
            .filter_map(|l| {
                let pt = Zeroizing::new(self.aead.decrypt(&crate::chat::nonce(&self.iv, l.counter), l.sealed.as_slice()).ok()?);
                let text = Zeroizing::new(String::from_utf8_lossy(&pt).into_owned());
                Some(Entry { level: l.level, at: l.at, text })
            })
            .collect()
    }

    /// Destroys every line and the key; later lines get a new key.
    pub fn wipe(&mut self) {
        for l in self.lines.iter_mut() {
            l.sealed.zeroize();
        }
        self.lines.clear();
        self.iv.zeroize();
        let (aead, iv) = fresh();
        self.aead = aead; // the old cipher (and its key) is dropped and zeroized here
        self.iv = iv;
        self.counter = 0;
    }
}

impl Drop for SecLog {
    fn drop(&mut self) {
        self.wipe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_sealed_and_wiped() {
        let mut l = SecLog::new(100);
        l.push("[link] direct path OPEN");
        l.push("[share] cannot start capture");
        assert!(!l.lines[0].sealed.windows(4).any(|w| w == b"link"), "stored in the clear");
        let all = l.read(Level::Debug);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].text.as_str(), "[link] direct path OPEN");
        assert_eq!(l.read(Level::Error).len(), 1);
        l.wipe();
        assert_eq!(l.len(), 0);
        l.push("after");
        assert_eq!(l.read(Level::Debug)[0].text.as_str(), "after");
        for i in 0..500 {
            l.push(&format!("{i}"));
        }
        assert_eq!(l.len(), 100);
    }
}
