//! Settings shared by the GUI and the CLI (plain `key=value` file in the user's config dir), and
//! the shared key: generation, validation, fingerprint.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 7001;
pub const KEY_MIN: usize = 10;
pub const KEY_MAX: usize = 64;

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    /// Last friend's IP/host.
    pub peer: String,
    /// Shared key (identical on both PCs).
    pub key: String,
    /// Base UDP port; the link hops over port..port+7.
    pub port: u16,
    /// GUI: share my screen when connected.
    pub share: bool,
    /// GUI: watch the friend's screen when connected.
    pub view: bool,
    pub fps: u32,
    pub bitrate_mbit: u32,
    pub max_width: u32,
    /// Linux: wf-recorder output name (DP-1). Windows: monitor number (0 = first).
    pub monitor: String,
    /// Windows only: capture rectangle WxH+X+Y of the virtual desktop (forces gdigrab).
    pub region: String,
    /// auto | cpu | nvenc | qsv | amf | vaapi
    pub encoder: String,
    /// Video format: h264 | hevc | av1.
    pub codec: String,
    pub test_source: bool,
    /// Video buffer (SRT latency) in ms; 0 = automatic from the measured round-trip time.
    pub latency_ms: u32,
    /// Share my computer's sound (what I hear) along with the screen.
    pub audio: bool,
    /// Which sounds to share (see sound.rs); empty = the computer's sound.
    pub audio_from: String,
    /// Keep voice chat apps (`audio_exclude`) and archcast's own players out of "Everything I
    /// hear", so a friend in the same voice call doesn't hear themselves.
    pub audio_isolate: bool,
    /// Voice chat apps to keep out, `|`-separated parts of program names.
    pub audio_exclude: String,
    /// Ask the router (UPnP) to forward the link's UDP ports while connected. Opt-in.
    pub upnp: bool,
    /// Window theme: dark | light | system.
    pub theme: String,
    /// Window zoom in percent.
    pub ui_scale: u32,
    /// Chat: default self-destruct time in seconds (0 = keep until disconnect).
    pub chat_ttl: u32,
    /// Copied secrets leave the clipboard after this many seconds.
    pub clip_clear_s: u32,
    /// Check this PC's clock against a trusted HTTPS time before connecting, and correct
    /// archcast's own time if it is off (the system clock is never changed).
    pub time_sync: bool,
    /// Enabled plugins (names, `|`-separated). Installed plugins stay off until listed here.
    pub plugins: String,
    /// Diagnostics log: lowest level shown (error | warning | info | debug).
    pub log_level: String,
    /// Diagnostics log: lines kept in (encrypted) memory.
    pub log_max: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            peer: String::new(),
            key: String::new(),
            port: DEFAULT_PORT,
            share: true,
            view: true,
            fps: 30,
            bitrate_mbit: 4,
            max_width: 1920,
            monitor: String::new(),
            region: String::new(),
            encoder: "auto".into(),
            codec: "h264".into(),
            test_source: false,
            latency_ms: 0,
            audio: true,
            audio_from: "system".into(),
            audio_isolate: true,
            audio_exclude: crate::audio::DEFAULT_EXCLUDE.into(),
            upnp: false,
            theme: "dark".into(),
            ui_scale: 100,
            chat_ttl: 0,
            clip_clear_s: 30,
            time_sync: true,
            plugins: String::new(),
            log_level: "info".into(),
            log_max: 2000,
        }
    }
}

pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = env::var_os("ARCHCAST_CONFIG") {
        return Some(PathBuf::from(p));
    }
    let dir = if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?)
    } else if let Some(x) = env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        PathBuf::from(x)
    } else {
        PathBuf::from(env::var_os("HOME")?).join(".config")
    };
    Some(dir.join("archcast").join("settings.txt"))
}

impl Settings {
    pub fn load() -> Self {
        config_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| Self::parse(&t))
            .unwrap_or_default()
    }

    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        let mut version = 1;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim().to_string();
            let b = v == "1";
            match k.trim() {
                "peer" => s.peer = v,
                "key" => s.key = v,
                // "base_port" = 0.1.x name
                "port" | "base_port" => s.port = v.parse().unwrap_or(s.port),
                "share" => s.share = b,
                "view" => s.view = b,
                "fps" => s.fps = v.parse().unwrap_or(s.fps),
                "bitrate_mbit" => s.bitrate_mbit = v.parse().unwrap_or(s.bitrate_mbit),
                "max_width" => s.max_width = v.parse().unwrap_or(s.max_width),
                // "output" = 0.1.x name
                "monitor" | "output" => s.monitor = v,
                "region" => s.region = v,
                "encoder" => s.encoder = v,
                "codec" => s.codec = crate::media::Codec::parse(&v).key().into(),
                "test_source" => s.test_source = b,
                "latency_ms" => s.latency_ms = v.parse().unwrap_or(s.latency_ms),
                "settings_version" => version = v.parse().unwrap_or(1),
                "audio" => s.audio = b,
                "audio_from" => s.audio_from = crate::sound::to_text(&crate::sound::parse_list(&v)),
                "audio_isolate" => s.audio_isolate = b,
                "audio_exclude" => s.audio_exclude = crate::audio::exclude_list(&v).join("|"),
                "upnp" => s.upnp = b,
                "theme" if ["dark", "light", "system"].contains(&v.as_str()) => s.theme = v,
                "ui_scale" => s.ui_scale = v.parse::<u32>().map(|x| x.clamp(70, 200)).unwrap_or(s.ui_scale),
                "chat_ttl" => s.chat_ttl = v.parse::<u32>().map(|x| x.min(86400)).unwrap_or(s.chat_ttl),
                "clip_clear_s" => s.clip_clear_s = v.parse::<u32>().map(|x| x.clamp(5, 600)).unwrap_or(s.clip_clear_s),
                "time_sync" => s.time_sync = b,
                "plugins" => s.plugins = crate::plugin::toggle(&v, "", false),
                "log_level" => s.log_level = v,
                "log_max" => s.log_max = v.parse::<u32>().map(|x| x.clamp(100, 20000)).unwrap_or(s.log_max),
                _ => {}
            }
        }
        if version < 2 && s.latency_ms == 300 {
            s.latency_ms = 0; // 300 was the old fixed default: switch to automatic
        }
        if version < 3 && (1..240).contains(&s.latency_ms) {
            s.latency_ms = 0; // buffers this small made videos and games stutter: automatic
        }
        s
    }

    pub fn to_text(&self) -> String {
        let b = |x: bool| if x { "1" } else { "0" };
        format!(
            "# archcast settings (contains your shared key: keep this file private)\n\
             settings_version=3\npeer={}\nkey={}\nport={}\nshare={}\nview={}\nfps={}\nbitrate_mbit={}\nmax_width={}\n\
             monitor={}\nregion={}\nencoder={}\ncodec={}\ntest_source={}\nlatency_ms={}\naudio={}\naudio_from={}\naudio_isolate={}\naudio_exclude={}\nupnp={}\n\
             theme={}\nui_scale={}\nchat_ttl={}\nclip_clear_s={}\ntime_sync={}\nplugins={}\nlog_level={}\nlog_max={}\n",
            self.peer.trim(),
            self.key.trim(),
            self.port,
            b(self.share),
            b(self.view),
            self.fps,
            self.bitrate_mbit,
            self.max_width,
            self.monitor.trim(),
            self.region.trim(),
            self.encoder.trim(),
            self.codec,
            b(self.test_source),
            self.latency_ms,
            b(self.audio),
            self.audio_from,
            b(self.audio_isolate),
            self.audio_exclude,
            b(self.upnp),
            self.theme,
            self.ui_scale,
            self.chat_ttl,
            self.clip_clear_s,
            b(self.time_sync),
            self.plugins,
            self.log_level,
            self.log_max
        )
    }

    /// Atomic write (temp file + rename), owner-only permissions on Unix. On Windows the file
    /// lives in the user's own %APPDATA%, which only that user (and admins) can read.
    pub fn save(&self) -> io::Result<PathBuf> {
        let path = config_path().ok_or_else(|| io::Error::other("no config directory (HOME/APPDATA unset)"))?;
        let dir = path.parent().expect("config path has a parent");
        fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(".settings-{}.tmp", std::process::id()));
        {
            let mut o = fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o.open(&tmp)?;
            f.write_all(self.to_text().as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })?;
        Ok(path)
    }
}

/// Checks a shared key. Returns the cleaned key.
pub fn check_key(key: &str) -> Result<String, String> {
    let k = key.trim();
    let n = k.chars().count();
    if n == 0 {
        return Err("no shared key set: run `archcast key new` (or `archcast key set`), \
                    or use the GUI"
            .into());
    }
    if !(KEY_MIN..=KEY_MAX).contains(&n) {
        return Err(format!("the shared key must be {KEY_MIN} to {KEY_MAX} characters (it has {n})"));
    }
    if k.chars().any(|c| c.is_control()) {
        return Err("the shared key contains control characters".into());
    }
    Ok(k.to_string())
}

/// No look-alike characters (0/O, 1/l/I), so it can be read out loud or retyped.
const KEY_CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const NEW_KEY_LEN: usize = 32; // 32 * log2(56) ~ 185 bits

/// New random key from the OS CSPRNG, unbiased (rejection sampling).
pub fn new_key() -> io::Result<String> {
    let limit = 256 - (256 % KEY_CHARS.len()); // largest multiple of 56 <= 256
    let mut out = String::with_capacity(NEW_KEY_LEN);
    let mut buf = [0u8; 64];
    while out.len() < NEW_KEY_LEN {
        getrandom::fill(&mut buf).map_err(|e| io::Error::other(format!("OS random generator: {e}")))?;
        for &b in &buf {
            if (b as usize) < limit && out.len() < NEW_KEY_LEN {
                out.push(KEY_CHARS[b as usize % KEY_CHARS.len()] as char);
            }
        }
    }
    Ok(out)
}

pub fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key length");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Short, non-secret check value: both PCs show the same one when their keys match.
pub fn fingerprint(key: &str) -> String {
    let h = hex(&hmac(key.trim().as_bytes(), &[b"archcast/v2/fingerprint"])[..4]);
    format!("{}-{}", &h[..4], &h[4..])
}

/// SRT passphrase derived from the shared key. Only this derived value is ever passed to
/// ffmpeg/ffplay (visible in the process list); the shared key itself never is.
pub fn srt_passphrase(key: &str) -> String {
    hex(&hmac(key.trim().as_bytes(), &[b"archcast/v2/srt"])[..20])
}

/// Key for authenticating link packets.
pub fn link_key(key: &str) -> [u8; 32] {
    hmac(key.trim().as_bytes(), &[b"archcast/v2/link"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keys_are_valid_and_differ() {
        let a = new_key().unwrap();
        let b = new_key().unwrap();
        assert_eq!(a.len(), NEW_KEY_LEN);
        assert!(a.bytes().all(|c| KEY_CHARS.contains(&c)));
        assert_ne!(a, b);
        assert_eq!(check_key(&a).unwrap(), a);
    }

    #[test]
    fn key_checks() {
        assert!(check_key("").is_err());
        assert!(check_key("short").is_err());
        assert!(check_key(&"x".repeat(65)).is_err());
        assert_eq!(check_key("  ten-chars!  ").unwrap(), "ten-chars!");
    }

    #[test]
    fn derived_values_are_normalized_and_independent() {
        let key = new_key().unwrap();
        let padded_key = format!(" {key}\n");
        let other_key = new_key().unwrap();

        assert_eq!(fingerprint(&key), fingerprint(&padded_key));
        assert_ne!(link_key(&key), link_key(&other_key));

        let passphrase = srt_passphrase(&key);
        assert_eq!(passphrase.len(), 40);
        assert!(!passphrase.contains(key.as_str()));
        assert_ne!(&hex(&link_key(&key))[..40], passphrase.as_str());
    }

    #[test]
    fn settings_roundtrip_and_old_names() {
        let s = Settings {
            peer: "203.0.113.7".into(),
            key: "some-shared-key".into(),
            share: false,
            encoder: "nvenc".into(),
            audio: false,
            upnp: true,
            audio_isolate: false,
            audio_exclude: "discord|mumble".into(),
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&s.to_text()), s);
        assert!(Settings::parse("fps=30\n").audio, "sound is on unless turned off");
        let old = Settings::parse("base_port=7100\noutput=DP-2\nrole=B\nlatency_ms=300\n");
        assert_eq!((old.port, old.monitor.as_str(), old.latency_ms), (7100, "DP-2", 0));
        let custom = Settings::parse("settings_version=2\nlatency_ms=300\n");
        assert_eq!(custom.latency_ms, 300);
        let tiny = Settings::parse("settings_version=2\nlatency_ms=80\n");
        assert_eq!(tiny.latency_ms, 0, "too small for videos: back to automatic");
        let fresh = Settings::parse("fps=30\n");
        assert!(fresh.audio_isolate && fresh.audio_exclude.contains("discord"), "voice chat kept out by default");
        let off = Settings::parse("audio_isolate=0\naudio_exclude=Discord.exe| zoom\n");
        assert_eq!((off.audio_isolate, off.audio_exclude.as_str()), (false, "discord|zoom"));
    }
}
