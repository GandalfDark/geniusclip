//! Pauses capture while nobody can see the screen:
//! - display off: open audio streams would otherwise keep Windows from going
//!   to sleep on its own, and the GPU keeps encoding a dark screen;
//! - session locked: capture fails on the secure desktop anyway, and the
//!   pipeline would keep restarting.
//! - on battery, if the user chose so (laptops);
//! - "Only in games", while no game is on the recorded monitor (the check
//!   itself is `actions::games_gate`).
//! Capture resumes when all of that is over.
//!
//! `sys` finds out: a hidden window on Windows, logind on Linux.

use crate::state::AppState;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager};

#[cfg_attr(windows, path = "power_win.rs")]
#[cfg_attr(target_os = "linux", path = "linux/power.rs")]
mod sys;
/// Whether the PC has a battery (the setting is only shown on laptops).
pub use sys::has_battery;

static DISPLAY_OFF: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(false);
static ON_BATTERY: AtomicBool = AtomicBool::new(false);
static WAITING_FOR_GAME: AtomicBool = AtomicBool::new(false);
/// The overhead check stops capture to measure the game without it.
static CHECK: AtomicBool = AtomicBool::new(false);
static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

/// Serializes `apply` runs; each one reads the flags only once it holds this.
static APPLY: Mutex<()> = Mutex::new(());

/// Re-evaluates after the "pause on battery" setting changed.
pub fn refresh() {
    apply();
}

/// Something that pauses capture changed.
fn set(what: &AtomicBool, on: bool) {
    if what.swap(on, Ordering::Relaxed) != on {
        apply();
    }
}

fn paused_by_system(app: &AppHandle) -> bool {
    let battery = ON_BATTERY.load(Ordering::Relaxed) && app.state::<AppState>().settings.read().pause_on_battery;
    DISPLAY_OFF.load(Ordering::Relaxed) || LOCKED.load(Ordering::Relaxed) || battery
}

fn should_pause(app: &AppHandle) -> bool {
    paused_by_system(app) || WAITING_FOR_GAME.load(Ordering::Relaxed) || CHECK.load(Ordering::Relaxed)
}

/// The overhead check holds capture (see `perf`).
pub fn check_paused() -> bool {
    CHECK.load(Ordering::Relaxed)
}

/// The overhead check (`perf`) stops or resumes capture.
#[cfg(windows)]
pub fn set_check_pause(on: bool) {
    if CHECK.swap(on, Ordering::Relaxed) != on {
        apply();
    }
}

/// Whether the display, the lock or the battery pause capture ("Only in
/// games" aside), without the engine lock.
pub fn system_paused() -> bool {
    APP.get().is_some_and(paused_by_system)
}

/// Whether "Only in games" holds capture until a game shows up.
pub fn waiting_for_game() -> bool {
    WAITING_FOR_GAME.load(Ordering::Relaxed)
}

/// Serializes changes of the "waiting for a game" flag with their events, so
/// the windows get them in the order they happened.
static WAITING_LOCK: Mutex<()> = Mutex::new(());

/// "Only in games": pauses capture (and empties the replay, which then holds
/// no game any more) or lets it run again.
pub fn set_waiting_for_game(waiting: bool) {
    if store_waiting(waiting) {
        apply();
    }
}

/// Sets the flag; true if it changed (the caller applies it).
fn store_waiting(waiting: bool) -> bool {
    let _in_order = WAITING_LOCK.lock();
    if WAITING_FOR_GAME.swap(waiting, Ordering::Relaxed) == waiting {
        return false;
    }
    log::info!("{}", if waiting { "no game: capture waits for one" } else { "game: capture runs" });
    if let Some(app) = APP.get() {
        // A recording made while waiting filled the replay with the desktop.
        if !waiting {
            app.state::<AppState>().engine.clear_replay();
        }
        let _ = app.emit("capture://waiting", waiting);
    }
    true
}

/// Applies the pause state now, on this thread (at startup and before replay
/// is turned on, so capture doesn't start only to stop a second later).
pub fn sync(app: &AppHandle) {
    let _one_at_a_time = APPLY.lock();
    set_paused(app);
}

fn set_paused(app: &AppHandle) {
    let st = app.state::<AppState>();
    if paused_by_system(app) {
        // Capture starts over after this pause, with a new replay: the game
        // seen before it gives no grace.
        crate::actions::forget_game();
    } else {
        // "Only in games" isn't checked during a pause: before capture
        // resumes, it looks at the monitor.
        store_waiting(crate::actions::games_waiting(app));
    }
    let paused = should_pause(app);
    if let Err(e) = st.engine.set_paused(paused) {
        log::warn!("resume capture: {e:#}");
    }
    if paused && WAITING_FOR_GAME.load(Ordering::Relaxed) {
        st.engine.clear_replay();
    }
}

fn apply() {
    let Some(app) = APP.get() else { return };
    let app = app.clone();
    // Game tracking stops while paused and starts again after.
    crate::wake_ticker();
    // Stopping/starting capture takes a moment; keep the message loop free.
    // The state is read inside the serialized section, so of several quick
    // events (lock, then unlock) the last one to run applies the latest
    // state instead of an older thread finishing last and re-pausing.
    std::thread::spawn(move || {
        let _one_at_a_time = APPLY.lock();
        set_paused(&app);
    });
}

pub fn start(app: &AppHandle) {
    let _ = APP.set(app.clone());
    sys::watch();
}
