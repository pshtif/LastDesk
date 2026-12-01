// Created by Peter @sHTiF Stefcek
//! LastDesk: per-monitor workspaces for Windows.
//!
//! Alt+1..4        switch the workspace of the monitor you're on
//! Alt+Shift+1..4  move the focused window to that workspace (same monitor)
//! Alt+Shift+P     pin/unpin the focused window (visible on every workspace)
//!
//! "The monitor you're on" = the monitor of the focused window, or of the mouse if no
//! window is focused. Windows are assigned to a workspace lazily: whatever is visible on a
//! monitor when you switch away belongs to the workspace you left.
//!
//! Crash safety: every hidden window is recorded in %LOCALAPPDATA%\LastDesk\hidden.txt and
//! restored on exit, on panic, on display changes and on the next start.

#![windows_subsystem = "windows"]

mod anim;
mod asus;
mod bar;
mod cloak;
mod config;
mod foreign;
mod guard;
mod hang;
mod keyboard;
mod launcher;
mod layout;
mod mem;
mod netdrives;
mod overview;
mod plugins;
mod preview;
mod settings;
mod status;
mod taskbar;
mod tray;
mod trayflyout;
mod tweaks;
mod ui;
mod win;
mod winkey;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, InvalidateRect, MonitorFromWindow, PAINTSTRUCT, MONITOR_DEFAULTTONEAREST, CreateRoundRectRgn, SetWindowRgn};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use cloak::{Cloaker, Method};
use win::{hwnd_key, key_hwnd, Monitor};

/// Workspaces per monitor (from config, 1..=9).
const WM_TRAY: u32 = WM_APP + 1;
/// Sent by `lastdesk.exe --settings` to the running instance.
const WM_OPEN_SETTINGS: u32 = WM_APP + 3;
/// A window worker had to hide a window with SW_HIDE instead of cloaking it (lparam: its key).
const WM_HIDDEN_PLAIN: u32 = WM_APP + 20;
/// Something the bars show changed off the UI thread (tray icons, a window's icon): refresh soon.
pub(crate) const WM_REFRESH_BARS: u32 = WM_APP + 21;
const HK_FOCUS: i32 = 1; // ids 1..=9
const HK_MOVE: i32 = 101; // ids 101..=109
const HK_PIN: i32 = 200;
const HK_OVERVIEW: i32 = 300;
const HK_NEXT: i32 = 301;
const HK_PREV: i32 = 302;
const OSD_TIMER: usize = 1;
const RULE_TIMER: usize = 2;
const RULE_DELAY_MS: u32 = 250;
const CLOCK_TIMER: usize = 3;
const BAR_TIMER: usize = 4;
const PLACE_TIMER: usize = 5;
const TRAY_TIMER: usize = 6;
const FS_TIMER: usize = 7;
const TASKBAR_TIMER: usize = 8;
/// The focused app's keyboard layout, looked at for the bar's indicator.
const KBD_TIMER: usize = 9;
const OSD_MS: u32 = 900;
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APP_NAME: PCWSTR = w!("LastDesk");

/// Workspaces a monitor can have at most (Alt+1..9).
const MAX_WS: usize = 9;

struct MonState {
    name: String,
    active: usize,
    /// Windows hidden on each (inactive) workspace, z-order topmost first. Its length is how
    /// many workspaces the monitor has (1 to MAX_WS; added with +, removed by hand or when left
    /// empty if the setting says so).
    hidden: Vec<Vec<isize>>,
}

struct App {
    main: HWND,
    osd: HWND,
    monitors: Vec<Monitor>,
    mons: Vec<MonState>,
    methods: HashMap<isize, Method>,
    pinned: HashSet<isize>,
    osd_model: ui::OsdModel,
    osd_scale: f32,
    tray_icon: HICON,
    taskbar_created: u32,
    overview: Option<overview::Overview>,
    /// Monitor the mouse was on at the last focus change (see `current_mon`).
    focus_mouse_mon: Option<String>,
    /// While set, `save()` doesn't touch layout.txt (exit/reveal that should be undone later).
    layout_frozen: bool,
    config: config::Config,
    /// Lower-case exe name per window (process lookups are not free).
    exe_cache: RefCell<HashMap<isize, String>>,
    /// AppUserModelID per window (matching Store apps to launchers).
    aumid_cache: RefCell<HashMap<isize, String>>,
    /// Icons of config.launchers, by target (rebuilt when the list changes).
    launcher_icons: Vec<(String, HICON)>,
    /// Windows that existed already / were checked against app rules.
    seen: HashSet<isize>,
    /// New windows waiting for the rule timer (the shell needs a moment before it can cloak them).
    /// New windows waiting for the rule / launch check: (window, tries so far).
    pending: Vec<(isize, u8)>,
    /// Start was opened from this monitor's bar: (monitor, when, windows that already existed).
    /// New windows appearing soon after go to that monitor.
    launch: Option<(usize, std::time::Instant, HashSet<isize>)>,
    /// Windows just placed by apply_launch, watched briefly in case the app moves itself
    /// back (Firefox session restore does).
    launched: Vec<(isize, usize, std::time::Instant)>,
    /// Preferred order of apps on the bar (exe names), from dragging buttons.
    bar_rank: Vec<String>,
    /// Windows asking for attention (FlashWindow), until they are activated.
    flashing: HashSet<isize>,
    shell_hook: u32,
    status: status::Status,
    bars: Vec<bar::Bar>,
    /// LastDesk is keeping the Windows taskbar hidden (its bar sits in the taskbar's strip).
    taskbar_hidden: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

fn state_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("LastDesk").join("hidden.txt")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn monitor_labels(n: usize) -> Vec<String> {
    match n {
        1 => vec!["Monitor".into()],
        2 => vec!["Left monitor".into(), "Right monitor".into()],
        3 => vec!["Left monitor".into(), "Middle monitor".into(), "Right monitor".into()],
        _ => (1..=n).map(|i| format!("Monitor {i}")).collect(),
    }
}

/// Restore windows recorded by a previous run that didn't exit cleanly.
fn recover_from_file() {
    let path = state_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            let mut it = line.split_whitespace();
            let (Some(k), Some(m)) = (it.next(), it.next()) else { continue };
            let Ok(k) = k.parse::<isize>() else { continue };
            let h = key_hwnd(k);
            if unsafe { IsWindow(h).as_bool() } {
                foreign::show(h, if m == "H" { Method::Hide } else { Method::Cloak });
            }
        }
    }
    let _ = std::fs::remove_file(path);
}

impl App {
    fn mon_index(&self, name: &str) -> Option<usize> {
        self.mons.iter().position(|m| m.name == name)
    }

    /// How many workspaces monitor m has.
    fn count(&self, m: usize) -> usize {
        self.mons.get(m).map(|ms| ms.hidden.len().max(1)).unwrap_or(1)
    }

    /// Monitor m gets at least n workspaces (at most MAX_WS); whether it has n now.
    fn ensure_ws(&mut self, m: usize, n: usize) -> bool {
        let Some(ms) = self.mons.get_mut(m) else { return false };
        let want = n.min(MAX_WS);
        if ms.hidden.len() < want {
            ms.hidden.resize(want, Vec::new());
        }
        ms.hidden.len() >= n
    }

    /// A new workspace on monitor m (the + in the bar), switched to.
    fn add_workspace(&mut self, m: usize) {
        let n = self.count(m);
        if n >= MAX_WS || !self.ensure_ws(m, n + 1) {
            return;
        }
        self.bars_refresh();
        self.switch_to(m, n, None);
    }

    /// Workspace w of monitor m goes (never the last one). Its windows move to the one before it
    /// (the next, for the first), shown if that's the one on screen; the ones after it move up.
    fn remove_workspace(&mut self, m: usize, w: usize) {
        if m >= self.mons.len() || self.count(m) <= 1 || w >= self.count(m) {
            return;
        }
        let nb = if w > 0 { w - 1 } else { 1 };
        if self.mons[m].active == w {
            // Not removed again on the way out (empty-workspace removal).
            let auto = std::mem::replace(&mut self.config.remove_empty, false);
            self.switch_to(m, nb, None);
            self.config.remove_empty = auto;
        }
        let moved = std::mem::take(&mut self.mons[m].hidden[w]);
        if self.mons[m].active == nb {
            for k in moved {
                self.show(k);
            }
        } else {
            self.mons[m].hidden[nb].extend(moved);
        }
        self.mons[m].hidden.remove(w);
        if self.mons[m].active > w {
            self.mons[m].active -= 1;
        }
        self.save();
        self.update_tray();
        self.bars_refresh();
        self.show_osd(m, Some(format!("Removed workspace {}", w + 1)));
    }

    fn rebuild_monitors(&mut self) {
        self.monitors = win::monitors();
        self.mons = self
            .monitors
            .iter()
            .map(|m| MonState { name: m.name.clone(), active: 0, hidden: vec![Vec::new(); 1] })
            .collect();
    }

    /// "The monitor you're on": whichever moved last, focus or mouse.
    /// If the mouse is on a different monitor than it was at the last focus change, the user
    /// has moved to it since, so the mouse wins. Otherwise the focused window's monitor wins.
    fn current_mon(&self) -> usize {
        let mouse = win::monitor_name_at_cursor();
        if let (Some(now), Some(then)) = (&mouse, &self.focus_mouse_mon) {
            if now != then {
                if let Some(i) = self.mon_index(now) {
                    return i;
                }
            }
        }
        unsafe {
            let fg = GetForegroundWindow();
            if win::is_manageable(fg, false) {
                if let Some(i) = win::monitor_name_of_window(fg).and_then(|n| self.mon_index(&n)) {
                    return i;
                }
            }
        }
        win::monitor_name_at_cursor().and_then(|n| self.mon_index(&n)).unwrap_or(0)
    }

    fn exe(&self, h: HWND) -> String {
        let k = hwnd_key(h);
        if let Some(e) = self.exe_cache.borrow().get(&k) {
            return e.clone();
        }
        let e = overview::app_name(h).to_lowercase();
        self.exe_cache.borrow_mut().insert(k, e.clone());
        e
    }

    fn is_pinned_app(&self, h: HWND) -> bool {
        !self.config.pinned_apps.is_empty() && {
            let e = self.exe(h);
            self.config.pinned_apps.iter().any(|a| *a == e)
        }
    }

    fn visible_on(&self, m: usize) -> Vec<HWND> {
        let name = &self.mons[m].name;
        win::visible_windows()
            .into_iter()
            .filter(|h| !self.pinned.contains(&hwnd_key(*h)) && !self.is_pinned_app(*h))
            .filter(|h| win::monitor_name_of_window(*h).as_deref() == Some(name.as_str()))
            .collect()
    }

    fn hide(&mut self, h: HWND) {
        foreign::hide(h, |k| foreign::notify_main(WM_HIDDEN_PLAIN, 0, k));
        self.methods.insert(hwnd_key(h), Method::Cloak); // told otherwise (WM_HIDDEN_PLAIN) if it had to fall back
    }

    fn show(&mut self, k: isize) -> Option<HWND> {
        let h = key_hwnd(k);
        let m = self.methods.remove(&k).unwrap_or(Method::Cloak);
        if unsafe { !IsWindow(h).as_bool() } {
            return None;
        }
        foreign::show(h, m);
        Some(h)
    }

    fn prune(&mut self) {
        for ms in &mut self.mons {
            for ws in &mut ms.hidden {
                ws.retain(|k| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
            }
        }
        self.methods.retain(|k, _| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
        self.seen.retain(|k| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
        self.flashing.retain(|k| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
        self.exe_cache.borrow_mut().retain(|k, _| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
        self.aumid_cache.borrow_mut().retain(|k, _| unsafe { IsWindow(key_hwnd(*k)).as_bool() });
    }

    /// A window was shown: queue it for the rule check if it's new.
    fn on_show(&mut self, h: HWND) {
        let k = hwnd_key(h);
        if (self.config.rules.is_empty() && self.launch_target(k).is_none())
            || self.seen.contains(&k)
            || self.pending.iter().any(|(p, _)| *p == k)
        {
            return;
        }
        // Not checked for "manageable" yet: many apps show the window first and give it a
        // title a moment later. The pending check retries for a while.
        self.pending.push((k, 0));
        unsafe {
            SetTimer(self.main, RULE_TIMER, RULE_DELAY_MS, None);
        }
    }

    fn run_pending_rules(&mut self) {
        const TRIES: u8 = 32; // ~8 s at 250 ms (cold starts can be slow)
        let mut again = Vec::new();
        for (k, tries) in std::mem::take(&mut self.pending) {
            let h = key_hwnd(k);
            if unsafe { !IsWindow(h).as_bool() } {
                continue;
            }
            if win::is_manageable(h, false) {
                self.seen.insert(k);
                if self.apply_rule(h) {
                    // An app rule placed it; if it was the app just launched, it used up the launch.
                    if self.launch_target(k).is_some() {
                        self.launch = None;
                    }
                } else {
                    self.apply_launch(h);
                }
            } else if tries + 1 < TRIES && unsafe { IsWindowVisible(h).as_bool() } {
                again.push((k, tries + 1));
            }
        }
        if !again.is_empty() {
            self.pending = again;
            unsafe {
                SetTimer(self.main, RULE_TIMER, RULE_DELAY_MS, None);
            }
        }
    }

    /// Monitor a new window should open on because Start was just opened from that
    /// monitor's bar (Windows itself always opens them on the main monitor).
    fn launch_target(&self, k: isize) -> Option<usize> {
        const WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
        match &self.launch {
            Some((m, at, existing)) if at.elapsed() < WINDOW && !existing.contains(&k) => Some(*m),
            _ => None,
        }
    }

    /// Move the launched app's window to the monitor Start was opened on. Only the first new
    /// window after opening Start is claimed; later ones (other windows of a session restore,
    /// popups from other apps) are left where their app puts them.
    fn apply_launch(&mut self, h: HWND) {
        let k = hwnd_key(h);
        let Some(to) = self.launch_target(k) else { return };
        self.launch = None;
        if self.config.launch_ignore.contains(&self.exe(h)) {
            return;
        }
        let Some(cur) = win::monitor_name_of_window(h).and_then(|n| self.mon_index(&n)) else { return };
        if to >= self.mons.len() {
            return;
        }
        if cur != to {
            self.move_window(k, (cur, self.mons[cur].active), (to, self.mons[to].active));
        }
        self.launched.retain(|(x, _, _)| *x != k);
        self.launched.push((k, to, std::time::Instant::now()));
    }

    /// Some apps restore their saved position a moment after opening (Firefox session
    /// restore), undoing apply_launch. Put such windows back for a few seconds after launch.
    /// Runs from the location-change timer.
    fn recheck_launched(&mut self) {
        const WATCH: std::time::Duration = std::time::Duration::from_secs(3);
        self.launched.retain(|(k, _, at)| at.elapsed() < WATCH && unsafe { IsWindow(key_hwnd(*k)).as_bool() });
        if self.launched.is_empty() || unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0 {
            return; // the user may be dragging it
        }
        for (k, to, _) in self.launched.clone() {
            let h = key_hwnd(k);
            if unsafe { !IsWindowVisible(h).as_bool() } {
                continue;
            }
            let Some(cur) = win::monitor_name_of_window(h).and_then(|n| self.mon_index(&n)) else { continue };
            if cur != to && to < self.mons.len() {
                self.move_window(k, (cur, self.mons[cur].active), (to, self.mons[to].active));
            }
        }
    }

    /// Remember that Start was opened from monitor `m`'s bar.
    pub(crate) fn note_start_opened(&mut self, m: usize) {
        // "Existing" = windows on screen now (incl. ones on other workspaces). Hidden windows
        // don't count: many apps keep a pre-created invisible window and just show it.
        let mut existing: HashSet<isize> = win::all_top_level()
            .into_iter()
            .filter(|h| unsafe { IsWindowVisible(*h).as_bool() })
            .map(hwnd_key)
            .collect();
        for ms in &self.mons {
            for ws in &ms.hidden {
                existing.extend(ws.iter().copied());
            }
        }
        self.launch = Some((m, std::time::Instant::now(), existing));
    }

    /// Send window h to the workspace its app rule names. Returns whether a rule matched.
    fn apply_rule(&mut self, h: HWND) -> bool {
        let k = hwnd_key(h);
        let exe = self.exe(h);
        let Some((rule_mon, rule_ws)) = self.config.rules.iter().find(|r| r.app == exe).map(|r| (r.monitor, r.workspace)) else { return false };
        let tm = rule_mon.min(self.mons.len().saturating_sub(1));
        // A workspace the rule names that isn't there yet is made.
        if self.ensure_ws(tm, rule_ws + 1) {
            self.bars_refresh();
        }
        let to = (tm, rule_ws.min(self.count(tm) - 1));
        let Some(cur) = win::monitor_name_of_window(h).and_then(|n| self.mon_index(&n)) else { return true };
        let from = (cur, self.mons[cur].active);
        if from == to {
            return true;
        }
        self.move_window(k, from, to);
        if to.1 != self.mons[to.0].active {
            let labels = monitor_labels(self.mons.len());
            self.show_osd(to.0, Some(format!("{} → {}, workspace {}", overview::app_name(h), labels[to.0], to.1 + 1)));
        }
        true
    }

    /// Hide or restore the Windows taskbar to match the config.
    fn taskbar_apply(&mut self) {
        let want = self.config.bar && self.config.hide_taskbar && !self.bars.is_empty();
        if want && !self.taskbar_hidden {
            taskbar::hide();
            self.taskbar_hidden = true;
        } else if !want && self.taskbar_hidden {
            taskbar::restore();
            self.taskbar_hidden = false;
        }
        // The freed (or re-taken) strip changes where the bars belong: re-place now and
        // once more shortly, in case Explorer applies the change late.
        self.bars_place_all();
        unsafe {
            SetTimer(self.main, PLACE_TIMER, 400, None);
        }
    }

    /// Start/stop hosting tray icons to match the config.
    fn tray_apply(&mut self) {
        let want = self.config.bar && self.config.tray && !self.bars.is_empty();
        if want && !tray::active() {
            tray::create(self.main);
            unsafe {
                SetTimer(self.main, TRAY_TIMER, 2000, None);
            }
        } else if !want && tray::active() {
            tray::destroy();
            unsafe {
                let _ = KillTimer(self.main, TRAY_TIMER);
            }
        }
        self.bars_refresh();
    }

    fn bars_place_all(&mut self) {
        let hwnds: Vec<HWND> = self.bars.iter().map(|b| b.hwnd).collect();
        for h in hwnds {
            self.bar_reposition(h);
        }
        self.taskbar_enforce();
    }

    fn taskbar_restore(&mut self) {
        if self.taskbar_hidden {
            taskbar::restore();
            self.taskbar_hidden = false;
        }
    }

    /// Explorer shows its taskbar again now and then: hide it unless the shell UI is in use.
    fn taskbar_enforce(&self) {
        if self.taskbar_hidden {
            taskbar::hide_secondary(); // never wanted, whatever has focus
            let fg = unsafe { GetForegroundWindow() };
            if !taskbar::is_shell_ui(fg) {
                taskbar::hide_all();
            }
        }
    }

    /// Coalesce bursts of window events into one bar refresh.
    fn schedule_bar_refresh(&self) {
        if !self.bars.is_empty() {
            unsafe {
                SetTimer(self.main, BAR_TIMER, 60, None);
            }
        }
    }

    fn unregister_hotkeys(&self) {
        unsafe {
            for i in 0..9 {
                let _ = UnregisterHotKey(self.main, HK_FOCUS + i);
                let _ = UnregisterHotKey(self.main, HK_MOVE + i);
            }
            let _ = UnregisterHotKey(self.main, HK_PIN);
            let _ = UnregisterHotKey(self.main, HK_OVERVIEW);
            let _ = UnregisterHotKey(self.main, HK_NEXT);
            let _ = UnregisterHotKey(self.main, HK_PREV);
        }
        plugins::unregister_hotkeys(self.main);
    }

    /// Register shortcuts from the config; returns the ones another app already owns.
    fn register_hotkeys(&self) -> Vec<String> {
        let c = &self.config;
        let mut failed = Vec::new();
        unsafe {
            for i in 0..MAX_WS as u32 {
                let vk = 0x31 + i; // '1'..
                if RegisterHotKey(self.main, HK_FOCUS + i as i32, c.switch | MOD_NOREPEAT, vk).is_err() {
                    failed.push(format!("{}+{}", c.switch_text, i + 1));
                }
                if RegisterHotKey(self.main, HK_MOVE + i as i32, c.move_ | MOD_NOREPEAT, vk).is_err() {
                    failed.push(format!("{}+{}", c.move_text, i + 1));
                }
            }
            if RegisterHotKey(self.main, HK_PIN, c.pin.mods | MOD_NOREPEAT, c.pin.vk).is_err() {
                failed.push(format!("{} (pin)", c.pin.text));
            }
            if RegisterHotKey(self.main, HK_OVERVIEW, c.overview.mods | MOD_NOREPEAT, c.overview.vk).is_err() {
                failed.push(format!("{} (overview)", c.overview.text));
            }
            if RegisterHotKey(self.main, HK_NEXT, c.next.mods | MOD_NOREPEAT, c.next.vk).is_err() {
                failed.push(format!("{} (next)", c.next.text));
            }
            if RegisterHotKey(self.main, HK_PREV, c.prev.mods | MOD_NOREPEAT, c.prev.vk).is_err() {
                failed.push(format!("{} (previous)", c.prev.text));
            }
        }
        failed.extend(plugins::register_hotkeys(self.main));
        failed
    }

    /// Re-read config.ini and apply it. Returns problems to report.
    fn reload_config(&mut self) -> Vec<String> {
        let new = config::load();
        self.apply_config(new)
    }

    /// Apply a config (from file or the Settings window). Returns problems to report.
    /// Optional integrations (Settings > Integrations): start or stop each to match the config.
    fn integrations_apply(&mut self) {
        plugins::apply(&self.config.plugins, self.main);
        winkey::set_enabled(self.config.win_key_start, self.main);
    }

    fn apply_config(&mut self, new: config::Config) -> Vec<String> {
        let old_edge = self.config.bar_edge;
        let mut problems: Vec<String> = new.errors.iter().map(|e| format!("Not understood, ignored: {e}")).collect();
        self.unregister_hotkeys();
        self.config = new;
        // Bar moved to the other edge: rebuild it there.
        if !self.bars.is_empty() && self.config.bar_edge != old_edge {
            self.taskbar_restore();
            self.bars_destroy();
        }
        if self.config.bar && self.bars.is_empty() {
            self.bars_create();
        } else if !self.config.bar && !self.bars.is_empty() {
            self.taskbar_restore();
            self.bars_destroy();
        }
        self.taskbar_apply();
        self.tray_apply();
        self.integrations_apply();
        // Bar items may have been switched on or off (memory meter…): lay the bar out again.
        self.bars_refresh();
        let failed = self.register_hotkeys();
        if !failed.is_empty() {
            problems.push(format!("These shortcuts are used by another app and won't work: {}", failed.join(", ")));
        }
        problems
    }

    /// Give focus to something on monitor `m` after its windows went away.
    fn focus_empty(&self, m: usize) {
        unsafe {
            let _ = SetForegroundWindow(GetShellWindow());
            // Keep "the monitor you're on" pointing here: move the mouse if it's elsewhere.
            if win::monitor_name_at_cursor().as_deref() != Some(self.mons[m].name.as_str()) {
                let r = self.monitors[m].work;
                let _ = SetCursorPos((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            }
        }
    }

    fn switch_to(&mut self, m: usize, target: usize, focus: Option<HWND>) {
        // Not there (Alt+N past the last one): nothing.
        if target >= self.count(m) {
            return;
        }
        if target == self.mons[m].active {
            self.show_osd(m, None);
            return;
        }
        let leaving = self.visible_on(m);
        let slide = if self.config.animation > 0 && self.overview.is_none() {
            let dir = if target > self.mons[m].active { 1 } else { -1 };
            let inn: Vec<HWND> = self.mons[m].hidden[target].iter().map(|k| key_hwnd(*k)).collect();
            let name = self.mons[m].name.clone();
            let still: Vec<HWND> = win::visible_windows()
                .into_iter()
                .filter(|h| self.pinned.contains(&hwnd_key(*h)) || self.is_pinned_app(*h))
                .filter(|h| win::monitor_name_of_window(*h).as_deref() == Some(name.as_str()))
                .collect();
            anim::Slide::begin(self.monitors[m].work, dir, self.config.animation, &leaving, &inn, &still)
        } else {
            None
        };
        // Show the target first, then hide the old one: less desktop flash.
        let to_show = std::mem::take(&mut self.mons[m].hidden[target]);
        let mut first = None;
        for k in to_show {
            if let Some(h) = self.show(k) {
                if first.is_none() && unsafe { !IsIconic(h).as_bool() } {
                    first = Some(h);
                }
            }
        }
        for h in &leaving {
            if Some(*h) != focus {
                self.hide(*h);
            }
        }
        let old = self.mons[m].active;
        self.mons[m].hidden[old] = leaving.iter().filter(|h| Some(**h) != focus).map(|h| hwnd_key(*h)).collect();
        self.mons[m].active = target;
        match focus.or(first) {
            Some(h) => unsafe {
                let _ = SetForegroundWindow(h);
            },
            None => self.focus_empty(m),
        }
        if let Some(s) = slide {
            s.run();
        }
        // The workspace just left, empty: removed (Settings: remove empty workspaces).
        if self.config.remove_empty && self.mons[m].hidden[old].is_empty() && self.count(m) > 1 {
            self.mons[m].hidden.remove(old);
            if self.mons[m].active > old {
                self.mons[m].active -= 1;
            }
            self.bars_refresh();
        }
        self.save();
        self.update_tray();
        self.show_osd(m, None);
    }

    fn move_focused(&mut self, target: usize) {
        let fg = unsafe { GetForegroundWindow() };
        if !win::is_manageable(fg, false) {
            return;
        }
        let Some(m) = win::monitor_name_of_window(fg).and_then(|n| self.mon_index(&n)) else { return };
        if target == self.mons[m].active {
            self.show_osd(m, None);
            return;
        }
        // One past the last: a new workspace for it.
        if target == self.count(m) && self.ensure_ws(m, target + 1) {
            self.bars_refresh();
        }
        if target >= self.count(m) {
            return;
        }
        let k = hwnd_key(fg);
        self.pinned.remove(&k);
        self.hide(fg);
        self.mons[m].hidden[target].insert(0, k);
        match self.visible_on(m).into_iter().find(|h| *h != fg) {
            Some(h) => unsafe {
                let _ = SetForegroundWindow(h);
            },
            None => self.focus_empty(m),
        }
        self.save();
        self.show_osd(m, Some(format!("Moved window to workspace {}", target + 1)));
    }

    fn toggle_pin(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        if !win::is_manageable(fg, false) {
            return;
        }
        let k = hwnd_key(fg);
        let pinned = if self.pinned.remove(&k) { false } else { self.pinned.insert(k) };
        self.save();
        let m = self.current_mon();
        self.show_osd(m, Some(if pinned { "Pinned: shown on every workspace".into() } else { "Unpinned".into() }));
    }

    /// Move window `k` from (monitor, workspace) to another, possibly on another monitor.
    fn move_window(&mut self, k: isize, from: (usize, usize), to: (usize, usize)) {
        if from == to || from.0 >= self.mons.len() || to.0 >= self.mons.len() {
            return;
        }
        let h = key_hwnd(k);
        if unsafe { !IsWindow(h).as_bool() } {
            return;
        }
        self.pinned.remove(&k);
        let was_visible = from.1 == self.mons[from.0].active;
        if !was_visible {
            self.mons[from.0].hidden[from.1].retain(|x| *x != k);
        }
        if from.0 != to.0 {
            self.reposition(h, from.0, to.0, was_visible);
        }
        let target_visible = to.1 == self.mons[to.0].active;
        match (was_visible, target_visible) {
            (true, false) => {
                self.hide(h);
                self.mons[to.0].hidden[to.1].insert(0, k);
            }
            (false, true) => {
                self.show(k);
            }
            (false, false) => self.mons[to.0].hidden[to.1].insert(0, k),
            (true, true) => {}
        }
        self.save();
        self.update_tray();
    }

    /// Place a window on another monitor at the same relative spot, keeping its size
    /// (clamped) and maximized/minimized state.
    fn reposition(&mut self, h: HWND, from: usize, to: usize, visible: bool) {
        // Windows hidden with SW_HIDE would reappear if we changed their placement.
        if !visible && self.methods.get(&hwnd_key(h)) == Some(&Method::Hide) {
            return;
        }
        let a = self.monitors[from].work;
        let b = self.monitors[to].work;
        // rcNormalPosition is in "workspace" coordinates: screen minus the primary work-area offset.
        let off = self
            .monitors
            .iter()
            .find(|m| m.rect.left == 0 && m.rect.top == 0)
            .map(|m| (m.work.left - m.rect.left, m.work.top - m.rect.top))
            .unwrap_or((0, 0));
        unsafe {
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_err() {
                return;
            }
            let r = wp.rcNormalPosition;
            let (sl, st) = (r.left + off.0, r.top + off.1);
            let w = (r.right - r.left).min(b.right - b.left);
            let ht = (r.bottom - r.top).min(b.bottom - b.top);
            let nl = b.left + (sl - a.left).clamp(0, (b.right - b.left - w).max(0));
            let nt = b.top + (st - a.top).clamp(0, (b.bottom - b.top - ht).max(0));
            wp.rcNormalPosition = RECT { left: nl - off.0, top: nt - off.1, right: nl - off.0 + w, bottom: nt - off.1 + ht };
            wp.showCmd = match SHOW_WINDOW_CMD(wp.showCmd as i32) {
                SW_SHOWMAXIMIZED => SW_SHOWMAXIMIZED.0 as u32,
                SW_SHOWMINIMIZED => SW_SHOWMINNOACTIVE.0 as u32,
                _ => SW_SHOWNOACTIVATE.0 as u32,
            };
            // Waits for the window's app: done by its worker (see foreign.rs).
            foreign::set_placement(h, wp);
        }
    }

    /// Activation of a hidden window (taskbar click, app raising itself): go to its workspace.
    fn on_foreground(&mut self, h: HWND) {
        if self.flashing.remove(&hwnd_key(h)) {
            self.schedule_bar_refresh();
        }
        self.taskbar_enforce();
        self.focus_mouse_mon = win::monitor_name_at_cursor();
        let k = hwnd_key(h);
        let found = self.mons.iter().enumerate().find_map(|(mi, ms)| {
            ms.hidden.iter().position(|ws| ws.contains(&k)).map(|wi| (mi, wi))
        });
        if let Some((m, w)) = found {
            self.switch_to(m, w, None);
            unsafe {
                let _ = SetForegroundWindow(h);
            }
        }
    }

    fn save_layout(&self) {
        if self.layout_frozen {
            return;
        }
        let mut l = layout::Layout::default();
        let entry = |mon: &str, ws: Option<usize>, k: isize| {
            let h = key_hwnd(k);
            layout::Entry {
                mon: mon.to_string(),
                ws,
                hwnd: k,
                exe: overview::app_name(h),
                class: win::class_name(h),
                title: win::title(h),
            }
        };
        for ms in &self.mons {
            l.active.push((ms.name.clone(), ms.active));
            l.counts.push((ms.name.clone(), ms.hidden.len().max(1)));
            for (w, list) in ms.hidden.iter().enumerate() {
                for k in list {
                    l.entries.push(entry(&ms.name, Some(w), *k));
                }
            }
        }
        for k in &self.pinned {
            let h = key_hwnd(*k);
            if unsafe { IsWindow(h).as_bool() } {
                if let Some(mon) = win::monitor_name_of_window(h) {
                    l.entries.push(entry(&mon, None, *k));
                }
            }
        }
        layout::save(&l);
    }

    /// Put windows back on the workspaces recorded in `l` (all windows are visible now).
    fn apply_layout(&mut self, l: layout::Layout) {
        for (name, n) in &l.counts {
            if let Some(m) = self.mon_index(name) {
                self.ensure_ws(m, (*n).max(1));
            }
        }
        for (name, a) in &l.active {
            if let Some(m) = self.mon_index(name) {
                if self.ensure_ws(m, a + 1) {
                    self.mons[m].active = *a;
                }
            }
        }
        let candidates = win::visible_windows();
        let mut used: HashSet<isize> = HashSet::new();
        for e in l.entries {
            let Some(m) = self.mon_index(&e.mon) else { continue };
            let same_app = |h: HWND| overview::app_name(h) == e.exe && win::class_name(h) == e.class;
            let by_hwnd = Some(key_hwnd(e.hwnd)).filter(|h| e.hwnd != 0 && win::is_manageable(*h, false) && same_app(*h));
            let found = by_hwnd.or_else(|| {
                candidates.iter().copied().find(|h| !used.contains(&hwnd_key(*h)) && same_app(*h) && win::title(*h) == e.title)
            });
            let Some(h) = found else { continue };
            let k = hwnd_key(h);
            if !used.insert(k) {
                continue;
            }
            if let Some(cur) = win::monitor_name_of_window(h).and_then(|n| self.mon_index(&n)) {
                if cur != m {
                    self.reposition(h, cur, m, true);
                }
            }
            match e.ws {
                None => {
                    self.pinned.insert(k);
                }
                Some(w) if self.ensure_ws(m, w + 1) && w != self.mons[m].active => {
                    self.hide(h);
                    self.mons[m].hidden[w].push(k);
                }
                _ => {}
            }
        }
        self.save();
        self.update_tray();
    }

    fn reveal_all(&mut self) {
        let keys: Vec<isize> = self.mons.iter_mut().flat_map(|ms| ms.hidden.iter_mut().flat_map(std::mem::take)).collect();
        for k in keys {
            self.show(k);
        }
        for ms in &mut self.mons {
            ms.active = 0;
        }
        self.methods.clear();
        self.save();
        self.update_tray();
    }

    fn save(&mut self) {
        self.prune();
        let mut out = String::new();
        let mut list = Vec::new();
        for ms in &self.mons {
            for ws in &ms.hidden {
                for k in ws {
                    let m = *self.methods.get(k).unwrap_or(&Method::Cloak);
                    out.push_str(&format!("{} {}\n", k, if m == Method::Hide { "H" } else { "C" }));
                    list.push((*k, m));
                }
            }
        }
        let path = state_path();
        if list.is_empty() {
            let _ = std::fs::remove_file(&path);
        } else {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, out);
        }
        *PANIC_LIST.lock().unwrap_or_else(|e| e.into_inner()) = list;
        self.save_layout();
    }

    fn counts(&self, m: usize) -> Vec<usize> {
        (0..self.count(m))
            .map(|w| if w == self.mons[m].active { self.visible_on(m).len() } else { self.mons[m].hidden[w].len() })
            .collect()
    }

    fn show_osd(&mut self, m: usize, note: Option<String>) {
        let labels = monitor_labels(self.mons.len());
        self.osd_model = ui::OsdModel {
            label: note.unwrap_or_else(|| labels[m].to_string()),
            active: self.mons[m].active,
            counts: self.counts(m),
        };
        let mon = &self.monitors[m];
        unsafe {
            let mut dpi_x = 96;
            let mut dpi_y = 96;
            let hm = MonitorFromWindow(self.main, MONITOR_DEFAULTTONEAREST);
            let _ = hm; // fall back to 96 if the monitor lookup below fails
            let pt = POINT { x: (mon.rect.left + mon.rect.right) / 2, y: (mon.rect.top + mon.rect.bottom) / 2 };
            let hm = windows::Win32::Graphics::Gdi::MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            self.osd_scale = dpi_x as f32 / 96.0;
            let l = ui::osd_layout(self.count(m), self.osd_scale);
            let x = (mon.work.left + mon.work.right - l.w) / 2;
            let y = mon.work.top + (mon.work.bottom - mon.work.top) * 2 / 3 - l.h / 2;
            let rgn = CreateRoundRectRgn(0, 0, l.w + 1, l.h + 1, (14.0 * self.osd_scale) as i32, (14.0 * self.osd_scale) as i32);
            let _ = SetWindowPos(self.osd, HWND_TOPMOST, x, y, l.w, l.h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            SetWindowRgn(self.osd, rgn, true);
            let _ = InvalidateRect(self.osd, None, true);
            SetTimer(self.osd, OSD_TIMER, OSD_MS, None);
        }
    }

    fn tray_text(&self) -> (String, String) {
        let labels = monitor_labels(self.mons.len());
        let icon: String = self.mons.iter().take(3).map(|m| (m.active + 1).to_string()).collect();
        let tip = self
            .mons
            .iter()
            .enumerate()
            .map(|(i, m)| format!("{}: {}", labels[i].replace(" monitor", ""), m.active + 1))
            .collect::<Vec<_>>()
            .join(" · ");
        (icon, format!("LastDesk — {tip}"))
    }

    fn update_tray(&mut self) {
        let (text, tip) = self.tray_text();
        let icon = ui::make_tray_icon(&text);
        let mut nid = tray_data(self.main);
        nid.uFlags = NIF_ICON | NIF_TIP;
        nid.hIcon = icon;
        copy_wide(&mut nid.szTip, &tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            if !self.tray_icon.is_invalid() {
                let _ = DestroyIcon(self.tray_icon);
            }
        }
        self.tray_icon = icon;
    }

    fn add_tray(&mut self) {
        let mut nid = tray_data(self.main);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        let (text, tip) = self.tray_text();
        self.tray_icon = ui::make_tray_icon(&text);
        nid.hIcon = self.tray_icon;
        copy_wide(&mut nid.szTip, &tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }
}

/// A Windows notification from LastDesk's tray icon.
fn notify_balloon(hwnd: HWND, title: &str, text: &str) {
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_WARNING;
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, text);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// The same as a plain notice (a plugin's: saved, copied…), not a warning.
fn notify_info(hwnd: HWND, title: &str, text: &str) {
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = NIIF_INFO;
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, text);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() }
}

static PANIC_LIST: std::sync::Mutex<Vec<(isize, Method)>> = std::sync::Mutex::new(Vec::new());

// ---------- autostart ----------

fn autostart_enabled() -> bool {
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME, RRF_RT_REG_SZ, None, None, None).is_ok()
    }
}

fn set_autostart(on: bool) {
    unsafe {
        if on {
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            let v = wide(&format!("\"{exe}\""));
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME, REG_SZ.0, Some(bytes.as_ptr() as *const _), bytes.len() as u32);
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME);
        }
    }
}

// ---------- tray menu ----------

enum MenuAction {
    Go(usize, usize, Option<isize>),
    Overview,
    RevealAll,
    Settings,
    EditConfig,
    ReloadConfig,
    Autostart(bool),
    DrivesHome,
    DrivesEdit,
    DrivesCreate,
    Exit,
}

pub(crate) fn message(text: &str, warn: bool) {
    let w = wide(text);
    unsafe {
        MessageBoxW(None, PCWSTR(w.as_ptr()), w!("LastDesk"), MB_OK | if warn { MB_ICONWARNING } else { MB_ICONINFORMATION });
    }
}

/// One entry of the tray / bar menu: an item (greyed if it has no action), a separator, or a
/// submenu.
enum MenuNode {
    Item(String, Option<MenuAction>, bool),
    Sep,
    Sub(String, Vec<MenuNode>, bool),
}

fn menu_item(label: impl Into<String>, action: MenuAction) -> MenuNode {
    MenuNode::Item(label.into(), Some(action), false)
}

/// Create the Win32 menu for `nodes`; actions go into `actions`, command id = index + 1.
unsafe fn build_menu(nodes: Vec<MenuNode>, actions: &mut Vec<MenuAction>) -> HMENU {
    let menu = CreatePopupMenu().unwrap_or_default();
    for n in nodes {
        match n {
            MenuNode::Sep => {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            MenuNode::Item(label, action, checked) => {
                let mut flags = MF_STRING;
                if checked {
                    flags |= MF_CHECKED;
                }
                let id = match action {
                    Some(a) => {
                        actions.push(a);
                        actions.len()
                    }
                    None => {
                        flags |= MF_GRAYED;
                        0
                    }
                };
                let w = wide(&label);
                let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
            }
            MenuNode::Sub(label, children, checked) => {
                let sub = build_menu(children, actions);
                let w = wide(&label);
                let _ = AppendMenuW(menu, MF_POPUP | if checked { MF_CHECKED } else { MF_UNCHECKED }, sub.0 as usize, PCWSTR(w.as_ptr()));
            }
        }
    }
    menu
}

pub(crate) fn show_menu(hwnd: HWND) {
    // Build the model while borrowed, then run the (message-pumping) menu without a borrow.
    let Some(nodes) = with_app(|app| {
        app.prune();
        let labels = monitor_labels(app.mons.len());
        let mut top: Vec<MenuNode> = Vec::new();
        // One submenu per monitor; inside, its workspaces; a workspace with windows is a
        // submenu of its own (switch to it, or jump straight to one of its windows).
        for m in 0..app.mons.len() {
            let visible = app.visible_on(m);
            let active = app.mons[m].active;
            let mut ws_nodes = Vec::new();
            for w in 0..app.count(m) {
                let wins: Vec<isize> = if w == active { visible.iter().map(|h| hwnd_key(*h)).collect() } else { app.mons[m].hidden[w].clone() };
                if wins.is_empty() {
                    ws_nodes.push(MenuNode::Item(format!("Workspace {}  (empty)", w + 1), Some(MenuAction::Go(m, w, None)), w == active));
                    continue;
                }
                let mut items = vec![menu_item(format!("Switch to workspace {}", w + 1), MenuAction::Go(m, w, None)), MenuNode::Sep];
                for k in &wins {
                    let mut t = win::title(key_hwnd(*k));
                    if t.chars().count() > 60 {
                        t = t.chars().take(57).collect::<String>() + "…";
                    }
                    items.push(menu_item(t.replace('&', "&&"), MenuAction::Go(m, w, Some(*k))));
                }
                let count = if wins.len() == 1 { "1 window".to_string() } else { format!("{} windows", wins.len()) };
                ws_nodes.push(MenuNode::Sub(format!("Workspace {}  ({count})", w + 1), items, w == active));
            }
            top.push(MenuNode::Sub(format!("{}  ·  workspace {}", labels[m], active + 1), ws_nodes, false));
        }
        top.push(MenuNode::Sep);
        top.push(menu_item("Overview  (Alt+`)", MenuAction::Overview));
        top.push(menu_item("Show all windows (reset)", MenuAction::RevealAll));
        top.push(MenuNode::Sep);
        // Network drives (home / away paths).
        match netdrives::summary() {
            Some((place, drives)) => {
                let where_ = match place {
                    netdrives::Place::Home => "at home",
                    netdrives::Place::Away => "away from home",
                    netdrives::Place::Offline => "offline",
                };
                let mut items: Vec<MenuNode> = drives.into_iter().map(|(line, _)| MenuNode::Item(line.replace('&', "&&"), None, false)).collect();
                items.push(MenuNode::Sep);
                if place == netdrives::Place::Away {
                    items.push(menu_item("This network is home", MenuAction::DrivesHome));
                }
                items.push(menu_item("Edit network drives…", MenuAction::DrivesEdit));
                top.push(MenuNode::Sub(format!("Network drives: {where_}"), items, false));
            }
            None => top.push(MenuNode::Sub("Network drives".into(), vec![menu_item("Set up (home / away paths)…", MenuAction::DrivesCreate)], false)),
        }
        top.push(MenuNode::Sep);
        top.push(menu_item("Settings…", MenuAction::Settings));
        top.push(MenuNode::Sub("Advanced".into(), vec![menu_item("Edit config file…", MenuAction::EditConfig), menu_item("Reload config", MenuAction::ReloadConfig)], false));
        let auto = autostart_enabled();
        top.push(MenuNode::Item("Start with Windows".into(), Some(MenuAction::Autostart(!auto)), auto));
        top.push(menu_item("Exit (shows all windows)", MenuAction::Exit));
        top
    }) else { return };

    unsafe {
        let mut actions: Vec<MenuAction> = Vec::new();
        let menu = build_menu(nodes, &mut actions);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu); // also destroys the submenus
        let idx = cmd.0 as usize;
        if idx == 0 || idx > actions.len() {
            return;
        }
        match Some(&actions[idx - 1]) {
            Some(MenuAction::Go(m, w, k)) => {
                with_app(|app| {
                    let target = k.map(key_hwnd);
                    if *w == app.mons[*m].active {
                        if let Some(h) = target {
                            let _ = SetForegroundWindow(h);
                        }
                        app.show_osd(*m, None);
                    } else {
                        app.switch_to(*m, *w, None);
                        if let Some(h) = target {
                            let _ = SetForegroundWindow(h);
                        }
                    }
                });
            }
            Some(MenuAction::Overview) => {
                with_app(|app| app.overview_open());
            }
            Some(MenuAction::RevealAll) => {
                with_app(|app| app.reveal_all());
            }
            Some(MenuAction::Settings) => settings::open(),
            Some(MenuAction::EditConfig) => {
                let p = wide(&config::path().display().to_string());
                ShellExecuteW(None, w!("open"), w!("notepad.exe"), PCWSTR(p.as_ptr()), None, SW_SHOWNORMAL);
            }
            Some(MenuAction::ReloadConfig) => {
                // Report outside the borrow: MessageBox pumps messages.
                if let Some(problems) = with_app(|app| app.reload_config()) {
                    if problems.is_empty() {
                        with_app(|app| {
                            let m = app.current_mon();
                            app.show_osd(m, Some("Config reloaded".into()));
                        });
                    } else {
                        message(&problems.join("\n"), true);
                    }
                }
            }
            Some(MenuAction::Autostart(on)) => set_autostart(*on),
            Some(MenuAction::DrivesHome) => {
                if let Err(e) = netdrives::mark_home() {
                    message(&e, true);
                }
            }
            Some(MenuAction::DrivesCreate) | Some(MenuAction::DrivesEdit) => {
                if matches!(actions[idx - 1], MenuAction::DrivesCreate) {
                    if let Err(e) = netdrives::create_from_current() {
                        message(&format!("Couldn't create drives.ini: {e}"), true);
                        return;
                    }
                }
                let p = wide(&netdrives::path().display().to_string());
                ShellExecuteW(None, w!("open"), w!("notepad.exe"), PCWSTR(p.as_ptr()), None, SW_SHOWNORMAL);
            }
            Some(MenuAction::Exit) => {
                // Asked first: it sits next to everyday items and a slip quits the bar.
                let answer = MessageBoxW(
                    hwnd,
                    w!("Exit LastDesk?\n\nAll windows are shown again and the Windows taskbar comes back."),
                    w!("LastDesk"),
                    MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND,
                );
                if answer == IDYES {
                    let _ = DestroyWindow(hwnd);
                }
            }
            None => {}
        }
    }
}

// ---------- window procedures ----------

/// Send an unassigned key while Alt is held so releasing Alt doesn't open app menus.
fn mask_alt() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    unsafe {
        SendInput(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)], std::mem::size_of::<INPUT>() as i32);
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let _in = hang::enter("main window", msg);
    match msg {
        WM_HOTKEY => {
            mask_alt();
            let id = wp.0 as i32;
            if (plugins::HK_BASE..plugins::HK_BASE + 100).contains(&id) {
                let work = with_app(|app| app.monitors.get(app.current_mon()).map(|m| m.work)).flatten().unwrap_or_default();
                plugins::hotkey(id, work);
                return LRESULT(0);
            }
            with_app(|app| {
                if id == HK_OVERVIEW {
                    app.overview_toggle();
                    return;
                }
                app.overview_close();
                if (HK_FOCUS..HK_FOCUS + MAX_WS as i32).contains(&id) {
                    let m = app.current_mon();
                    app.switch_to(m, (id - HK_FOCUS) as usize, None);
                } else if (HK_MOVE..HK_MOVE + MAX_WS as i32).contains(&id) {
                    app.move_focused((id - HK_MOVE) as usize);
                } else if id == HK_PIN {
                    app.toggle_pin();
                } else if id == HK_NEXT || id == HK_PREV {
                    // Step one workspace, stopping at the ends (like Windows' desktops).
                    let m = app.current_mon();
                    let a = app.mons[m].active;
                    let t = if id == HK_NEXT { (a + 1).min(app.count(m) - 1) } else { a.saturating_sub(1) };
                    app.switch_to(m, t, None);
                }
            });
            LRESULT(0)
        }
        WM_OPEN_SETTINGS => {
            settings::open();
            LRESULT(0)
        }
        WM_TRAY => {
            let ev = (lp.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                show_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_HIDDEN_PLAIN => {
            let k = lp.0;
            with_app(|app| {
                if app.mons.iter().any(|ms| ms.hidden.iter().any(|ws| ws.contains(&k))) {
                    app.methods.insert(k, Method::Hide);
                    app.save();
                }
            });
            LRESULT(0)
        }
        WM_REFRESH_BARS => {
            SetTimer(hwnd, BAR_TIMER, 60, None);
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            // Explorer may show its taskbars again after a settings / policy change: check
            // once it has settled (the clock timer would catch it too, but later).
            SetTimer(hwnd, TASKBAR_TIMER, 1500, None);
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_TIMER if wp.0 == TASKBAR_TIMER => {
            let _ = KillTimer(hwnd, TASKBAR_TIMER);
            with_app(|app| app.taskbar_enforce());
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            // Monitors changed: show everything, then re-apply the remembered layout to
            // whatever monitors exist now (a reconnected monitor gets its workspaces back).
            with_app(|app| {
                hang::step("monitors changed: close overview, remove bars");
                app.overview_close();
                app.bars_destroy();
                let saved = layout::load();
                app.layout_frozen = true;
                hang::step("monitors changed: show all windows");
                app.reveal_all();
                hang::step("monitors changed: read monitors");
                app.rebuild_monitors();
                app.layout_frozen = false;
                hang::step("monitors changed: restore layout");
                app.apply_layout(saved);
                hang::step("monitors changed: create bars");
                app.bars_create();
                hang::step("monitors changed: hide Windows taskbar");
                app.taskbar_enforce();
                hang::step("monitors changed: done");
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == BAR_TIMER => {
            let _ = KillTimer(hwnd, BAR_TIMER);
            with_app(|app| {
                app.bars_refresh();
                app.taskbar_enforce();
                app.bars_fullscreen_check();
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == FS_TIMER => {
            let _ = KillTimer(hwnd, FS_TIMER);
            with_app(|app| {
                app.recheck_launched();
                app.bars_fullscreen_check();
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TRAY_TIMER => {
            tray::maintain();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == PLACE_TIMER => {
            let _ = KillTimer(hwnd, PLACE_TIMER);
            with_app(|app| {
                app.bars_place_all();
                app.taskbar_enforce();
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == KBD_TIMER => {
            if keyboard::shown_changed() {
                with_app(|app| app.bars_refresh());
            } else if keyboard::refresh() {
                with_app(|app| app.bars_status_changed());
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == CLOCK_TIMER => {
            with_app(|app| {
                app.taskbar_enforce();
                if !app.bars.is_empty() {
                    app.status.refresh_audio();
                    app.status.refresh_net();
                    app.bars_ensure_work_areas();
                }
                for b in &app.bars {
                    let _ = InvalidateRect(b.hwnd, None, false);
                }
            });
            LRESULT(0)
        }
        winkey::WM_WINKEY => {
            with_app(|app| app.start_follow());
            LRESULT(0)
        }
        status::WM_STATUS => {
            if wp.0 == plugins::STATUS_PLUGINS {
                with_app(|app| {
                    for (title, text, warning) in plugins::take_notices() {
                        if warning {
                            notify_balloon(app.main, &title, &text);
                        } else {
                            notify_info(app.main, &title, &text);
                        }
                    }
                    // Opened as a pinned web app would be: a browser window already showing it comes forward.
                    for target in plugins::take_opens() {
                        launcher::open(&config::Launcher { name: String::new(), target, icon: String::new() });
                    }
                    if plugins::hotkeys_changed() {
                        let failed = plugins::register_hotkeys(app.main);
                        if !failed.is_empty() {
                            notify_balloon(app.main, "LastDesk", &format!("These shortcuts are used by another app and won't work: {}", failed.join(", ")));
                        }
                    }
                    app.bars_refresh(); // an item may have appeared or gone
                    app.bars_status_changed();
                });
                return LRESULT(0);
            }
            with_app(|app| {
                if wp.0 == status::STATUS_NET {
                    netdrives::schedule_check(); // joined another network? (debounced, off the UI thread)
                }
                if wp.0 == status::STATUS_NET && !app.status.refresh_net() {
                    return;
                }
                if wp.0 == status::STATUS_PRIVACY {
                    if app.status.refresh_privacy() {
                        trace(&format!("privacy mic={:?} cam={:?}", app.status.mic, app.status.cam));
                        app.bars_refresh(); // icons appear/disappear: re-layout
                        app.bars_status_changed();
                    }
                    return;
                }
                app.bars_status_changed();
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == RULE_TIMER => {
            let _ = KillTimer(hwnd, RULE_TIMER);
            with_app(|app| app.run_pending_rules());
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_CLOSE => {
            trace("main window: WM_CLOSE");
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_ENDSESSION => {
            trace(&format!("main window: WM_ENDSESSION wp={} lp={:#x}", wp.0, lp.0));
            if wp.0 != 0 {
                guard::mark_clean_exit(); // signing out / shutting down: don't restart
            }
            // Logging off / shutting down: keep the layout for next time.
            with_app(|app| {
                app.taskbar_restore();
                app.layout_frozen = true;
                app.reveal_all();
            });
            // The windows are shown by their workers: let them finish (an app that doesn't answer
            // in time is left to it; LastDesk mustn't hang on the way out either).
            foreign::flush(std::time::Duration::from_secs(5));
            LRESULT(0)
        }
        WM_DESTROY => {
            trace("main window: WM_DESTROY");
            guard::mark_clean_exit();
            plugins::stop_all();
            tray::destroy();
            with_app(|app| {
                app.taskbar_restore();
                app.bars_destroy();
                app.layout_frozen = true;
                app.reveal_all();
                let nid = tray_data(app.main);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            });
            // The windows are shown by their workers: let them finish (an app that doesn't answer
            // in time is left to it; LastDesk mustn't hang on the way out either).
            foreign::flush(std::time::Duration::from_secs(5));
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => {
            let sh = with_app(|a| a.shell_hook).unwrap_or(0);
            if sh != 0 && msg == sh {
                // HSHELL_FLASH: a window asks for attention (chat message, finished task…).
                const HSHELL_FLASH: usize = 0x8006;
                if wp.0 == HSHELL_FLASH && lp.0 != 0 && GetForegroundWindow().0 as isize != lp.0 {
                    trace(&format!("flash {:#x}", lp.0));
                    with_app(|app| {
                        if app.flashing.insert(lp.0) {
                            app.schedule_bar_refresh();
                        }
                    });
                }
                return LRESULT(0);
            }
            let tc = with_app(|a| a.taskbar_created).unwrap_or(0);
            if tc != 0 && msg == tc {
                with_app(|app| {
                    app.add_tray();
                    // Explorer restarted: its taskbar is back, hide it again.
                    if app.taskbar_hidden {
                        taskbar::hide_all();
                        app.bars_place_all();
                    }
                });
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

unsafe extern "system" fn osd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            with_app(|app| ui::paint_osd(hdc, &app.osd_model, app.osd_scale));
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            let _ = KillTimer(hwnd, OSD_TIMER);
            let _ = ShowWindow(hwnd, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe extern "system" fn win_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, id_object: i32, id_child: i32, _: u32, _: u32) {
    if id_object != OBJID_WINDOW.0 || hwnd.is_invalid() {
        return;
    }
    let _in = hang::enter("window event", event);
    if event == EVENT_SYSTEM_FOREGROUND {
        let root = GetAncestor(hwnd, GA_ROOT);
        with_app(|app| app.on_foreground(if root.is_invalid() { hwnd } else { root }));
        with_app(|app| app.schedule_bar_refresh());
        return;
    }
    if id_child != CHILDID_SELF as i32 {
        return;
    }
    if event == EVENT_OBJECT_SHOW {
        with_app(|app| app.on_show(hwnd));
    }
    if event == EVENT_SYSTEM_MOVESIZEEND {
        // The user moved it themselves: stop holding it on the launch monitor.
        let k = hwnd_key(hwnd);
        with_app(|app| app.launched.retain(|(x, _, _)| *x != k));
    }
    if event == EVENT_OBJECT_UNCLOAKED && win::class_name(hwnd) == "Windows.UI.Core.CoreWindow" {
        // Start or Search opened (bar button or Win key): apps launched from it should
        // open on the monitor it's on.
        let t = win::title(hwnd);
        if t == "Start" || t == "Search" {
            with_app(|app| {
                if let Some(m) = win::monitor_name_of_window(hwnd).and_then(|n| app.mon_index(&n)) {
                    app.note_start_opened(m);
                }
            });
        }
    }
    with_app(|app| app.schedule_bar_refresh());
}

/// A top-level window moved or resized (e.g. F11 fullscreen, which sends no move/size-end):
/// re-check fullscreen soon. Only arms a timer, so the flood of these events stays cheap.
unsafe extern "system" fn location_event(_: HWINEVENTHOOK, _: u32, hwnd: HWND, id_object: i32, id_child: i32, _: u32, _: u32) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || hwnd.is_invalid() {
        return;
    }
    if GetAncestor(hwnd, GA_ROOT) != hwnd {
        return;
    }
    let main = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if main != 0 {
        SetTimer(HWND(main as *mut _), FS_TIMER, 120, None);
    }
}

static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[allow(non_snake_case)]
fn MAIN_HWND_get() -> HWND {
    HWND(MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed) as *mut _)
}

pub(crate) fn trace(s: &str) {
    if std::env::var_os("LASTDESK_TRACE").is_some() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("lastdesk-trace.txt")) {
            let _ = writeln!(f, "{s}");
        }
    }
}

/// Dark popup menus: uxtheme's SetPreferredAppMode (ordinal 135, ForceDark = 2) and
/// FlushMenuThemes (136). Undocumented but stable since Windows 10 1903; skipped if missing.
fn enable_dark_menus() {
    use windows::core::PCSTR;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        if let Some(f) = GetProcAddress(ux, PCSTR(135 as *const u8)) {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set_mode(2);
        }
        if let Some(f) = GetProcAddress(ux, PCSTR(136 as *const u8)) {
            let flush: unsafe extern "system" fn() = std::mem::transmute(f);
            flush();
        }
    }
}

fn main() {
    // Watchdog mode (started by LastDesk itself): wait for that process, restart it if needed.
    let args: Vec<String> = std::env::args().collect();
    // Elevated helper for Settings > Windows tweaks: apply one change and exit.
    if let Some(i) = args.iter().position(|a| a == "--tweak") {
        tweaks::run_elevated(&args[i + 1..]);
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--guard") {
        if let Some(pid) = args.get(i + 1).and_then(|p| p.parse().ok()) {
            guard::run(pid);
        }
        return;
    }
    enable_dark_menus();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _mutex = CreateMutexW(None, true, w!("Local\\lastdesk-single-instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if std::env::args().any(|a| a == "--settings") {
                if let Ok(h) = FindWindowW(w!("LastDeskMain"), None) {
                    let _ = PostMessageW(h, WM_OPEN_SETTINGS, WPARAM(0), LPARAM(0));
                }
                return;
            }
            MessageBoxW(None, w!("LastDesk is already running (see the tray)."), w!("LastDesk"), MB_OK | MB_ICONINFORMATION);
            return;
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        trace("com");
        recover_from_file();
        taskbar::recover();
        trace("recovered");

        // On panic: restore every hidden window before the process dies.
        std::panic::set_hook(Box::new(|info| {
            let log = state_path().with_file_name("crash.log");
            if let Some(dir) = log.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&log, format!("{info}\n{}", std::backtrace::Backtrace::force_capture()));
            tray::destroy();
            taskbar::restore_if_hidden();
            let c = Cloaker::new();
            for (k, m) in PANIC_LIST.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                c.show(key_hwnd(*k), *m);
            }
            let _ = std::fs::remove_file(state_path());
        }));

        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let main_class = WNDCLASSW { lpfnWndProc: Some(main_proc), hInstance: hinst, lpszClassName: w!("LastDeskMain"), ..Default::default() };
        RegisterClassW(&main_class);
        let osd_class = WNDCLASSW {
            lpfnWndProc: Some(osd_proc),
            hInstance: hinst,
            lpszClassName: w!("LastDeskOSD"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&osd_class);
        let overview_class = WNDCLASSW {
            lpfnWndProc: Some(overview::overview_proc),
            hInstance: hinst,
            lpszClassName: overview::CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&overview_class);
        let bar_class = WNDCLASSW {
            lpfnWndProc: Some(bar::bar_proc),
            hInstance: hinst,
            lpszClassName: bar::CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            style: CS_DBLCLKS,
            ..Default::default()
        };
        RegisterClassW(&bar_class);
        let settings_class = WNDCLASSW {
            lpfnWndProc: Some(settings::settings_proc),
            hInstance: hinst,
            lpszClassName: settings::CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&settings_class);
        let ctl_class = WNDCLASSW {
            lpfnWndProc: Some(settings::ctl_proc),
            hInstance: hinst,
            lpszClassName: settings::CTL_CLASS,
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&ctl_class);
        let tip_class = WNDCLASSW { lpfnWndProc: Some(bar::tip_proc), hInstance: hinst, lpszClassName: bar::TIP_CLASS, ..Default::default() };
        RegisterClassW(&tip_class);
        let preview_class = WNDCLASSW { lpfnWndProc: Some(preview::preview_proc), hInstance: hinst, lpszClassName: preview::CLASS, ..Default::default() };
        RegisterClassW(&preview_class);
        trace("classes");

        let main = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LastDeskMain"), w!("LastDesk"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, hinst, None).unwrap();
        MAIN_HWND.store(main.0 as isize, std::sync::atomic::Ordering::Relaxed);
        hang::watch(main);
        let osd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
            w!("LastDeskOSD"),
            w!("LastDesk osd"),
            WS_POPUP,
            0, 0, 10, 10,
            None, None, hinst, None,
        )
        .unwrap();
        trace("windows"); let _ = SetLayeredWindowAttributes(osd, COLORREF(0), 240, LWA_ALPHA);

        let cfg = config::load();
        let mut app = App {
            main,
            osd,
            monitors: Vec::new(),
            mons: Vec::new(),
            methods: HashMap::new(),
            pinned: HashSet::new(),
            osd_model: ui::OsdModel { label: String::new(), active: 0, counts: vec![0; 1] },
            osd_scale: 1.0,
            tray_icon: HICON::default(),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            overview: None,
            focus_mouse_mon: None,
            layout_frozen: false,
            config: cfg,
            exe_cache: RefCell::new(HashMap::new()),
            aumid_cache: RefCell::new(HashMap::new()),
            launcher_icons: Vec::new(),
            seen: HashSet::new(),
            pending: Vec::new(),
            launch: None,
            launched: Vec::new(),
            bar_rank: bar::load_rank(),
            flashing: HashSet::new(),
            shell_hook: RegisterWindowMessageW(w!("SHELLHOOK")),
            status: status::Status::new(main),
            bars: Vec::new(),
            taskbar_hidden: false,
        };
        trace("app"); app.rebuild_monitors(); trace("monitors");
        app.add_tray(); trace("tray");
        app.apply_layout(layout::load());
        trace("layout");
        app.bars_create();
        app.taskbar_apply();
        app.tray_apply();
        // Rules only apply to windows opened from now on.
        app.seen = win::visible_windows().into_iter().map(hwnd_key).collect();
        app.seen.extend(app.mons.iter().flat_map(|m| m.hidden.iter().flatten().copied()));
        let mut problems: Vec<String> = app.config.errors.iter().map(|e| format!("Config not understood, ignored: {e}")).collect();
        let failed = app.register_hotkeys();
        if !failed.is_empty() {
            problems.push(format!("These shortcuts are used by another app and won't work:\n{}", failed.join(", ")));
        }
        APP.with(|a| *a.borrow_mut() = Some(app));
        let _ = RegisterShellHookWindow(main);
        netdrives::schedule_check();
        with_app(|app| app.integrations_apply());
        guard::spawn(); // restarts LastDesk if it ever disappears unexpectedly
        if !problems.is_empty() {
            message(&problems.join("\n"), true);
        }

        trace("hotkeys");
        let _hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        // Window appear/disappear/rename/cloak/minimize/move: keep bars current, apply rules.
        let _hook_obj = SetWinEventHook(EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _hook_name = SetWinEventHook(EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _hook_cloak = SetWinEventHook(EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _hook_min = SetWinEventHook(EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _hook_move = SetWinEventHook(EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        let _hook_loc = SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(location_event), 0, 0, WINEVENT_OUTOFCONTEXT);

        trace("loop"); let mut msg = MSG::default();
        loop {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if settings::is_dialog_message(&msg) {
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // We quit only through WM_DESTROY (Exit, installer). A WM_QUIT posted by something
            // else (e.g. the shell around an Explorer restart) while the main window is still
            // there must not end LastDesk.
            if IsWindow(MAIN_HWND_get()).as_bool() {
                trace(&format!("ignored a WM_QUIT from outside (wp={})", msg.wParam.0));
                continue;
            }
            break;
        }
        trace("message loop ended");
        // Windows were restored and the state file removed in WM_DESTROY. Skip the normal
        // runtime teardown: releasing the shell COM object during process exit can hang.
        let _ = windows::Win32::System::Threading::TerminateProcess(windows::Win32::System::Threading::GetCurrentProcess(), 0);
    }
}
