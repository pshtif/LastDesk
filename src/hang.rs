// Created by Peter @sHTiF Stefcek
//! Freeze diagnostics. The UI thread notes what it is handling (`enter`) and the risky steps
//! inside (`step`); a watchdog thread pings the main window and, when it stops answering for
//! more than 10 s, writes what the UI thread was doing to %LOCALAPPDATA%\LastDesk\hang.log
//! (and again when it answers once more). The guard process restarts a LastDesk that stays
//! frozen (guard.rs); this log says where it was stuck.

use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, SMTO_NORMAL, WM_NULL};

type Ctx = Option<(&'static str, u32, Instant)>;

static CTX: Mutex<Ctx> = Mutex::new(None);
static STEP: Mutex<Option<(&'static str, Instant)>> = Mutex::new(None);

/// Marks the UI thread as inside `what` (a window procedure, an event callback) with message
/// `code`; the previous context comes back when the returned value is dropped (nested calls).
pub struct Enter(Ctx);

pub fn enter(what: &'static str, code: u32) -> Enter {
    let prev = CTX.lock().map(|mut c| c.replace((what, code, Instant::now()))).unwrap_or(None);
    Enter(prev)
}

impl Drop for Enter {
    fn drop(&mut self) {
        if let Ok(mut c) = CTX.lock() {
            *c = self.0.take();
        }
    }
}

/// A step that may wait on another app (Explorer, a window of another process).
pub fn step(what: &'static str) {
    if let Ok(mut s) = STEP.lock() {
        *s = Some((what, Instant::now()));
    }
}

pub fn log_path() -> std::path::PathBuf {
    crate::state_path().with_file_name("hang.log")
}

pub fn log(line: &str) {
    let t = unsafe { GetLocalTime() };
    let path = log_path();
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}  [{}] {line}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, std::process::id()
        );
    }
}

fn describe() -> String {
    let ctx = CTX.lock().ok().and_then(|c| *c);
    let step = STEP.lock().ok().and_then(|s| *s);
    let mut out = match ctx {
        Some((what, code, at)) => format!("inside {what} 0x{code:04X} for {} s", at.elapsed().as_secs()),
        None => "not inside a LastDesk handler (stuck in Windows itself, e.g. a menu or a system call)".to_string(),
    };
    if let Some((what, at)) = step {
        out.push_str(&format!("; last step \"{what}\" {} s ago", at.elapsed().as_secs()));
    }
    out
}

/// Start the watchdog for the main window.
pub fn watch(main: HWND) {
    let main = main.0 as isize;
    std::thread::spawn(move || {
        let main = HWND(main as *mut _);
        let mut stuck: Option<Instant> = None;
        let mut reported = false;
        loop {
            std::thread::sleep(Duration::from_secs(3));
            let mut res = 0usize;
            let ok = unsafe { SendMessageTimeoutW(main, WM_NULL, WPARAM(0), LPARAM(0), SMTO_NORMAL, 5000, Some(&mut res)) }.0 != 0;
            if ok {
                if reported {
                    let secs = stuck.map(|s| s.elapsed().as_secs() + 5).unwrap_or(0);
                    log(&format!("responding again after about {secs} s"));
                }
                stuck = None;
                reported = false;
                continue;
            }
            let since = *stuck.get_or_insert_with(Instant::now);
            if !reported && since.elapsed() >= Duration::from_secs(5) {
                // 5 s of failed ping + the 5 s ping itself: over 10 s without answering.
                log(&format!("not responding for over 10 s: {}", describe()));
                reported = true;
            }
        }
    });
}
