//! Opt-in plugins, signed with the archcast release key.
//!
//! A plugin is a small text file, not code: it switches on features that are built into archcast
//! but off by default (for example "gamemode"). So a plugin can never run anything of its own.
//!
//! * Plugins are published as release files `archcast-VERSION-plugin-NAME.txt`, listed in the
//!   release's `SHA256SUMS.txt`, whose Ed25519 signature is checked with the key built into this
//!   program, exactly like `archcast update`.
//! * Installing copies the plugin, the signed list and its signature into the user's own config
//!   folder (no admin). Every start checks the signature and checksum again: a plugin file that
//!   was changed on disk is ignored.
//! * Installed is not enabled: each plugin is off until you turn it on.

use crate::update::{self, Source};
use std::fs;
use std::path::{Path, PathBuf};

/// Features a plugin may switch on. Anything else in a plugin file is ignored.
pub const FEATURES: &[&str] = &["gamemode", "tailscale"];
const MAX_PLUGIN: u64 = 16 * 1024;
const MAX_SUMS: u64 = 64 * 1024;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plugin {
    pub name: String,
    pub title: String,
    pub about: String,
    pub features: Vec<String>,
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 32 && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn parse(text: &str) -> Result<Plugin, String> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("archcast-plugin 1") {
        return Err("not an archcast plugin (or a newer format: update archcast)".into());
    }
    let mut p = Plugin::default();
    for l in lines {
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim().chars().filter(|c| !c.is_control()).take(400).collect::<String>();
        match k.trim() {
            "name" => p.name = v,
            "title" => p.title = v,
            "about" => p.about = v,
            "features" => {
                p.features = v
                    .split(',')
                    .map(|f| f.trim().to_string())
                    .filter(|f| FEATURES.contains(&f.as_str()))
                    .collect()
            }
            _ => {}
        }
    }
    if !valid_name(&p.name) {
        return Err("plugin has no valid name".into());
    }
    if p.title.is_empty() {
        p.title = p.name.clone();
    }
    Ok(p)
}

/// The plugin's name from a release file name `archcast-VERSION-plugin-NAME.txt`.
pub fn name_of_file(file: &str) -> Option<&str> {
    let rest = file.strip_prefix("archcast-")?;
    let (_, rest) = rest.split_once("-plugin-")?;
    let n = rest.strip_suffix(".txt")?;
    valid_name(n).then_some(n)
}

pub fn dir() -> Option<PathBuf> {
    Some(crate::config::config_path()?.parent()?.join("plugins"))
}

/// Checks a plugin against a signed checksum list. `sums`/`sig` are the release's files.
fn check(file: &str, body: &[u8], sums: &[u8], sig: &[u8], key: &str) -> Result<Plugin, String> {
    let key = update::pubkey(key)?;
    update::verify(&key, sums, sig).map_err(|_| "the plugin's signature is NOT valid: ignoring it".to_string())?;
    let m = update::parse_manifest(std::str::from_utf8(sums).map_err(|_| "checksum list is not text")?)?;
    let (hash, _) = m.files.iter().find(|(_, n)| n == file).ok_or("the plugin is not in the signed list")?;
    let got: [u8; 32] = sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(body)).into();
    if &got != hash {
        return Err("the plugin does not match its signed checksum: ignoring it".into());
    }
    let p = parse(std::str::from_utf8(body).map_err(|_| "plugin is not text")?)?;
    if Some(p.name.as_str()) != name_of_file(file) {
        return Err("the plugin's name does not match its file".into());
    }
    Ok(p)
}

fn read_installed(d: &Path) -> Result<Plugin, String> {
    let file = fs::read_to_string(d.join("file")).map_err(|_| "incomplete plugin folder")?;
    let rd = |n: &str| fs::read(d.join(n)).map_err(|e| format!("{n}: {e}"));
    check(file.trim(), &rd("plugin.txt")?, &rd("SHA256SUMS.txt")?, &rd("SHA256SUMS.txt.sig")?, update::PUBKEY_B64)
}

/// Installed plugins that pass the signature check (and the problems of the others).
pub fn installed() -> Vec<Result<Plugin, (String, String)>> {
    let Some(base) = dir() else { return Vec::new() };
    let Ok(rd) = fs::read_dir(&base) else { return Vec::new() };
    let mut v: Vec<_> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            read_installed(&e.path()).and_then(|p| if p.name == n { Ok(p) } else { Err("renamed folder".into()) }).map_err(|err| (n, err))
        })
        .collect();
    v.sort_by_key(|r| match r {
        Ok(p) => p.name.clone(),
        Err((n, _)) => n.clone(),
    });
    v
}

/// Features switched on by the enabled plugins (`enabled`: names, `|`-separated).
pub fn features(enabled: &str) -> Vec<String> {
    let on: Vec<&str> = enabled.split(['|', ',']).map(str::trim).collect();
    let mut f = Vec::new();
    for p in installed().into_iter().flatten() {
        if on.contains(&p.name.as_str()) {
            f.extend(p.features);
        }
    }
    f.sort();
    f.dedup();
    f
}

pub fn has(enabled: &str, feature: &str) -> bool {
    !enabled.trim().is_empty() && features(enabled).iter().any(|f| f == feature)
}

fn fetch_signed(src: &Source, tmp: &Path) -> Result<(Vec<u8>, Vec<u8>, update::Manifest), String> {
    let (s, g) = (tmp.join("SHA256SUMS.txt"), tmp.join("SHA256SUMS.txt.sig"));
    src.fetch("latest/download/SHA256SUMS.txt", &s, MAX_SUMS)?;
    src.fetch("latest/download/SHA256SUMS.txt.sig", &g, 1024)?;
    let (sums, sig) = (fs::read(&s).map_err(|e| e.to_string())?, fs::read(&g).map_err(|e| e.to_string())?);
    update::verify(&update::pubkey(update::PUBKEY_B64)?, &sums, &sig)?;
    let m = update::parse_manifest(std::str::from_utf8(&sums).map_err(|_| "checksum list is not text")?)?;
    Ok((sums, sig, m))
}

fn private_dir(p: &Path) -> Result<(), String> {
    fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn scratch() -> Result<PathBuf, String> {
    let d = dir().ok_or("no config folder")?.join(format!(".download-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    private_dir(&d)?;
    Ok(d)
}

/// Plugins offered by the latest signed release.
pub fn available(from: Option<PathBuf>) -> Result<Vec<String>, String> {
    let src = from.map(Source::Dir).unwrap_or(Source::Web);
    let tmp = scratch()?;
    let r = fetch_signed(&src, &tmp);
    let _ = fs::remove_dir_all(&tmp);
    let (_, _, m) = r?;
    Ok(m.files.iter().filter_map(|(_, n)| name_of_file(n).map(String::from)).collect())
}

/// Downloads, verifies and installs (or updates) one plugin. It stays off until enabled.
pub fn install(name: &str, from: Option<PathBuf>) -> Result<Plugin, String> {
    if !valid_name(name) {
        return Err(format!("invalid plugin name: {name}"));
    }
    let src = from.map(Source::Dir).unwrap_or(Source::Web);
    let tmp = scratch()?;
    let r = (|| {
        let (sums, sig, m) = fetch_signed(&src, &tmp)?;
        let file = m
            .files
            .iter()
            .map(|(_, n)| n.clone())
            .find(|n| name_of_file(n) == Some(name))
            .ok_or(format!("the latest release has no plugin \"{name}\""))?;
        let path = tmp.join("plugin.txt");
        src.fetch(&format!("latest/download/{file}"), &path, MAX_PLUGIN)?;
        let body = fs::read(&path).map_err(|e| e.to_string())?;
        let p = check(&file, &body, &sums, &sig, update::PUBKEY_B64)?;
        fs::write(tmp.join("SHA256SUMS.txt"), &sums).map_err(|e| e.to_string())?;
        fs::write(tmp.join("SHA256SUMS.txt.sig"), &sig).map_err(|e| e.to_string())?;
        fs::write(tmp.join("file"), &file).map_err(|e| e.to_string())?;
        let dest = dir().ok_or("no config folder")?.join(name);
        let _ = fs::remove_dir_all(&dest);
        fs::rename(&tmp, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        Ok(p)
    })();
    let _ = fs::remove_dir_all(&tmp);
    r
}

pub fn remove(name: &str) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!("invalid plugin name: {name}"));
    }
    let d = dir().ok_or("no config folder")?.join(name);
    if !d.exists() {
        return Err(format!("plugin \"{name}\" is not installed"));
    }
    fs::remove_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))
}

/// `enabled` with `name` switched on or off.
pub fn toggle(enabled: &str, name: &str, on: bool) -> String {
    let mut v: Vec<String> = enabled.split(['|', ',']).map(|s| s.trim().to_string()).filter(|s| valid_name(s) && s != name).collect();
    if on {
        v.push(name.to_string());
    }
    v.sort();
    v.join("|")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn b64(b: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut o = String::new();
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                o.push(if i <= c.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
            }
        }
        o
    }

    #[test]
    fn parses_and_filters_features() {
        let p = parse("archcast-plugin 1\nname=gamemode\nfeatures=gamemode, rm-rf, tailscale\n").unwrap();
        assert_eq!(p.features, ["gamemode", "tailscale"]);
        assert_eq!(p.title, "gamemode");
        assert!(parse("name=x\n").is_err());
        assert!(parse("archcast-plugin 1\nname=../x\n").is_err());
        assert_eq!(name_of_file("archcast-0.5.0-plugin-gamemode.txt"), Some("gamemode"));
        assert_eq!(name_of_file("archcast-0.5.0-portable.exe"), None);
        assert_eq!(toggle("a|b", "c", true), "a|b|c");
        assert_eq!(toggle("a|b|c", "b", false), "a|c");
    }

    #[test]
    fn signature_and_checksum_are_enforced() {
        let sk = SigningKey::from_bytes(&std::array::from_fn(|_| getrandom::u32().unwrap() as u8));
        let key = b64(sk.verifying_key().as_bytes());
        let body = b"archcast-plugin 1\nname=gamemode\nfeatures=gamemode\n";
        let file = "archcast-0.5.0-plugin-gamemode.txt";
        let hash: String = <sha2::Sha256 as sha2::Digest>::digest(body).iter().map(|b| format!("{b:02x}")).collect();
        let sums = format!("{hash}  {file}\n");
        let sig = sk.sign(sums.as_bytes()).to_bytes();
        assert_eq!(check(file, body, sums.as_bytes(), &sig, &key).unwrap().features, ["gamemode"]);
        // changed plugin
        assert!(check(file, b"archcast-plugin 1\nname=gamemode\nfeatures=tailscale\n", sums.as_bytes(), &sig, &key).is_err());
        // changed list
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(check(file, body, sums.as_bytes(), &bad, &key).is_err());
        // renamed file
        assert!(check("archcast-0.5.0-plugin-other.txt", body, sums.as_bytes(), &sig, &key).is_err());
    }
}
