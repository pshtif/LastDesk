// Created by Peter @sHTiF Stefcek
//! Calls that act on other programs' windows, kept off the UI thread.
//!
//! Hiding, showing, moving or activating another app's window waits for that app (and cloaking
//! waits for Explorer). A frozen app must never freeze LastDesk, so each such call is queued to
//! a worker thread for the window's process: one queue per process keeps the calls for a window
//! in order, and a frozen app only stalls its own queue. LastDesk keeps its own record of what is
//! where, so nothing on the UI thread waits for the result. Idle workers end after 30 s.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::cloak::{Cloaker, Method};

type Job = Box<dyn FnOnce() + Send>;

struct Queue {
    tx: Sender<Job>,
    /// Jobs sent and not finished yet (for `flush`).
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

static QUEUES: Mutex<Option<HashMap<u32, Queue>>> = Mutex::new(None);

thread_local! {
    /// Each worker's own connection to Explorer's window views (COM objects stay on the thread
    /// that made them).
    static CLOAKER: Cloaker = Cloaker::new();
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

/// Run `job` on the worker for the process that owns `h`.
pub fn run(h: HWND, job: impl FnOnce() + Send + 'static) {
    let pid = pid_of(h);
    let Ok(mut q) = QUEUES.lock() else { return };
    let map = q.get_or_insert_with(HashMap::new);
    let mut job: Job = Box::new(job);
    if let Some(queue) = map.get(&pid) {
        queue.pending.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match queue.tx.send(job) {
            Ok(()) => return,
            Err(e) => {
                queue.pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                job = e.0;
                map.remove(&pid);
            }
        }
    }
    let (tx, rx) = mpsc::channel::<Job>();
    let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1));
    let _ = tx.send(job);
    map.insert(pid, Queue { tx, pending: pending.clone() });
    let spawned = std::thread::Builder::new().name(format!("windows of process {pid}")).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let done = |job: Job| {
            job();
            pending.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        };
        loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(job) => done(job),
                Err(RecvTimeoutError::Timeout) => {
                    // Leave only with nothing queued: new jobs are sent under the same lock.
                    let Ok(mut q) = QUEUES.lock() else { return };
                    match rx.try_recv() {
                        Ok(job) => {
                            drop(q);
                            done(job);
                        }
                        Err(_) => {
                            if let Some(map) = q.as_mut() {
                                map.remove(&pid);
                            }
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    if spawned.is_err() {
        map.remove(&pid);
    }
}

/// Wait (at most `limit`) until every queued call is done: before LastDesk exits, so no
/// window stays hidden.
pub fn flush(limit: Duration) {
    let start = Instant::now();
    while start.elapsed() < limit {
        let busy = QUEUES
            .lock()
            .map(|q| q.as_ref().map(|m| m.values().any(|q| q.pending.load(std::sync::atomic::Ordering::SeqCst) > 0)).unwrap_or(false))
            .unwrap_or(false);
        if !busy {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    crate::hang::log("exit: some windows' apps didn't answer in time; those windows may need a click to show");
}

fn key(h: HWND) -> isize {
    h.0 as isize
}

fn hwnd(k: isize) -> HWND {
    HWND(k as *mut _)
}

/// Hide a window (cloak, or SW_HIDE where cloaking isn't available). `plain` is told, on the UI
/// thread, when it had to fall back to SW_HIDE.
pub fn hide(h: HWND, plain: impl FnOnce(isize) + Send + 'static) {
    let k = key(h);
    run(h, move || {
        if CLOAKER.with(|c| c.hide(hwnd(k))) == Method::Hide {
            plain(k);
        }
    });
}

/// Show a window hidden by `hide` (`method` as recorded; a cloaked window is uncloaked either way).
pub fn show(h: HWND, method: Method) {
    let k = key(h);
    run(h, move || CLOAKER.with(|c| c.show(hwnd(k), method)));
}

pub fn set_placement(h: HWND, wp: WINDOWPLACEMENT) {
    let k = key(h);
    run(h, move || unsafe {
        let _ = SetWindowPlacement(hwnd(k), &wp);
    });
}

/// Bring a window to the front, restoring it if minimized (works for elevated windows too).
pub fn activate(h: HWND) {
    let k = key(h);
    run(h, move || unsafe {
        SwitchToThisWindow(hwnd(k), true);
    });
}

pub fn minimize(h: HWND) {
    unsafe {
        let _ = ShowWindowAsync(h, SW_MINIMIZE);
    }
}

/// Post `msg` to the main window from a worker (results the UI thread keeps track of).
pub fn notify_main(msg: u32, wp: usize, lp: isize) {
    unsafe {
        let _ = PostMessageW(crate::MAIN_HWND_get(), msg, WPARAM(wp), LPARAM(lp));
    }
}
