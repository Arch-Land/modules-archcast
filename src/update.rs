//! `archcast update`: in-place update from the project's GitHub Releases, security first.
//!
//! 1. Download `SHA256SUMS.txt` and `SHA256SUMS.txt.sig` of the latest release (HTTPS only,
//!    with the OS's own curl and certificate store).
//! 2. Verify the Ed25519 signature with the public key built into this program
//!    (`packaging/release-signing.pub`). Only the release workflow holds the private key, as a
//!    GitHub Actions secret. No valid signature: nothing else happens.
//! 3. Refuse anything that is not NEWER than this version (no downgrade/replay of old releases).
//! 4. Download the one file this installation needs and check its SHA-256 against the signed list.
//! 5. Install it the way this copy was installed:
//!    - Windows MSI install: run the new MSI (Windows asks for admin once, for the installer
//!      only; it upgrades in place, settings are kept).
//!    - Windows portable exe: replace the exe next to itself (no admin).
//!    - Arch package: `sudo pacman -U` (pacman stays in charge of the files).

use crate::proc::event;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const RELEASES: &str = "https://github.com/Arch-Land/modules-archcast/releases";
/// Base64 of the raw 32-byte Ed25519 public key; empty = updates disabled in this build.
pub(crate) const PUBKEY_B64: &str = include_str!("../packaging/release-signing.pub");
const MAX_SUMS: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Kind {
    WindowsMsi,
    WindowsPortable,
    Pacman,
}

impl Kind {
    fn asset_suffix(self) -> &'static str {
        match self {
            Kind::WindowsMsi => "-x64.msi",
            Kind::WindowsPortable => "-portable.exe",
            Kind::Pacman => "-x86_64.pkg.tar.zst",
        }
    }
}

/// How this copy of archcast was installed.
pub fn detect_kind() -> Result<Kind, String> {
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    if cfg!(windows) {
        if cfg!(feature = "bundle-ffmpeg") {
            return Ok(Kind::WindowsPortable);
        }
        if crate::proc::ffmpeg_shipped() {
            return Ok(Kind::WindowsMsi);
        }
        return Err("this archcast.exe was not installed from a release (no MSI, not the portable exe): \
                    download the new version from the Releases page".into());
    }
    if exe == Path::new("/usr/bin/archcast") {
        return Ok(Kind::Pacman);
    }
    Err(format!(
        "this archcast ({}) is not the Arch package: update your clone (git pull) and rebuild, \
         or install the package from the Releases page",
        exe.display()
    ))
}

// ---------------------------------------------------------------------------------------------
// Signed manifest
// ---------------------------------------------------------------------------------------------

fn b64decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.trim().bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

pub(crate) fn pubkey(b64: &str) -> Result<VerifyingKey, String> {
    if b64.trim().is_empty() {
        return Err("this build has no release signing key, so it cannot update itself safely; \
                    install the new version from the Releases page"
            .into());
    }
    let raw: [u8; 32] = b64decode(b64)
        .and_then(|v| v.try_into().ok())
        .ok_or("invalid built-in release key")?;
    VerifyingKey::from_bytes(&raw).map_err(|_| "invalid built-in release key".into())
}

pub(crate) fn verify(key: &VerifyingKey, msg: &[u8], sig: &[u8]) -> Result<(), String> {
    let sig: [u8; 64] = sig.try_into().map_err(|_| "release signature has the wrong size")?;
    key.verify_strict(msg, &Signature::from_bytes(&sig))
        .map_err(|_| "release signature is NOT valid: refusing to update".to_string())
}

#[derive(Debug, PartialEq)]
pub struct Manifest {
    pub version: (u64, u64, u64),
    pub files: Vec<([u8; 32], String)>,
}

pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut p = v.trim().trim_start_matches('v').split('.');
    let r = (p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.parse().ok()?);
    p.next().is_none().then_some(r)
}

fn show((a, b, c): (u64, u64, u64)) -> String {
    format!("{a}.{b}.{c}")
}

/// `SHA256SUMS.txt`: "<64 hex>  archcast-<version>-<rest>" lines, one version for all files.
pub fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let mut files = Vec::new();
    let mut version = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (hash, name) = line.split_once("  ").ok_or("malformed checksum list")?;
        let name = name.trim().trim_start_matches('*');
        if hash.len() != 64 || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err("malformed checksum list".into());
        }
        let mut h = [0u8; 32];
        for (i, b) in h.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).map_err(|_| "malformed checksum list")?;
        }
        let v = name
            .strip_prefix("archcast-")
            .and_then(|r| r.split('-').next())
            .and_then(parse_version)
            .ok_or("unexpected file name in the checksum list")?;
        if version.is_some_and(|x| x != v) {
            return Err("checksum list mixes versions".into());
        }
        version = Some(v);
        files.push((h, name.to_string()));
    }
    Ok(Manifest { version: version.ok_or("empty checksum list")?, files })
}

// ---------------------------------------------------------------------------------------------
// Download
// ---------------------------------------------------------------------------------------------

pub(crate) fn curl() -> PathBuf {
    if cfg!(windows) {
        // Full path: never a curl.exe planted in the current folder or on PATH.
        env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("curl.exe"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\curl.exe"))
    } else {
        PathBuf::from("/usr/bin/curl")
    }
}

/// Where release files come from: GitHub, or a local folder (`--from DIR`, same checks).
pub(crate) enum Source {
    Web,
    Dir(PathBuf),
}

impl Source {
    pub(crate) fn fetch(&self, path: &str, to: &Path, max_bytes: u64) -> Result<(), String> {
        match self {
            Source::Dir(d) => {
                let name = path.rsplit('/').next().unwrap_or(path);
                let from = d.join(name);
                if fs::metadata(&from).map_err(|e| format!("{}: {e}", from.display()))?.len() > max_bytes {
                    return Err(format!("{name} is too large"));
                }
                fs::copy(&from, to).map(|_| ()).map_err(|e| format!("{}: {e}", from.display()))
            }
            Source::Web => {
                let url = format!("{RELEASES}/{path}");
                let st = crate::proc::hidden_cmd(curl())
                    .args(["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--proto-redir", "=https",
                           "--tlsv1.2", "--retry", "2", "--connect-timeout", "20", "--max-time", "900"])
                    .arg("--max-filesize")
                    .arg(max_bytes.to_string())
                    .arg("--output")
                    .arg(to)
                    .arg(&url)
                    .stdin(Stdio::null())
                    .status()
                    .map_err(|e| format!("cannot run curl ({}): {e}", curl().display()))?;
                if !st.success() {
                    return Err(format!("download failed: {url} ({st})"));
                }
                Ok(())
            }
        }
    }
}

/// Fresh private folder for this update's files (only this user can read/write it).
fn work_dir() -> Result<PathBuf, String> {
    let base = if cfg!(windows) {
        PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA not set")?).join("archcast").join("updates")
    } else if let Some(x) = env::var_os("XDG_CACHE_HOME").filter(|x| !x.is_empty()) {
        PathBuf::from(x).join("archcast").join("updates")
    } else {
        PathBuf::from(env::var_os("HOME").ok_or("HOME not set")?).join(".cache").join("archcast").join("updates")
    };
    let _ = fs::remove_dir_all(&base); // leftovers of earlier updates
    fs::create_dir_all(base.parent().expect("has parent")).map_err(|e| e.to_string())?;
    let mut b = fs::DirBuilder::new();
    b.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(&base).map_err(|e| format!("{}: {e}", base.display()))?;
    Ok(base)
}

pub(crate) fn sha256_file(p: &Path) -> io::Result<[u8; 32]> {
    let mut f = fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

// ---------------------------------------------------------------------------------------------
// The command
// ---------------------------------------------------------------------------------------------

pub struct UpdateOpts {
    pub check_only: bool,
    pub from: Option<PathBuf>,
}

pub fn run(o: UpdateOpts) -> Result<(), String> {
    let r = run_inner(o);
    if let Err(e) = &r {
        event("update", &format!("error {e}"));
    }
    r
}

fn run_inner(o: UpdateOpts) -> Result<(), String> {
    let current = parse_version(env!("CARGO_PKG_VERSION")).expect("valid crate version");
    let key = pubkey(PUBKEY_B64)?;
    let src = match o.from {
        Some(d) => Source::Dir(d),
        None => Source::Web,
    };
    let dir = work_dir()?;
    eprintln!("[update] this is archcast {}; checking for a newer release...", show(current));

    let (sums, sig) = (dir.join("SHA256SUMS.txt"), dir.join("SHA256SUMS.txt.sig"));
    src.fetch("latest/download/SHA256SUMS.txt", &sums, MAX_SUMS)?;
    src.fetch("latest/download/SHA256SUMS.txt.sig", &sig, 1024)?;
    let text = fs::read(&sums).map_err(|e| e.to_string())?;
    verify(&key, &text, &fs::read(&sig).map_err(|e| e.to_string())?)?;
    let m = parse_manifest(std::str::from_utf8(&text).map_err(|_| "checksum list is not text")?)?;
    eprintln!("[update] release {} is signed with the archcast release key", show(m.version));

    if m.version <= current {
        eprintln!("[update] archcast is up to date");
        event("update", "uptodate");
        let _ = fs::remove_dir_all(&dir);
        return Ok(());
    }
    event("update", &format!("available {}", show(m.version)));
    if o.check_only {
        eprintln!("[update] version {} is available: run `archcast update` to install it", show(m.version));
        let _ = fs::remove_dir_all(&dir);
        return Ok(());
    }

    let kind = detect_kind()?;
    let (hash, name) = m
        .files
        .iter()
        .find(|(_, n)| n.ends_with(kind.asset_suffix()))
        .ok_or("the release has no file for this kind of installation")?
        .clone();
    eprintln!("[update] downloading {name}...");
    let file = dir.join(&name);
    src.fetch(&format!("download/v{}/{name}", show(m.version)), &file, 1 << 30)?;
    if sha256_file(&file).map_err(|e| e.to_string())? != hash {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("{name} does not match the signed checksum: refusing to install it"));
    }
    eprintln!("[update] {name}: checksum matches the signed list");
    install(kind, &file, &hash, m.version)
}

fn install(kind: Kind, file: &Path, hash: &[u8; 32], version: (u64, u64, u64)) -> Result<(), String> {
    match kind {
        Kind::WindowsMsi => {
            let msiexec = env::var_os("SystemRoot")
                .map(|r| PathBuf::from(r).join("System32").join("msiexec.exe"))
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\msiexec.exe"));
            // msiexec asks Windows for admin rights itself (UAC prompt), for the installer only.
            Command::new(msiexec)
                .arg("/i")
                .arg(file)
                .args(["/passive", "/norestart"])
                .spawn()
                .map_err(|e| format!("cannot start the installer: {e}"))?;
            eprintln!(
                "[update] the installer for {} is starting: allow it when Windows asks. \
                 archcast closes now; start it again when the installer has finished.",
                show(version)
            );
            event("update", "installer");
            Ok(())
        }
        Kind::WindowsPortable => {
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let dir = exe.parent().ok_or("no exe folder")?;
            let tmp = dir.join(".archcast-update.tmp");
            let old = exe.with_extension("old");
            fs::copy(file, &tmp).map_err(|e| format!("cannot write next to {}: {e}", exe.display()))?;
            // check again where it will run from
            if sha256_file(&tmp).map_err(|e| e.to_string())? != *hash {
                let _ = fs::remove_file(&tmp);
                return Err("copied file does not match the signed checksum".into());
            }
            let _ = fs::remove_file(&old);
            fs::rename(&exe, &old).map_err(|e| format!("cannot move the running exe aside: {e}"))?;
            if let Err(e) = fs::rename(&tmp, &exe) {
                let _ = fs::rename(&old, &exe); // put the working version back
                return Err(format!("cannot put the new exe in place: {e}"));
            }
            eprintln!("[update] updated to {}: close archcast and start it again", show(version));
            event("update", "done");
            Ok(())
        }
        Kind::Pacman => {
            let cmd = format!("sudo pacman -U {}", file.display());
            if !io::stdin().is_terminal() {
                eprintln!("[update] verified package downloaded. Install it from a terminal:\n  {cmd}");
                event("update", "manual");
                return Ok(());
            }
            eprintln!("[update] installing with: {cmd}");
            let st = Command::new("sudo").args(["pacman", "-U"]).arg(file).status().map_err(|e| e.to_string())?;
            if !st.success() {
                return Err(format!(
                    "pacman failed ({st}). If it says 'missing required signature', sign it first: \
                     gpg --detach-sign --local-user YOUR_KEY {} (see README)",
                    file.display()
                ));
            }
            event("update", "done");
            Ok(())
        }
    }
}

/// Portable exe: remove the previous version left by an update (best effort, at start).
pub fn cleanup_after_update() {
    if let Ok(exe) = env::current_exe() {
        let _ = fs::remove_file(exe.with_extension("old"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn b64(raw: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in raw.chunks(3) {
            let n = c.iter().enumerate().fold(0u32, |a, (i, b)| a | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                s.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
            }
        }
        s
    }

    const SUMS: &str = "\
0000000000000000000000000000000000000000000000000000000000000001  archcast-0.3.0-x64.msi
0000000000000000000000000000000000000000000000000000000000000002  archcast-0.3.0-portable.exe
0000000000000000000000000000000000000000000000000000000000000003  archcast-0.3.0-1-x86_64.pkg.tar.zst
";

    #[test]
    fn signature_checks() {
        let sk = SigningKey::from_bytes(&[42u8; 32]);
        let key = pubkey(&b64(sk.verifying_key().as_bytes())).unwrap();
        let sig = sk.sign(SUMS.as_bytes()).to_bytes();
        assert!(verify(&key, SUMS.as_bytes(), &sig).is_ok());
        let mut tampered = SUMS.as_bytes().to_vec();
        tampered[5] = b'9';
        assert!(verify(&key, &tampered, &sig).is_err());
        let other = SigningKey::from_bytes(&[7u8; 32]).sign(SUMS.as_bytes()).to_bytes();
        assert!(verify(&key, SUMS.as_bytes(), &other).is_err());
        assert!(verify(&key, SUMS.as_bytes(), &sig[..63]).is_err());
        assert!(pubkey("").is_err());
    }

    #[test]
    fn manifest_parsing() {
        let m = parse_manifest(SUMS).unwrap();
        assert_eq!(m.version, (0, 3, 0));
        assert_eq!(m.files.len(), 3);
        assert_eq!(m.files[1].0[31], 2);
        assert!(m.files.iter().any(|(_, n)| n.ends_with(Kind::Pacman.asset_suffix())));
        let mixed = SUMS.replace("archcast-0.3.0-portable", "archcast-0.2.9-portable");
        assert!(parse_manifest(&mixed).is_err());
        let evil = SUMS.replace("archcast-0.3.0-x64.msi", "../archcast-0.3.0-x64.msi");
        assert!(parse_manifest(&evil).is_err());
        assert!(parse_manifest("").is_err());
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.2.10"), Some((0, 2, 10)));
        assert!(parse_version("0.2.10").unwrap() > parse_version("0.2.9").unwrap());
        assert_eq!(parse_version("0.2"), None);
        assert_eq!(parse_version("0.2.1.4"), None);
    }

    #[test]
    fn built_in_key_is_valid_or_absent() {
        if !PUBKEY_B64.trim().is_empty() {
            pubkey(PUBKEY_B64).expect("packaging/release-signing.pub must hold a valid key");
        }
    }
}
