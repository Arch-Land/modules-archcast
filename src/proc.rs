//! External tools (ffmpeg, ffplay, wf-recorder), child process control, shutdown, and the
//! status events the GUI reads from its child.

use std::env;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// Shutdown + GUI events
// ---------------------------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);
static GUI_CHILD: AtomicBool = AtomicBool::new(false);

pub fn stopping() -> bool {
    STOP.load(Ordering::SeqCst)
}

pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// Ctrl+C / SIGTERM / console close: first one stops gracefully, a second one force-quits.
pub fn install_signal_handler() {
    static PRESSES: AtomicU32 = AtomicU32::new(0);
    let _ = ctrlc::set_handler(|| {
        if PRESSES.fetch_add(1, Ordering::SeqCst) == 0 {
            eprintln!("\n[archcast] stopping... (press Ctrl+C again to force)");
            request_stop();
        } else {
            kill_all_children();
            std::process::exit(130);
        }
    });
}

pub fn set_gui_child() {
    GUI_CHILD.store(true, Ordering::SeqCst);
}

pub fn gui_child() -> bool {
    GUI_CHILD.load(Ordering::SeqCst)
}

/// Full path of a program found in PATH.
#[allow(dead_code)] // used on Linux only
pub fn which(prog: &str) -> Option<String> {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).map(|d| d.join(prog)).find(|f| f.is_file()))?
        .map(|f| f.display().to_string())
}

/// Machine-readable status line for the GUI ("@what value"); nothing in a terminal.
pub fn event(what: &str, value: &str) {
    if GUI_CHILD.load(Ordering::SeqCst) {
        eprintln!("@{what} {value}");
    }
}

/// Sleeps up to `d`, returning early (true) when a stop was requested.
pub fn nap(d: Duration) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stopping() {
            return true;
        }
        thread::sleep(Duration::from_millis(50).min(end - Instant::now()));
    }
    stopping()
}

// ---------------------------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------------------------

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// Finds an external tool: next to our own executable first (MSI install, or a portable folder
/// with ffmpeg.exe dropped in), then the bundled copy (portable build), then winget's link folder
/// on Windows (a PATH change from `winget install` is not seen by running processes), then PATH.
pub fn tool(name: &str) -> PathBuf {
    let file = exe_name(name);
    if let Some(dir) = env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        let p = dir.join(&file);
        if p.is_file() {
            return p;
        }
    }
    #[cfg(feature = "bundle-ffmpeg")]
    if name.starts_with("ff") {
        match bundle::ensure() {
            Ok(dir) => {
                let p = dir.join(&file);
                if p.is_file() {
                    return p;
                }
            }
            Err(e) => eprintln!("[archcast] could not unpack the bundled ffmpeg: {e}"),
        }
    }
    #[cfg(windows)]
    if let Ok(l) = env::var("LOCALAPPDATA") {
        let p = PathBuf::from(l).join("Microsoft").join("WinGet").join("Links").join(&file);
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// True when ffmpeg ships with this build (embedded, or installed next to the exe by the MSI).
pub fn ffmpeg_shipped() -> bool {
    cfg!(feature = "bundle-ffmpeg")
        || env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(exe_name("ffmpeg")).is_file()))
            .unwrap_or(false)
}

/// Runs a tool to completion with a time limit; returns (success, stdout+stderr).
pub fn run_capture(prog: &str, args: &[String], limit: Duration) -> Option<(bool, String)> {
    let mut child = hidden_cmd(tool(prog))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let (mut out, mut err) = (child.stdout.take()?, child.stderr.take()?);
    let t_out = thread::spawn(move || {
        let mut s = Vec::new();
        let _ = io::Read::read_to_end(&mut out, &mut s);
        s
    });
    let t_err = thread::spawn(move || {
        let mut s = Vec::new();
        let _ = io::Read::read_to_end(&mut err, &mut s);
        s
    });
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < end => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut text = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    text.push_str(&String::from_utf8_lossy(&t_err.join().unwrap_or_default()));
    Some((status.is_some_and(|s| s.success()), text))
}

// ---------------------------------------------------------------------------------------------
// Child processes
// ---------------------------------------------------------------------------------------------

static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// How to ask a child to finish cleanly.
#[derive(Clone, Copy, PartialEq)]
pub enum Graceful {
    /// ffmpeg: type "q" on its stdin (works on every OS; lets it finalize files).
    QuitKey,
    /// SIGINT on Unix (wf-recorder releases the screencopy session); plain kill on Windows.
    Interrupt,
    /// Just kill (ffplay: nothing to save).
    Kill,
}

pub struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    graceful: Graceful,
    pub started: Instant,
    done: Option<ExitStatus>,
}

impl Proc {
    /// Spawns `cmd`. For `Graceful::QuitKey` stdin must not be set by the caller.
    pub fn spawn(cmd: &mut Command, graceful: Graceful) -> io::Result<Proc> {
        if graceful == Graceful::QuitKey {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn()?;
        CHILDREN.lock().unwrap().push(child.id());
        let stdin = if graceful == Graceful::QuitKey { child.stdin.take() } else { None };
        Ok(Proc { child, stdin, graceful, started: Instant::now(), done: None })
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        if self.done.is_none()
            && let Ok(Some(st)) = self.child.try_wait() {
                self.finished(st);
            }
        self.done
    }

    fn finished(&mut self, st: ExitStatus) {
        self.done = Some(st);
        let pid = self.child.id();
        CHILDREN.lock().unwrap().retain(|p| *p != pid);
    }

    /// Asks the child to finish, waits up to 3 s, then kills it.
    pub fn stop(&mut self) -> Option<ExitStatus> {
        if let Some(st) = self.try_wait() {
            return Some(st);
        }
        match self.graceful {
            Graceful::QuitKey => {
                if let Some(mut s) = self.stdin.take() {
                    let _ = s.write_all(b"q\n");
                }
            }
            Graceful::Interrupt => interrupt(self.child.id()),
            Graceful::Kill => {}
        }
        if self.graceful != Graceful::Kill {
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                if let Some(st) = self.try_wait() {
                    return Some(st);
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = self.child.kill();
        if let Ok(st) = self.child.wait() {
            self.finished(st);
        }
        self.done
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop();
    }
}

fn interrupt(pid: u32) {
    #[cfg(unix)]
    let _ = hidden_cmd("kill")
        .args(["-INT", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(not(unix))]
    let _ = pid;
}

/// Last resort (second Ctrl+C): kill every child we started.
pub fn kill_all_children() {
    let pids = CHILDREN.lock().map(|c| c.clone()).unwrap_or_default();
    for pid in pids {
        #[cfg(unix)]
        let _ = hidden_cmd("kill").args(["-KILL", &pid.to_string()]).status();
        #[cfg(windows)]
        let _ = hidden_cmd("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Every helper process starts without a console window on Windows. Their output still goes
/// wherever ours goes (terminal, or the GUI's pipes). ffplay's video window still shows.
pub fn hidden_cmd(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// CLI started from a terminal: we are a GUI-subsystem exe, so attach to the terminal's console
/// to print there. Skipped when our output is already redirected (GUI child, pipes, files).
#[cfg(windows)]
pub fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> isize;
        fn AttachConsole(pid: u32) -> i32;
    }
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: plain Win32 calls without pointers.
    unsafe {
        let h = GetStdHandle(STD_ERROR_HANDLE);
        if h == 0 || h == -1 {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Portable Windows build: ffmpeg/ffplay (+ DLLs) are embedded as a zip and unpacked once to
/// %LOCALAPPDATA%\archcast\ffmpeg-<version>-<size> on first use.
#[cfg(feature = "bundle-ffmpeg")]
mod bundle {
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    static ZIP: &[u8] = include_bytes!(env!("ARCHCAST_FFMPEG_ZIP"));
    static LOCK: Mutex<()> = Mutex::new(());

    pub fn ensure() -> io::Result<PathBuf> {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("archcast");
        let dir = base.join(format!("ffmpeg-{}-{}", env!("CARGO_PKG_VERSION"), ZIP.len()));
        if dir.join(".complete").is_file() {
            return Ok(dir);
        }
        // copies unpacked by older versions (after an update) are no longer needed
        if let Ok(entries) = fs::read_dir(&base) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if (name.starts_with("ffmpeg-") || name.starts_with("unpack-")) && e.path() != dir {
                    let _ = fs::remove_dir_all(e.path());
                }
            }
        }
        eprintln!("[archcast] unpacking bundled ffmpeg (first run only, a few seconds)...");
        let tmp = base.join(format!("unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp)?;
        let zip = tmp.join("bundle.zip");
        fs::write(&zip, ZIP)?;
        // Windows 10+ ships bsdtar (reads zip). Full path: a GNU tar on PATH can't.
        let sys_tar = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
            .unwrap_or_else(|| PathBuf::from("tar"));
        let quiet = |c: &mut Command| c.current_dir(&tmp).stdin(Stdio::null()).stdout(Stdio::null()).status();
        let ok = quiet(super::hidden_cmd(&sys_tar).args(["-xf", "bundle.zip"]))
            .map(|s| s.success())
            .unwrap_or(false)
            || quiet(super::hidden_cmd("powershell").args([
                "-NoProfile",
                "-Command",
                "Expand-Archive -Force -LiteralPath bundle.zip -DestinationPath .",
            ]))
            .map(|s| s.success())
            .unwrap_or(false);
        let _ = fs::remove_file(&zip);
        if !ok {
            let _ = fs::remove_dir_all(&tmp);
            return Err(io::Error::other("could not extract (tar.exe and Expand-Archive both failed)"));
        }
        fs::write(tmp.join(".complete"), b"")?;
        if fs::rename(&tmp, &dir).is_err() {
            // another archcast process finished first: use its copy
            let _ = fs::remove_dir_all(&tmp);
            if !dir.join(".complete").is_file() {
                return Err(io::Error::other("unpacked ffmpeg folder is incomplete"));
            }
        }
        Ok(dir)
    }
}
