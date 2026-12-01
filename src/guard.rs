// Created by Peter @sHTiF Stefcek
//! Watchdog. LastDesk now carries the bar, tray icons and (optionally) the Tailscale
//! connection, so if it ever disappears unexpectedly it should come back by itself.
//!
//! After start-up LastDesk launches a copy of itself as `lastdesk.exe --guard <pid>`. The guard
//! only waits for that process to end. If it ended without writing the clean-exit marker (Exit
//! from the menu, a close request from the installer, signing out or shutting down all write
//! it), the guard starts LastDesk again; the new instance starts its own guard. A crash loop is
//! stopped: after 3 restarts within 2 minutes the guard gives up and says so.
//!
//! It also checks that LastDesk still answers: frozen for about 45 s in a row, it is ended
//! (hang.log notes it, and LastDesk's own watchdog has noted where it was stuck) and so
//! restarted like after a crash.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, SendMessageTimeoutW, SMTO_NORMAL, WM_NULL};

/// Checks in a row without an answer before LastDesk counts as frozen (each check is a 10 s
/// wait plus a 5 s ping).
const FROZEN_CHECKS: u32 = 3;

/// Whether LastDesk `pid` answers a ping on its main window within 5 s (no window yet or
/// any more: counts as answering).
fn answers(pid: u32) -> bool {
    unsafe {
        let Ok(main) = FindWindowW(w!("LastDeskMain"), None) else { return true };
        let mut owner = 0u32;
        GetWindowThreadProcessId(main, Some(&mut owner));
        if owner != pid {
            return true;
        }
        let mut res = 0usize;
        SendMessageTimeoutW(main, WM_NULL, WPARAM(0), LPARAM(0), SMTO_NORMAL, 5000, Some(&mut res)).0 != 0
    }
}

/// Wait until `pid` ends; end it if it stays frozen.
unsafe fn wait_or_end_frozen(h: HANDLE, pid: u32) {
    let mut missed = 0;
    loop {
        if WaitForSingleObject(h, 10_000) == WAIT_OBJECT_0 {
            return;
        }
        if answers(pid) {
            missed = 0;
            continue;
        }
        missed += 1;
        if missed >= FROZEN_CHECKS {
            crate::hang::log("guard: LastDesk stopped responding, ending it so it restarts");
            let _ = TerminateProcess(h, 1);
            WaitForSingleObject(h, 5000);
            return;
        }
    }
}

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const MAX_RESTARTS: usize = 3;
const WINDOW_SECS: u64 = 120;

fn marker() -> PathBuf {
    crate::state_path().with_file_name("clean-exit")
}

fn history() -> PathBuf {
    crate::state_path().with_file_name("guard-restarts.txt")
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// LastDesk is exiting on purpose: the guard must not bring it back.
pub fn mark_clean_exit() {
    let _ = std::fs::write(marker(), b"1");
}

/// Called once LastDesk is up: clear the marker and start the guard for this process.
pub fn spawn() {
    let _ = std::fs::remove_file(marker());
    let Ok(exe) = std::env::current_exe() else { return };
    let _ = std::process::Command::new(exe)
        .args(["--guard", &std::process::id().to_string()])
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn();
}

/// Guard mode: wait for `pid`, restart LastDesk if it ended unexpectedly or froze.
pub fn run(pid: u32) {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) else { return };
        wait_or_end_frozen(h, pid);
        let _ = CloseHandle(h);
    }
    // Give a clean exit a moment to finish writing its marker.
    std::thread::sleep(Duration::from_millis(500));
    if marker().exists() {
        return;
    }
    // Crash-loop protection.
    let t = now();
    let mut recent: Vec<u64> = std::fs::read_to_string(history())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .filter(|&s: &u64| t.saturating_sub(s) < WINDOW_SECS)
        .collect();
    if recent.len() >= MAX_RESTARTS {
        crate::trace("guard: too many unexpected exits, not restarting");
        crate::message(
            "LastDesk closed unexpectedly several times in a row, so it wasn't restarted again.\n\nStart it from the Start menu or tools\\LastDesk when ready. Details (if any) are in %LOCALAPPDATA%\\LastDesk\\crash.log.",
            true,
        );
        return;
    }
    recent.push(t);
    let _ = std::fs::write(history(), recent.iter().map(|s| s.to_string()).collect::<Vec<_>>().join("\n"));
    crate::trace("guard: LastDesk ended unexpectedly, restarting it");
    // The old instance's single-instance mutex is released when it dies; start the new one.
    std::thread::sleep(Duration::from_millis(1000));
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).spawn();
    }
}
