//! Tailscale: checks and guided setup, so two PCs behind strict NATs can still reach each other.
//!
//! archcast's own end-to-end encryption stays on inside Tailscale (WireGuard): Tailscale only
//! gives the friend a reachable address (100.x.y.z). Its coordination server learns which
//! devices are in your tailnet, not what you send.
//!
//! Setup with the least privilege:
//! * Arch Linux: installing the package and enabling the `tailscaled` service needs root once
//!   (asked through polkit, `pkexec`). It also makes you the Tailscale "operator", so logging in
//!   and everything after works without root.
//! * Windows 11: `winget` installs the signed Tailscale package (Windows asks for permission
//!   itself). Logging in needs no admin.

use crate::proc::{hidden_cmd, run_capture, which};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peer {
    pub name: String,
    pub ip: String,
    pub online: bool,
    pub os: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// The `tailscale` command exists.
    pub installed: bool,
    /// Running, NeedsLogin, NeedsMachineAuth, Stopped, NoState, Starting; "" = service not reachable.
    pub state: String,
    pub my_ips: Vec<String>,
    pub peers: Vec<Peer>,
    /// Login link while the service waits for one.
    pub auth_url: String,
    /// Why the status could not be read.
    pub problem: String,
}

impl Status {
    pub fn running(&self) -> bool {
        self.state == "Running"
    }

    pub fn summary(&self) -> String {
        if !self.installed {
            return "not installed".into();
        }
        match self.state.as_str() {
            "Running" => format!("connected as {}", self.my_ips.first().map(String::as_str).unwrap_or("?")),
            "NeedsLogin" => "installed, needs login".into(),
            "NeedsMachineAuth" => "waiting for the tailnet admin to approve this device".into(),
            "Stopped" => "installed, turned off".into(),
            "" => "installed, but the Tailscale service is not running".into(),
            s => s.to_lowercase(),
        }
    }
}

/// Path of the tailscale command.
pub fn command() -> Option<String> {
    if let Some(p) = which("tailscale") {
        return Some(p);
    }
    if cfg!(windows) {
        for base in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(d) = std::env::var_os(base) {
                let p = std::path::Path::new(&d).join("Tailscale").join("tailscale.exe");
                if p.is_file() {
                    return Some(p.display().to_string());
                }
            }
        }
    }
    None
}

pub fn status() -> Status {
    let Some(ts) = command() else { return Status::default() };
    let mut s = Status { installed: true, ..Status::default() };
    match run_capture(&ts, &["status".into(), "--json".into()], Duration::from_secs(6)) {
        Some((_, out)) => match parse(&out) {
            Some(p) => s = Status { installed: true, ..p },
            None => s.problem = first_line(&out),
        },
        None => s.problem = "tailscale did not answer".into(),
    }
    s
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(200).collect()
}

/// Parses `tailscale status --json`.
pub fn parse(json: &str) -> Option<Status> {
    let start = json.find('{')?;
    let v: serde_json::Value = serde_json::from_str(&json[start..]).ok()?;
    let ips = |x: &serde_json::Value| -> Vec<String> {
        x["TailscaleIPs"].as_array().map(|a| a.iter().filter_map(|i| i.as_str().map(String::from)).collect()).unwrap_or_default()
    };
    let mut peers: Vec<Peer> = v["Peer"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|p| {
                    let ip = ips(p).into_iter().find(|i| !i.contains(':'))?;
                    let name = p["DNSName"].as_str().and_then(|d| d.split('.').next()).filter(|n| !n.is_empty())
                        .or(p["HostName"].as_str())
                        .unwrap_or("?")
                        .to_string();
                    Some(Peer { name, ip, online: p["Online"].as_bool().unwrap_or(false), os: p["OS"].as_str().unwrap_or("").into() })
                })
                .collect()
        })
        .unwrap_or_default();
    peers.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
    Some(Status {
        installed: true,
        state: v["BackendState"].as_str().unwrap_or("").into(),
        my_ips: ips(&v["Self"]),
        peers,
        auth_url: v["AuthURL"].as_str().filter(|u| safe_login_url(u)).unwrap_or("").into(),
        problem: String::new(),
    })
}

/// Only Tailscale's own login pages are ever opened.
pub fn safe_login_url(u: &str) -> bool {
    u.starts_with("https://login.tailscale.com/")
        && u.chars().all(|c| c.is_ascii_alphanumeric() || "/:.-_?=&%".contains(c))
}

/// The steps the automatic setup runs, for showing before it starts.
pub fn setup_plan() -> Vec<String> {
    if cfg!(windows) {
        vec!["winget install --exact --id Tailscale.Tailscale (Windows asks for permission)".into(), "tailscale up (opens the login page)".into()]
    } else {
        let user = std::env::var("USER").unwrap_or_default();
        vec![
            "pkexec: pacman -S --needed --noconfirm tailscale".into(),
            "pkexec: systemctl enable --now tailscaled".into(),
            format!("pkexec: tailscale set --operator={user} (so you never need root for Tailscale again)"),
            "tailscale up (opens the login page, as you)".into(),
        ]
    }
}

fn valid_user(u: &str) -> bool {
    !u.is_empty() && u.len() <= 32 && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') && !u.starts_with('-')
}

/// Installs Tailscale and starts it. Blocks until done (run it off the UI thread).
pub fn install() -> Result<String, String> {
    if cfg!(windows) {
        let st = hidden_cmd("winget")
            .args(["install", "--exact", "--id", "Tailscale.Tailscale", "--silent", "--accept-source-agreements", "--accept-package-agreements"])
            .status()
            .map_err(|e| format!("winget is not available ({e}). Install Tailscale from https://tailscale.com/download/windows"))?;
        // winget returns non-zero when it is already installed; check for the result instead
        if command().is_some() {
            return Ok("Tailscale is installed".into());
        }
        return Err(format!("winget finished ({st}) but Tailscale was not found"));
    }
    let user = std::env::var("USER").unwrap_or_default();
    if !valid_user(&user) {
        return Err("cannot tell your user name (USER)".into());
    }
    if which("pkexec").is_none() {
        return Err("pkexec (polkit) is missing. In a terminal: sudo pacman -S --needed tailscale && \
                    sudo systemctl enable --now tailscaled && sudo tailscale set --operator=$USER"
            .into());
    }
    // one root prompt for the three steps; the user name was checked above
    let script = format!(
        "pacman -S --needed --noconfirm tailscale && systemctl enable --now tailscaled && \
         for i in 1 2 3 4 5 6 7 8 9 10; do tailscale status >/dev/null 2>&1 && break; sleep 1; done; \
         tailscale set --operator={user}"
    );
    let out = hidden_cmd("pkexec")
        .args(["/bin/sh", "-c", &script])
        .output()
        .map_err(|e| format!("pkexec: {e}"))?;
    if out.status.success() {
        Ok("Tailscale is installed and running".into())
    } else if out.status.code() == Some(126) || out.status.code() == Some(127) {
        Err("not authorized (the password prompt was cancelled, or no polkit agent is running: start hyprpolkitagent)".into())
    } else {
        Err(format!("setup failed: {}", first_line(&String::from_utf8_lossy(&out.stderr))))
    }
}

/// Starts the login: `tailscale up` runs in the background and the login page opens.
pub fn login() -> Result<String, String> {
    let ts = command().ok_or("Tailscale is not installed")?;
    let mut child = hidden_cmd(&ts)
        .args(["up", "--timeout=180s"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("tailscale: {e}"))?;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(500));
        if let Ok(Some(st)) = child.try_wait() {
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut e, &mut err);
            }
            return if st.success() {
                Ok("logged in".into())
            } else if err.contains("operator") || err.contains("access denied") {
                Err("Tailscale needs you as operator once: run the automatic setup again, or in a terminal: sudo tailscale set --operator=$USER".into())
            } else {
                Err(first_line(&err))
            };
        }
        let s = status();
        if !s.auth_url.is_empty() {
            open_url(&s.auth_url)?;
            return Ok("login page opened in your browser".into());
        }
        if s.running() {
            return Ok("logged in".into());
        }
    }
    Ok("waiting for the login (check your browser)".into())
}

fn open_url(u: &str) -> Result<(), String> {
    if !safe_login_url(u) {
        return Err("unexpected login address; not opened".into());
    }
    let r = if cfg!(windows) {
        hidden_cmd("rundll32").args(["url.dll,FileProtocolHandler", u]).spawn()
    } else {
        hidden_cmd("xdg-open").arg(u).spawn()
    };
    r.map(|_| ()).map_err(|e| format!("could not open the browser ({e}); open {u}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status() {
        let j = r#"{"BackendState":"Running","AuthURL":"","Self":{"TailscaleIPs":["100.64.0.1","fd7a::1"]},
          "Peer":{"k1":{"HostName":"desk","DNSName":"desk.tail1234.ts.net.","TailscaleIPs":["100.64.0.2","fd7a::2"],"Online":false,"OS":"windows"},
                  "k2":{"HostName":"pc","DNSName":"","TailscaleIPs":["100.64.0.3"],"Online":true,"OS":"linux"}}}"#;
        let s = parse(j).unwrap();
        assert!(s.running());
        assert_eq!(s.my_ips[0], "100.64.0.1");
        assert_eq!(s.peers.len(), 2);
        assert_eq!(s.peers[0], Peer { name: "pc".into(), ip: "100.64.0.3".into(), online: true, os: "linux".into() });
        assert_eq!(s.peers[1].name, "desk");
    }

    #[test]
    fn only_tailscale_login_pages() {
        assert!(safe_login_url("https://login.tailscale.com/a/1b2c3d"));
        assert!(!safe_login_url("https://evil.example/a"));
        assert!(!safe_login_url("https://login.tailscale.com/a/x\"; rm -rf ~"));
        assert!(!valid_user("-rf"));
        assert!(valid_user("skaarl_2"));
    }
}
