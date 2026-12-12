//! What to share: a monitor, a window, "the monitor under my cursor" or "the focused window".
//!
//! The choice is a short text (`settings.monitor`, `--monitor`, `--source`):
//!   ""/"auto"        Linux: the focused monitor; Windows: the primary monitor
//!   "monitor:NAME"   Linux: output name (DP-1); Windows: monitor number (0, 1, ...)
//!   "window:ID"      Linux: Hyprland window address (0x...); Windows: window handle (0x...)
//!   "follow-cursor"  whichever monitor the mouse is on (switches as it moves)
//!   "follow-focus"   whichever window has the focus (switches as you click around!)
//!   "none"           no picture: sound only (the friend sees a black picture)
//!   "workspace:ID"   Linux (Hyprland): a workspace, on whichever monitor shows it
//!   "app:NAME"       an application: its most recently used window (Linux: window class,
//!                    Windows: program file name, e.g. firefox.exe)
//!   "tab:APP:TITLE"  a browser tab: the browser window while that tab is the one shown (its
//!                    title starts with TITLE). Another tab in front pauses the sharing, so other
//!                    tabs are never sent. (Browsers don't let other programs see background tabs.)
//! A bare name ("DP-1", "1") is a monitor, as in older versions.
//!
//! [`resolve`] turns it into a concrete [`Target`] at the moment of use; the share loop calls it
//! again every half second for the "follow"/window choices and restarts the capture on a change.

use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Auto,
    Monitor(String),
    Window(String),
    FollowCursor,
    FollowFocus,
    /// No picture (sound only).
    Nothing,
    Workspace(String),
    App(String),
    Tab { app: String, title: String },
}

/// Mainstream browsers (Linux window classes and Windows program names, lowercase).
pub const BROWSERS: &[&str] = &[
    "firefox", "firefox-esr", "librewolf", "zen", "zen-browser", "floorp", "waterfox", "chromium", "google-chrome",
    "google-chrome-stable", "brave-browser", "microsoft-edge", "microsoft-edge-stable", "vivaldi-stable", "vivaldi",
    "opera", "thorium-browser", "firefox.exe", "chrome.exe", "msedge.exe", "brave.exe", "vivaldi.exe", "opera.exe",
    "librewolf.exe", "zen.exe", "floorp.exe", "chromium.exe",
];

pub fn is_browser(app: &str) -> bool {
    let a = app.to_ascii_lowercase();
    BROWSERS.contains(&a.as_str())
}

/// Browsers end window titles with their own name ("Page - Mozilla Firefox"); the tab is the rest.
pub fn tab_title(window_title: &str) -> &str {
    for sep in [" \u{2014} ", " - "] {
        if let Some((tab, _)) = window_title.rsplit_once(sep) {
            return tab.trim();
        }
    }
    window_title.trim()
}

/// Does this window show the tab? (Title match on the browser's tab part, exact first.)
pub fn shows_tab(window_title: &str, tab: &str) -> bool {
    let t = tab_title(window_title);
    !tab.is_empty() && (t == tab || t.starts_with(tab))
}

impl Source {
    pub fn parse(s: &str) -> Source {
        let s = s.trim();
        match s {
            "" | "auto" => Source::Auto,
            "follow-cursor" => Source::FollowCursor,
            "follow-focus" => Source::FollowFocus,
            "none" => Source::Nothing,
            _ => match s.split_once(':') {
                Some(("monitor", m)) => Source::Monitor(m.trim().into()),
                Some(("window", w)) => Source::Window(w.trim().into()),
                Some(("workspace", w)) => Source::Workspace(w.trim().into()),
                Some(("app", a)) => Source::App(a.trim().into()),
                Some(("tab", rest)) => {
                    let (app, title) = rest.split_once(':').unwrap_or((rest, ""));
                    Source::Tab { app: app.trim().into(), title: title.into() }
                }
                _ => Source::Monitor(s.into()),
            },
        }
    }

    /// Re-check this often while sharing (the target can move).
    pub fn is_dynamic(&self) -> bool {
        !matches!(self, Source::Auto | Source::Monitor(_) | Source::Nothing)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Source::Auto => write!(f, "auto"),
            Source::Monitor(m) => write!(f, "monitor:{m}"),
            Source::Window(w) => write!(f, "window:{w}"),
            Source::FollowCursor => write!(f, "follow-cursor"),
            Source::FollowFocus => write!(f, "follow-focus"),
            Source::Nothing => write!(f, "none"),
            Source::Workspace(w) => write!(f, "workspace:{w}"),
            Source::App(a) => write!(f, "app:{a}"),
            Source::Tab { app, title } => write!(f, "tab:{app}:{title}"),
        }
    }
}

/// A concrete thing to capture right now.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// Linux: a whole output by name. None = let wf-recorder pick (single monitor, no Hyprland).
    #[cfg_attr(windows, allow(dead_code))]
    Output(Option<String>),
    /// A rectangle in desktop coordinates (Linux: logical layout coords; Windows: virtual screen).
    Region { x: i32, y: i32, w: u32, h: u32 },
    /// Windows: the primary monitor (GPU Desktop Duplication when available).
    Primary,
    /// No picture: a black frame (sound only).
    Blank,
    /// Windows: one window (gdigrab follows it when it moves).
    #[cfg_attr(not(windows), allow(dead_code))]
    Window { hwnd: String, title: String },
}

impl Target {
    pub fn label(&self) -> String {
        match self {
            Target::Output(Some(n)) => format!("monitor {n}"),
            Target::Output(None) => "the screen".into(),
            Target::Region { x, y, w, h } => format!("area {w}x{h} at {x},{y}"),
            Target::Primary => "primary monitor".into(),
            Target::Blank => "no picture (sound only)".into(),
            Target::Window { title, .. } => format!("window \"{title}\""),
        }
    }
}

/// One entry for the picker.
#[derive(Clone, Debug)]
pub struct Choice {
    pub spec: String,
    pub label: String,
}

/// Everything that can be picked right now (monitors first, then windows).
pub fn list() -> Vec<Choice> {
    let mut v = vec![Choice { spec: "auto".into(), label: auto_label().into() }];
    v.extend(sys::monitors().into_iter().map(|m| Choice { spec: format!("monitor:{}", m.id), label: m.label }));
    v.push(Choice { spec: "follow-cursor".into(), label: "Follow my mouse (the monitor it is on)".into() });
    v.push(Choice {
        spec: "follow-focus".into(),
        label: "Follow the focused window (shares whatever you click on!)".into(),
    });
    v.push(Choice { spec: "none".into(), label: "No picture (sound only)".into() });
    v.extend(sys::workspaces().into_iter().map(|w| Choice { spec: format!("workspace:{}", w.id), label: w.label }));
    let wins = sys::windows();
    let mut apps: Vec<String> = Vec::new();
    for w in &wins {
        if !w.app.is_empty() && !apps.iter().any(|a| a.eq_ignore_ascii_case(&w.app)) {
            apps.push(w.app.clone());
        }
    }
    v.extend(apps.iter().map(|a| Choice {
        spec: format!("app:{a}"),
        label: format!("App: {a} (its most recently used window)"),
    }));
    for w in wins.iter().filter(|w| is_browser(&w.app)) {
        let tab = tab_title(&w.title);
        if !tab.is_empty() {
            v.push(Choice {
                spec: format!("tab:{}:{tab}", w.app),
                label: format!("Tab: {} ({}; pauses while another tab is in front)", short(tab), w.app),
            });
        }
    }
    v.extend(wins.into_iter().map(|w| Choice { spec: format!("window:{}", w.id), label: w.label }));
    v
}

fn short(t: &str) -> String {
    if t.chars().count() > 60 { format!("{}...", t.chars().take(57).collect::<String>()) } else { t.to_string() }
}

fn auto_label() -> &'static str {
    if cfg!(windows) { "Automatic (primary monitor)" } else { "Automatic (the focused monitor)" }
}

/// Human description of a choice, for the consent prompt.
pub fn describe(spec: &str) -> String {
    let src = Source::parse(spec);
    let wanted = src.to_string();
    list()
        .into_iter()
        .find(|c| c.spec == wanted)
        .map(|c| c.label)
        .unwrap_or_else(|| match src {
            Source::Window(w) => format!("window {w} (gone?)"),
            Source::Tab { title, app } => format!("the tab \"{title}\" in {app}"),
            Source::App(a) => format!("the app {a}"),
            Source::Workspace(w) => format!("workspace {w}"),
            Source::Monitor(m) => format!("monitor {m} (not connected?)"),
            other => other.to_string(),
        })
}

pub fn resolve(src: &Source) -> Result<Target, String> {
    match src {
        Source::Nothing => Ok(Target::Blank),
        s => sys::resolve(s),
    }
}

struct Item {
    id: String,
    label: String,
}

/// A window for the picker: id, its app (class / program name), title, label.
struct WinItem {
    id: String,
    app: String,
    title: String,
    label: String,
}

/// Rectangle helpers shared by both platforms.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl Rect {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && (px as i64) < self.x as i64 + self.w as i64 && (py as i64) < self.y as i64 + self.h as i64
    }
    /// Even sizes (encoders need them), at least 16x16.
    fn region(self) -> Option<Target> {
        let (w, h) = (self.w & !1, self.h & !1);
        (w >= 16 && h >= 16).then_some(Target::Region { x: self.x, y: self.y, w, h })
    }
}

// ---------------------------------------------------------------------------------------------
// Linux (Hyprland via hyprctl; other compositors: monitor names only, given by hand)
// ---------------------------------------------------------------------------------------------

#[cfg(not(windows))]
mod sys {
    use super::{Item, Rect, Source, Target, WinItem, short, shows_tab};
    use serde_json::Value;
    use std::time::Duration;

    fn hyprctl(what: &str) -> Option<Value> {
        let mut a = vec!["-j".to_string()];
        a.extend(what.split_whitespace().map(String::from));
        let (ok, out) = crate::proc::run_capture("hyprctl", &a, Duration::from_secs(3))?;
        if !ok {
            return None;
        }
        serde_json::from_str(&out).ok()
    }

    fn rect(v: &Value, at: &str, size: &str) -> Option<Rect> {
        let a = v.get(at)?;
        let s = v.get(size)?;
        Some(Rect { x: a.get(0)?.as_i64()? as i32, y: a.get(1)?.as_i64()? as i32, w: s.get(0)?.as_u64()? as u32, h: s.get(1)?.as_u64()? as u32 })
    }

    struct Mon {
        name: String,
        desc: String,
        rect: Rect,
        focused: bool,
        workspace: i64,
    }

    fn mons() -> Option<Vec<Mon>> {
        let v = hyprctl("monitors")?;
        Some(
            v.as_array()?
                .iter()
                .filter_map(|m| {
                    let scale = m.get("scale")?.as_f64().unwrap_or(1.0).max(0.1);
                    let (w, h) = (m.get("width")?.as_u64()? as f64, m.get("height")?.as_u64()? as f64);
                    let transform = m.get("transform").and_then(|t| t.as_i64()).unwrap_or(0);
                    let (w, h) = if transform % 2 == 1 { (h, w) } else { (w, h) };
                    Some(Mon {
                        name: m.get("name")?.as_str()?.to_string(),
                        desc: m.get("description").and_then(|d| d.as_str()).unwrap_or("").to_string(),
                        rect: Rect {
                            x: m.get("x")?.as_i64()? as i32,
                            y: m.get("y")?.as_i64()? as i32,
                            w: (w / scale).round() as u32,
                            h: (h / scale).round() as u32,
                        },
                        focused: m.get("focused").and_then(|f| f.as_bool()).unwrap_or(false),
                        workspace: m.get("activeWorkspace").and_then(|w| w.get("id")).and_then(|i| i.as_i64()).unwrap_or(i64::MIN),
                    })
                })
                .collect(),
        )
    }

    pub(super) fn monitors() -> Vec<Item> {
        mons()
            .unwrap_or_default()
            .into_iter()
            .map(|m| Item {
                label: format!(
                    "Monitor {} ({}x{}{}){}",
                    m.name,
                    m.rect.w,
                    m.rect.h,
                    if m.desc.is_empty() { String::new() } else { format!(", {}", m.desc) },
                    if m.focused { " - focused" } else { "" }
                ),
                id: m.name,
            })
            .collect()
    }

    struct Win {
        addr: String,
        class: String,
        title: String,
        rect: Rect,
        workspace: i64,
        /// 0 = focused now, 1 = before that, ... (-1 = never)
        focus_age: i64,
    }

    fn win(c: &Value) -> Option<Win> {
        if !c.get("mapped").and_then(|m| m.as_bool()).unwrap_or(true) || c.get("hidden").and_then(|m| m.as_bool()).unwrap_or(false) {
            return None;
        }
        Some(Win {
            addr: c.get("address")?.as_str()?.to_string(),
            class: c.get("class").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            title: c.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            rect: rect(c, "at", "size")?,
            workspace: c.get("workspace").and_then(|w| w.get("id")).and_then(|i| i.as_i64()).unwrap_or(i64::MIN),
            focus_age: c.get("focusHistoryID").and_then(|i| i.as_i64()).unwrap_or(-1),
        })
    }

    fn clients() -> Option<Vec<Win>> {
        Some(hyprctl("clients")?.as_array()?.iter().filter_map(win).collect())
    }

    pub(super) fn workspaces() -> Vec<Item> {
        let Some(v) = hyprctl("workspaces") else { return vec![] };
        let mut ws: Vec<(i64, String, String, i64)> = v
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|w| {
                        Some((
                            w.get("id")?.as_i64()?,
                            w.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                            w.get("monitor").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                            w.get("windows").and_then(|n| n.as_i64()).unwrap_or(0),
                        ))
                    })
                    .filter(|w| w.0 > 0) // special (scratchpad) workspaces are negative
                    .collect()
            })
            .unwrap_or_default();
        ws.sort();
        ws.into_iter()
            .map(|(id, name, mon, n)| Item {
                id: id.to_string(),
                label: format!(
                    "Workspace {}{} on {mon}, {n} window{} (shared while it is on screen)",
                    id,
                    if name.is_empty() || name == id.to_string() { String::new() } else { format!(" \"{name}\"") },
                    if n == 1 { "" } else { "s" }
                ),
            })
            .collect()
    }

    pub(super) fn windows() -> Vec<WinItem> {
        let mut v = clients().unwrap_or_default();
        v.sort_by_key(|w| if w.focus_age < 0 { i64::MAX } else { w.focus_age });
        v.into_iter()
            .filter(|w| w.rect.w > 0 && !w.title.is_empty())
            .map(|w| WinItem {
                label: format!("Window: {} - {} (workspace {})", short(&w.title), w.class, w.workspace),
                id: w.addr,
                app: w.class,
                title: w.title,
            })
            .collect()
    }

    /// The most recently used window among `pick` that is on screen.
    fn latest<'a>(wins: impl Iterator<Item = &'a Win>, visible: &[i64]) -> Option<&'a Win> {
        wins.filter(|w| visible.contains(&w.workspace)).min_by_key(|w| if w.focus_age < 0 { i64::MAX } else { w.focus_age })
    }

    fn window_target(w: &Win, visible: &[i64]) -> Result<Target, String> {
        if !visible.contains(&w.workspace) {
            return Err(format!(
                "the window \"{}\" is on workspace {}, which is not on screen: switch to that workspace to share it",
                short(&w.title),
                w.workspace
            ));
        }
        w.rect.region().ok_or_else(|| "that window is too small to share".into())
    }

    pub(super) fn resolve(src: &Source) -> Result<Target, String> {
        let monitors = mons();
        let visible: Vec<i64> = monitors.iter().flatten().map(|m| m.workspace).collect();
        match src {
            Source::Auto => Ok(Target::Output(
                monitors.as_ref().and_then(|ms| ms.iter().find(|m| m.focused).or(ms.first()).map(|m| m.name.clone())),
            )),
            Source::Monitor(name) => match &monitors {
                // Hyprland: check the name, so a typo is a clear message, not a failed capture
                Some(ms) if !ms.iter().any(|m| &m.name == name) => Err(format!(
                    "no monitor named '{name}'. Connected: {}",
                    ms.iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")
                )),
                _ => Ok(Target::Output(Some(name.clone()))),
            },
            Source::FollowCursor => {
                let ms = monitors.ok_or("following the mouse needs Hyprland (hyprctl)")?;
                let c = hyprctl("cursorpos").ok_or("hyprctl cursorpos failed")?;
                let (x, y) = (c.get("x").and_then(|v| v.as_i64()).unwrap_or(0) as i32, c.get("y").and_then(|v| v.as_i64()).unwrap_or(0) as i32);
                let m = ms.iter().find(|m| m.rect.contains(x, y)).or(ms.iter().find(|m| m.focused)).ok_or("no monitor")?;
                Ok(Target::Output(Some(m.name.clone())))
            }
            Source::FollowFocus => {
                let a = hyprctl("activewindow").ok_or("following the focused window needs Hyprland (hyprctl)")?;
                let w = win(&a).ok_or("no window has the focus")?;
                window_target(&w, &visible)
            }
            Source::Window(addr) => {
                let v = clients().ok_or("choosing a window needs Hyprland (hyprctl)")?;
                let w = v.iter().find(|w| &w.addr == addr).ok_or("that window was closed: pick another one")?;
                window_target(w, &visible)
            }
            Source::Nothing => Ok(Target::Blank),
            Source::Workspace(id) => {
                let ms = monitors.ok_or("choosing a workspace needs Hyprland (hyprctl)")?;
                let want: i64 = id.parse().map_err(|_| format!("workspace '{id}': use its number"))?;
                ms.iter()
                    .find(|m| m.workspace == want)
                    .map(|m| Target::Output(Some(m.name.clone())))
                    .ok_or_else(|| format!("workspace {want} is not on screen right now: sharing resumes when you switch to it"))
            }
            Source::App(class) => {
                let v = clients().ok_or("choosing an app needs Hyprland (hyprctl)")?;
                let mine = v.iter().filter(|w| w.class.eq_ignore_ascii_case(class));
                let w = latest(mine, &visible).ok_or_else(|| format!("no window of {class} is on screen right now: sharing resumes when one is"))?;
                window_target(w, &visible)
            }
            Source::Tab { app, title } => {
                let v = clients().ok_or("choosing a tab needs Hyprland (hyprctl)")?;
                let mine = v.iter().filter(|w| w.class.eq_ignore_ascii_case(app) && shows_tab(&w.title, title));
                let w = latest(mine, &visible).ok_or_else(|| {
                    format!("the tab \"{}\" is not in front in {app} right now: sharing paused until it is", short(title))
                })?;
                window_target(w, &visible)
            }
        }
    }

    /// Hyprland's permission system, if switched on, must allow wf-recorder to capture.
    pub fn permission_hint() -> Option<String> {
        let v = hyprctl("getoption ecosystem:enforce_permissions")?;
        let on = v.get("int").and_then(|i| i.as_i64()).unwrap_or(0) != 0;
        on.then(|| {
            let wf = crate::proc::which("wf-recorder").unwrap_or_else(|| "/usr/bin/wf-recorder".into());
            format!(
                "Hyprland's permission system is on: it asks whether wf-recorder may capture the screen \
                 (answer Allow). To stop being asked, add to hyprland.conf:  permission = {wf}, screencopy, allow"
            )
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Windows (Win32: monitors, top-level windows, cursor, foreground window)
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod sys {
    use super::{Item, Rect, Source, Target, WinItem, short, shows_tab};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT, TRUE};
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GWL_EXSTYLE, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
        IsIconic, IsWindow, IsWindowVisible, MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
    };

    struct Mon {
        rect: Rect,
        primary: bool,
    }

    unsafe extern "system" fn mon_cb(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data as *mut Vec<Mon>) };
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(h, &mut mi) } != 0 {
            let r = mi.rcMonitor;
            v.push(Mon {
                rect: Rect { x: r.left, y: r.top, w: (r.right - r.left).max(0) as u32, h: (r.bottom - r.top).max(0) as u32 },
                primary: mi.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        TRUE
    }

    fn mons() -> Vec<Mon> {
        let mut v: Vec<Mon> = Vec::new();
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(mon_cb), &mut v as *mut _ as LPARAM) };
        v
    }

    pub(super) fn monitors() -> Vec<Item> {
        mons()
            .iter()
            .enumerate()
            .map(|(i, m)| Item {
                id: i.to_string(),
                label: format!(
                    "Monitor {} ({}x{} at {},{}){}",
                    i + 1,
                    m.rect.w,
                    m.rect.h,
                    m.rect.x,
                    m.rect.y,
                    if m.primary { " - primary" } else { "" }
                ),
            })
            .collect()
    }

    fn title(h: HWND) -> String {
        let mut buf = [0u16; 512];
        let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn shareable(h: HWND) -> bool {
        if unsafe { IsWindowVisible(h) } == 0 || unsafe { IsIconic(h) } != 0 {
            return false;
        }
        let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
        if ex & WS_EX_TOOLWINDOW != 0 {
            return false;
        }
        let mut cloaked: u32 = 0;
        let r = unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut _, 4) };
        if r == 0 && cloaked != 0 {
            return false; // hidden UWP / other virtual desktop
        }
        !title(h).trim().is_empty()
    }

    unsafe extern "system" fn win_cb(h: HWND, data: LPARAM) -> BOOL {
        let v = unsafe { &mut *(data as *mut Vec<HWND>) };
        if shareable(h) {
            v.push(h);
        }
        TRUE
    }

    fn pid_of(h: HWND) -> u32 {
        let mut pid = 0u32;
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(h, &mut pid) };
        pid
    }

    /// Program file name of a window's process ("firefox.exe"), lowercase; "" if not readable.
    fn exe_of(h: HWND) -> String {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        let p = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid_of(h)) };
        if p.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) } != 0;
        unsafe { CloseHandle(p) };
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..n as usize]);
        path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase()
    }

    /// Shareable top-level windows, front to back (EnumWindows gives z-order), not archcast's.
    fn top_windows() -> Vec<HWND> {
        let mut v: Vec<HWND> = Vec::new();
        unsafe { EnumWindows(Some(win_cb), &mut v as *mut _ as LPARAM) };
        let me = std::process::id();
        v.into_iter().filter(|h| pid_of(*h) != me).collect()
    }

    pub(super) fn windows() -> Vec<WinItem> {
        top_windows()
            .into_iter()
            .map(|h| {
                let t = title(h);
                let app = exe_of(h);
                WinItem { id: format!("0x{:x}", h as usize), label: format!("Window: {} - {app}", short(&t)), app, title: t }
            })
            .collect()
    }

    pub(super) fn workspaces() -> Vec<Item> {
        Vec::new() // Windows virtual desktops can't be captured by other programs
    }

    fn window_target(h: HWND) -> Result<Target, String> {
        if unsafe { IsWindow(h) } == 0 {
            return Err("that window was closed: pick another one".into());
        }
        if unsafe { IsIconic(h) } != 0 {
            return Err("that window is minimized: restore it to share it".into());
        }
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetWindowRect(h, &mut r) };
        if r.right - r.left < 16 || r.bottom - r.top < 16 {
            return Err("that window is too small to share".into());
        }
        Ok(Target::Window { hwnd: format!("0x{:x}", h as usize), title: title(h) })
    }

    fn monitor_target(m: &Mon) -> Result<Target, String> {
        if m.primary { Ok(Target::Primary) } else { m.rect.region().ok_or_else(|| "monitor too small".into()) }
    }

    pub(super) fn resolve(src: &Source) -> Result<Target, String> {
        match src {
            Source::Auto => Ok(Target::Primary),
            Source::Monitor(id) => {
                let ms = mons();
                let i: usize = id.parse().map_err(|_| format!("monitor '{id}': use a number (0 = first)"))?;
                let m = ms.get(i).ok_or_else(|| format!("there is no monitor {i} (this PC has {})", ms.len()))?;
                monitor_target(m)
            }
            Source::FollowCursor => {
                let mut p = POINT { x: 0, y: 0 };
                unsafe { GetCursorPos(&mut p) };
                let ms = mons();
                let m = ms.iter().find(|m| m.rect.contains(p.x, p.y)).or(ms.iter().find(|m| m.primary)).ok_or("no monitor")?;
                monitor_target(m)
            }
            Source::FollowFocus => {
                let h = unsafe { GetForegroundWindow() };
                if h.is_null() || !shareable(h) {
                    return Err("no window has the focus".into());
                }
                window_target(h)
            }
            Source::Window(id) => {
                let n = usize::from_str_radix(id.trim_start_matches("0x"), 16).map_err(|_| format!("bad window id '{id}'"))?;
                window_target(n as HWND)
            }
            Source::Nothing => Ok(Target::Blank),
            Source::Workspace(_) => Err("workspaces can only be shared on Linux (Hyprland)".into()),
            Source::App(exe) => {
                let h = top_windows()
                    .into_iter()
                    .find(|h| exe_of(*h).eq_ignore_ascii_case(exe))
                    .ok_or_else(|| format!("no window of {exe} is open right now: sharing resumes when one is"))?;
                window_target(h)
            }
            Source::Tab { app, title: tab } => {
                let h = top_windows()
                    .into_iter()
                    .find(|h| exe_of(*h).eq_ignore_ascii_case(app) && shows_tab(&title(*h), tab))
                    .ok_or_else(|| format!("the tab \"{}\" is not in front in {app} right now: sharing paused until it is", short(tab)))?;
                window_target(h)
            }
        }
    }

    pub fn permission_hint() -> Option<String> {
        None
    }
}

pub use sys::permission_hint;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_print() {
        for (text, src) in [
            ("", Source::Auto),
            ("auto", Source::Auto),
            ("DP-1", Source::Monitor("DP-1".into())),
            ("1", Source::Monitor("1".into())),
            ("monitor:HDMI-A-1", Source::Monitor("HDMI-A-1".into())),
            ("window:0x55d0c0a1b2c0", Source::Window("0x55d0c0a1b2c0".into())),
            ("follow-cursor", Source::FollowCursor),
            ("follow-focus", Source::FollowFocus),
            ("none", Source::Nothing),
            ("workspace:3", Source::Workspace("3".into())),
            ("app:firefox", Source::App("firefox".into())),
            ("app:chrome.exe", Source::App("chrome.exe".into())),
            ("tab:firefox:YouTube: a video", Source::Tab { app: "firefox".into(), title: "YouTube: a video".into() }),
        ] {
            assert_eq!(Source::parse(text), src, "{text}");
            assert_eq!(Source::parse(&src.to_string()), src);
        }
        assert!(Source::FollowFocus.is_dynamic() && !Source::Monitor("x".into()).is_dynamic());
    }

    #[test]
    fn tabs_match_on_the_tab_part_of_the_title() {
        assert_eq!(tab_title("Rust docs \u{2014} Mozilla Firefox"), "Rust docs");
        assert_eq!(tab_title("Inbox - Gmail - Google Chrome"), "Inbox - Gmail");
        assert!(shows_tab("Inbox - Gmail - Google Chrome", "Inbox - Gmail"));
        assert!(shows_tab("Inbox (3) - Gmail - Google Chrome", "Inbox"));
        assert!(!shows_tab("Bank - Google Chrome", "Inbox"));
        assert!(!shows_tab("Anything - Firefox", ""), "an empty title matches nothing");
        assert!(is_browser("Firefox") && is_browser("msedge.exe") && !is_browser("kitty"));
        assert!(Source::Tab { app: "x".into(), title: "y".into() }.is_dynamic());
    }

    #[test]
    fn regions_are_even_and_not_tiny() {
        let r = Rect { x: -1920, y: 0, w: 1001, h: 701 };
        assert_eq!(r.region(), Some(Target::Region { x: -1920, y: 0, w: 1000, h: 700 }));
        assert_eq!(Rect { x: 0, y: 0, w: 10, h: 500 }.region(), None);
        assert!(r.contains(-1920, 0) && !r.contains(-919, 0));
    }
}
