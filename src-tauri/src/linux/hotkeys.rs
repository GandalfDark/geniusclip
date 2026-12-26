//! Global hotkeys on Linux.
//!
//! - X11: keys are grabbed from the X server, like RegisterHotKey on Windows.
//! - Wayland: only the desktop may watch the keyboard. Its GlobalShortcuts
//!   portal (KDE, GNOME) gets our actions with the combos from the settings
//!   as a wish; it decides, and the user changes them in the desktop's own
//!   settings.
//! - Elsewhere (Hyprland, Sway, niri) the user binds the commands of `cli`
//!   in the compositor's configuration.

use crate::linux::cli::{self, ACTIONS};
use crate::state::AppState;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures_util::StreamExt;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Manager};

/// The .desktop file's name: the portal knows apps by it.
const APP_ID: &str = "com.geniusclip.app";

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Grabbed by the app: works as set.
    App,
    /// Kept by the desktop.
    Desktop,
    /// Neither: commands to bind by hand.
    Manual,
}

/// How hotkeys work here, for the settings page.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub mode: Mode,
    /// What the desktop has each action on ("Meta+F8"), by action.
    pub desktop: BTreeMap<String, String>,
}

static INFO: Mutex<Info> = Mutex::new(Info { mode: Mode::App, desktop: BTreeMap::new() });

pub fn info() -> Info {
    INFO.lock().clone()
}

fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var("XDG_SESSION_TYPE").map_or(true, |t| t != "x11")
}

/// The combo set for an action.
fn combo(app: &AppHandle, id: &str) -> String {
    let st = app.state::<AppState>();
    let s = st.settings.read();
    let hk = &s.hotkeys;
    match id {
        "saveClip" => &hk.save_clip,
        "saveShort" => &hk.save_short,
        "screenshot" => &hk.screenshot,
        "toggleRecording" => &hk.toggle_recording,
        "toggleReplay" => &hk.toggle_replay,
        _ => return String::new(),
    }
    .trim()
    .to_string()
}

pub fn register_all(app: &AppHandle) {
    if !is_wayland() {
        grab(app);
    } else if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.contains("Hyprland")) {
        // Its portal takes the actions, but keys only from its own
        // configuration: a command there does the same.
        INFO.lock().mode = Mode::Manual;
    } else {
        ask_desktop(app);
    }
}

// ---------------------------------------------------------------------------
// X11

struct Grabbed {
    manager: GlobalHotKeyManager,
    keys: Vec<(HotKey, &'static str)>,
}

// The manager talks to its own thread; all calls are under the lock.
unsafe impl Send for Grabbed {}

static GRABBED: Mutex<Option<Grabbed>> = Mutex::new(None);

fn grab(app: &AppHandle) {
    let mut guard = GRABBED.lock();
    if guard.is_none() {
        match GlobalHotKeyManager::new() {
            Ok(manager) => {
                let app = app.clone();
                GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                    if e.state() != HotKeyState::Pressed {
                        return;
                    }
                    let app = app.clone();
                    // Off the listening thread: actions take their time.
                    std::thread::spawn(move || {
                        let id = GRABBED.lock().as_ref().and_then(|g| g.keys.iter().find(|(k, _)| k.id() == e.id()).map(|(_, id)| *id));
                        if let Some(id) = id {
                            cli::run(&app, id);
                        }
                    });
                }));
                *guard = Some(Grabbed { manager, keys: Vec::new() });
            }
            Err(e) => {
                log::warn!("hotkeys: {e}");
                INFO.lock().mode = Mode::Manual;
                return;
            }
        }
    }
    let Some(g) = guard.as_mut() else { return };
    for (k, _) in g.keys.drain(..) {
        let _ = g.manager.unregister(k);
    }
    let suspended = is_suspended();
    let mut failed = Vec::new();
    for (id, _) in ACTIONS.iter().filter(|_| !suspended) {
        let combo = combo(app, id);
        if combo.is_empty() {
            continue;
        }
        match combo.parse::<HotKey>().map_err(|e| e.to_string()).and_then(|k| g.manager.register(k).map(|_| k).map_err(|e| e.to_string())) {
            Ok(k) => g.keys.push((k, id)),
            Err(e) => {
                log::warn!("hotkey {id} ({combo}) could not be registered: {e}");
                failed.push(id.to_string());
            }
        }
    }
    drop(guard);
    if !suspended {
        *app.state::<AppState>().hotkey_errors.lock() = failed;
    }
}

// ---------------------------------------------------------------------------
// Wayland

/// Bumped by every request, so a session that was replaced ends.
static ASKED: AtomicU64 = AtomicU64::new(0);
/// What the running session was asked for: unchanged, nobody is asked again.
static WISHES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn ask_desktop(app: &AppHandle) {
    let wishes: Vec<(String, String)> = ACTIONS.iter().map(|(id, _)| (id.to_string(), combo(app, id))).collect();
    {
        let mut current = WISHES.lock();
        if *current == wishes {
            return;
        }
        *current = wishes.clone();
    }
    let generation = ASKED.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = session(&app, generation, wishes).await {
            log::info!("the desktop keeps no global shortcuts: {e}");
            if ASKED.load(Ordering::SeqCst) == generation {
                WISHES.lock().clear();
                set_info(&app, Info { mode: Mode::Manual, desktop: BTreeMap::new() });
            }
        }
    });
}

fn set_info(app: &AppHandle, info: Info) {
    *INFO.lock() = info.clone();
    let _ = app.emit("hotkeys://info", info);
}

async fn session(app: &AppHandle, generation: u64, wishes: Vec<(String, String)>) -> ashpd::Result<()> {
    // Once, before anything else is asked of the portal. Older portals don't
    // have it and don't need it.
    static NAMED: AtomicBool = AtomicBool::new(false);
    if !NAMED.swap(true, Ordering::SeqCst) {
        if let Ok(id) = APP_ID.try_into() {
            if let Err(e) = ashpd::register_host_app(id).await {
                log::info!("portal: {e}");
            }
        }
    }
    let portal = GlobalShortcuts::new().await?;
    let session = portal.create_session(Default::default()).await?;
    let lang = app.state::<AppState>().settings.read().lang();
    let list: Vec<NewShortcut> = ACTIONS
        .iter()
        .zip(&wishes)
        .map(|((id, label), (_, combo))| NewShortcut::new(*id, crate::i18n::t(lang, label)).preferred_trigger(trigger(combo).as_deref()))
        .collect();
    let mut pressed = portal.receive_activated().await?;
    let bound = portal.bind_shortcuts(&session, &list, None, Default::default()).await?.response()?;
    let desktop = bound.shortcuts().iter().map(|s| (s.id().to_string(), s.trigger_description().to_string())).collect();
    log::info!("global shortcuts kept by the desktop: {desktop:?}");
    set_info(app, Info { mode: Mode::Desktop, desktop });
    while let Some(p) = pressed.next().await {
        if ASKED.load(Ordering::SeqCst) != generation {
            break;
        }
        if let Some((id, _)) = ACTIONS.iter().find(|(id, _)| *id == p.shortcut_id()) {
            let app = app.clone();
            std::thread::spawn(move || cli::run(&app, id));
        }
    }
    let _ = session.close().await;
    Ok(())
}

/// "Alt+Shift+F8" the way the portal wants it: "ALT+SHIFT+F8", with the
/// key's X name.
fn trigger(combo: &str) -> Option<String> {
    let mut parts = Vec::new();
    for p in combo.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        parts.push(match p.to_ascii_lowercase().as_str() {
            "alt" | "option" => "ALT".into(),
            "shift" => "SHIFT".into(),
            "control" | "ctrl" | "commandorcontrol" => "CTRL".into(),
            "super" | "win" | "meta" => "LOGO".into(),
            _ => key_name(p)?,
        });
    }
    (!parts.is_empty()).then(|| parts.join("+"))
}

/// The X name of a key given by its KeyboardEvent.code.
fn key_name(code: &str) -> Option<String> {
    if let Some(k) = code.strip_prefix("Key").filter(|k| k.len() == 1) {
        return Some(k.to_ascii_lowercase());
    }
    if let Some(d) = code.strip_prefix("Digit").filter(|d| d.len() == 1) {
        return Some(d.into());
    }
    if code.strip_prefix('F').is_some_and(|n| n.parse::<u32>().is_ok()) {
        return Some(code.into());
    }
    if let Some(n) = code.strip_prefix("Numpad") {
        let n = match n {
            "Decimal" | "Add" | "Subtract" | "Multiply" | "Divide" | "Enter" => n,
            d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => d,
            _ => return None,
        };
        return Some(format!("KP_{n}"));
    }
    let name = match code {
        "Space" => "space",
        "Tab" => "Tab",
        "Enter" => "Return",
        "Insert" => "Insert",
        "Delete" => "Delete",
        "Home" => "Home",
        "End" => "End",
        "PageUp" => "Page_Up",
        "PageDown" => "Page_Down",
        "ArrowUp" => "Up",
        "ArrowDown" => "Down",
        "ArrowLeft" => "Left",
        "ArrowRight" => "Right",
        "PrintScreen" => "Print",
        "Pause" => "Pause",
        "ScrollLock" => "Scroll_Lock",
        "Backquote" => "grave",
        "Minus" => "minus",
        "Equal" => "equal",
        "BracketLeft" => "bracketleft",
        "BracketRight" => "bracketright",
        "Backslash" => "backslash",
        "Semicolon" => "semicolon",
        "Quote" => "apostrophe",
        "Comma" => "comma",
        "Period" => "period",
        "Slash" => "slash",
        c if c.len() == 1 && c.as_bytes()[0].is_ascii_alphanumeric() => return Some(c.to_ascii_lowercase()),
        _ => return None,
    };
    Some(name.into())
}

// ---------------------------------------------------------------------------
// Released while the UI records a combo (X11 only: the desktop's stay).

struct Suspension {
    on: bool,
    generation: u64,
}

static SUSPENSION: Mutex<Suspension> = Mutex::new(Suspension { on: false, generation: 0 });

pub fn is_suspended() -> bool {
    SUSPENSION.lock().on
}

/// Same contract as on Windows: records the wish, `apply_suspended` acts.
pub fn request_suspended(_app: &AppHandle, on: bool) -> u64 {
    let mut s = SUSPENSION.lock();
    s.on = on;
    s.generation += 1;
    s.generation
}

pub fn apply_suspended(app: &AppHandle, generation: u64) {
    if !is_wayland() && SUSPENSION.lock().generation == generation {
        grab(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_for_the_portal() {
        assert_eq!(trigger("Alt+F8").as_deref(), Some("ALT+F8"));
        assert_eq!(trigger("Control+Shift+KeyK").as_deref(), Some("CTRL+SHIFT+k"));
        assert_eq!(trigger("NumpadMultiply").as_deref(), Some("KP_Multiply"));
        assert_eq!(trigger("Super+PrintScreen").as_deref(), Some("LOGO+Print"));
        assert_eq!(trigger(""), None);
        assert_eq!(trigger("Alt+Nonsense"), None);
    }

    #[test]
    fn defaults_are_understood_on_x11() {
        for c in ["Alt+F8", "Alt+Shift+F8", "Alt+F6", "NumpadMultiply", "Alt+KeyX", "Control+Digit5"] {
            assert!(c.parse::<HotKey>().is_ok(), "{c}");
        }
    }
}
