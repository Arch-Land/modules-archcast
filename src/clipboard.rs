//! Copying shared secrets to the clipboard, and taking them off again.
//!
//! Linux (Wayland): `wl-copy` (wl-clipboard). The copy is marked as a password where the
//! installed wl-copy supports it, and clearing also removes it from the primary selection and
//! from the cliphist history.
//! Windows: the copy is marked so Windows keeps it out of the clipboard history (Win+V) and the
//! cloud clipboard; clearing empties the clipboard if it still holds the secret. Clearing the
//! whole Windows clipboard history is a separate, explicit action.

use zeroize::Zeroizing;

/// Copies `value` marked as sensitive.
pub fn copy_secret(value: &str) -> Result<(), String> {
    sys::copy(value)
}

/// Takes `value` off the clipboard (only if the clipboard still holds it) and out of the
/// clipboard history. Returns what was done.
pub fn clear_secret(value: &str) -> String {
    sys::clear(value)
}

/// Windows only: clears the whole clipboard history (Win+V). `None` where there is no such thing.
pub fn clear_history() -> Option<Result<(), String>> {
    sys::clear_history()
}

#[cfg(not(windows))]
mod sys {
    use super::Zeroizing;
    use crate::proc::{hidden_cmd, which};
    use std::io::{Read, Write};
    use std::process::Stdio;

    fn feed(prog: &str, args: &[&str], input: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let mut c = hidden_cmd(prog).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        c.stdin.take()?.write_all(input).ok()?;
        let mut out = Zeroizing::new(Vec::new());
        c.stdout.take()?.read_to_end(&mut out).ok()?;
        c.wait().ok()?.success().then_some(out)
    }

    fn supports_sensitive() -> bool {
        hidden_cmd("wl-copy").arg("--help").output().is_ok_and(|o| {
            let t = [o.stdout, o.stderr].concat();
            String::from_utf8_lossy(&t).contains("--sensitive")
        })
    }

    pub fn copy(value: &str) -> Result<(), String> {
        if which("wl-copy").is_none() {
            return Err("wl-copy not found: install wl-clipboard (pacman -S wl-clipboard)".into());
        }
        let mut args = vec!["--type", "text/plain;charset=utf-8"];
        if supports_sensitive() {
            args.push("--sensitive"); // clipboard managers are asked not to keep it
        }
        // the value goes through stdin, never the command line (visible to other users)
        let mut c = hidden_cmd("wl-copy")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("wl-copy: {e}"))?;
        c.stdin.take().ok_or("wl-copy")?.write_all(value.as_bytes()).map_err(|e| format!("wl-copy: {e}"))?;
        let ok = c.wait().map_err(|e| format!("wl-copy: {e}"))?.success();
        ok.then_some(()).ok_or_else(|| "wl-copy failed (is this a Wayland session?)".into())
    }

    fn holds(primary: bool, value: &str) -> bool {
        let mut args = vec!["--no-newline"];
        if primary {
            args.push("--primary");
        }
        feed("wl-paste", &args, b"").is_some_and(|o| o.as_slice() == value.as_bytes())
    }

    pub fn clear(value: &str) -> String {
        let mut done = Vec::new();
        for primary in [false, true] {
            if which("wl-copy").is_some() && holds(primary, value) {
                let mut a = vec!["--clear"];
                if primary {
                    a.push("--primary");
                }
                if hidden_cmd("wl-copy").args(&a).status().is_ok_and(|s| s.success()) {
                    done.push(if primary { "primary selection cleared" } else { "clipboard cleared" });
                }
            }
        }
        if which("cliphist").is_some() {
            let n = cliphist_forget(value);
            if n > 0 {
                done.push("removed from cliphist history");
            }
        }
        if done.is_empty() { "the clipboard no longer held it".into() } else { done.join(", ") }
    }

    /// Deletes every recent cliphist entry whose content is exactly `value`.
    fn cliphist_forget(value: &str) -> usize {
        let Some(list) = feed("cliphist", &["list"], b"") else { return 0 };
        let list = String::from_utf8_lossy(&list).to_string();
        let mut n = 0;
        for line in list.lines().take(200) {
            let entry = format!("{line}\n");
            if feed("cliphist", &["decode"], entry.as_bytes()).is_some_and(|d| d.as_slice() == value.as_bytes())
                && feed("cliphist", &["delete"], entry.as_bytes()).is_some()
            {
                n += 1;
            }
        }
        n
    }

    pub fn clear_history() -> Option<Result<(), String>> {
        None
    }
}

#[cfg(windows)]
mod sys {
    use super::Zeroizing;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{GlobalFree, HANDLE};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    struct Open;
    impl Open {
        fn new() -> Option<Open> {
            for _ in 0..10 {
                // another program may hold it for a moment
                if unsafe { OpenClipboard(null_mut()) } != 0 {
                    return Some(Open);
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            None
        }
    }
    impl Drop for Open {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    /// Puts `bytes` on the clipboard as `format` (ownership passes to the clipboard).
    unsafe fn put(format: u32, bytes: &[u8]) -> bool {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
            if h.is_null() {
                return false;
            }
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                GlobalFree(h);
                return false;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            GlobalUnlock(h);
            if SetClipboardData(format, h as HANDLE).is_null() {
                GlobalFree(h);
                return false;
            }
            true
        }
    }

    pub fn copy(value: &str) -> Result<(), String> {
        let text: Zeroizing<Vec<u8>> = Zeroizing::new(wide(value).iter().flat_map(|c| c.to_le_bytes()).collect());
        let _o = Open::new().ok_or("the clipboard is busy, try again")?;
        unsafe {
            EmptyClipboard();
            if !put(CF_UNICODETEXT as u32, &text) {
                return Err("could not write the clipboard".into());
            }
            // keep it out of the clipboard history (Win+V), cloud clipboard and monitors
            let zero = 0u32.to_le_bytes();
            for (name, data) in [
                ("ExcludeClipboardContentFromMonitorProcessing", &zero[..]),
                ("CanIncludeInClipboardHistory", &zero[..]),
                ("CanUploadToCloudClipboard", &zero[..]),
            ] {
                let f = RegisterClipboardFormatW(wide(name).as_ptr());
                if f != 0 {
                    put(f, data);
                }
            }
        }
        Ok(())
    }

    pub fn clear(value: &str) -> String {
        let Some(_o) = Open::new() else { return "the clipboard is busy, try again".into() };
        let want: Zeroizing<Vec<u16>> = Zeroizing::new(value.encode_utf16().collect());
        unsafe {
            let h = GetClipboardData(CF_UNICODETEXT as u32);
            if h.is_null() {
                return "the clipboard no longer held it".into();
            }
            let p = GlobalLock(h as _) as *const u16;
            if p.is_null() {
                return "could not read the clipboard".into();
            }
            let n = GlobalSize(h as _) / 2;
            let have = std::slice::from_raw_parts(p, n);
            let end = have.iter().position(|&c| c == 0).unwrap_or(n);
            let ours = have[..end] == want[..];
            GlobalUnlock(h as _);
            if !ours {
                return "the clipboard no longer held it".into();
            }
            EmptyClipboard();
        }
        "clipboard cleared (it was kept out of the clipboard history)".into()
    }

    pub fn clear_history() -> Option<Result<(), String>> {
        let ps = "[Windows.ApplicationModel.DataTransfer.Clipboard,Windows.ApplicationModel.DataTransfer,ContentType=WindowsRuntime] | Out-Null; if (-not [Windows.ApplicationModel.DataTransfer.Clipboard]::ClearHistory()) { exit 1 }";
        let r = crate::proc::hidden_cmd("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps])
            .status()
            .map_err(|e| format!("powershell: {e}"))
            .and_then(|s| s.success().then_some(()).ok_or_else(|| "Windows refused to clear the history".to_string()));
        Some(r)
    }
}
