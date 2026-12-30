//! On-screen notifications ("Clip saved"): what they say. How they are shown
//! is the platform's: a window of our own on Windows, the desktop's
//! notifications on Linux.

use crate::i18n::t;
use crate::settings::SoundWhen;
use crate::sound::Chime;
use crate::state::AppState;
use tauri::{AppHandle, Manager};

#[cfg_attr(windows, path = "overlay_win.rs")]
#[cfg_attr(target_os = "linux", path = "linux/toast.rs")]
mod sys;
#[cfg(windows)]
pub use sys::window;

/// How long a toast stays on screen; a newer one replaces it right away.
pub const SHOWN_FOR: std::time::Duration = std::time::Duration::from_millis(3060);

const REC_RED: u32 = 0xff4f4f;
const MUTED: u32 = 0x686872;
const WARNING: u32 = 0xffb020;

/// A toast ready to be shown, in the user's language.
/// (Each platform uses a part of it.)
#[allow(dead_code)]
pub struct Shown {
    pub title: String,
    pub sub: String,
    pub error: bool,
    /// Its colour, RGB.
    pub bar: u32,
    pub right: bool,
    pub bottom: bool,
    /// The capture monitor it belongs on (the setting).
    pub monitor: Option<String>,
}

#[derive(Clone, Default)]
pub struct Toast {
    /// clip | recording | recording-start | screenshot | replay-on | replay-off | replay-off-hint | disk-low | error
    pub kind: String,
    pub game: String,
    pub seconds: f64,
    pub message: String,
    /// disk-low: free MB and the drive.
    pub disk: Option<(u64, String)>,
    /// Instead of the kind's own title and line (overhead check results).
    pub title: Option<String>,
    pub sub: Option<String>,
}

impl Toast {
    pub fn simple(kind: &str) -> Toast {
        Toast { kind: kind.into(), ..Default::default() }
    }
    pub fn error(msg: &str) -> Toast {
        Toast { kind: "error".into(), message: msg.into(), ..Default::default() }
    }
    pub fn disk_low(free_mb: u64, drive: &str) -> Toast {
        Toast { kind: "disk-low".into(), disk: Some((free_mb, drive.into())), ..Default::default() }
    }
}

/// Must match src/lib/accents.ts.
pub(crate) fn accent(id: &str) -> u32 {
    match id {
        "red" => 0xff5a36,
        "lime" => 0xc6f432,
        "cyan" => 0x38d2f0,
        "amber" => 0xffb020,
        "mono" => 0xe6e6ea,
        _ => 0x9580ff,
    }
}

fn fmt_duration(sec: f64) -> String {
    let s = sec.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// A technical error (kept in English in the log) in words a player
/// understands, when it is one of the known kinds. Mirrors `friendlyError`
/// in the UI.
fn friendly_error(lang: &str, msg: &str) -> Option<String> {
    let m = msg.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| m.contains(p));
    let key = if has(&["replay buffer is empty", "replay buffer is off", "nothing was recorded"]) {
        "err.buffer-empty"
    } else if has(&["disk is too slow", "can't keep up"]) {
        "err.disk-slow"
    } else if has(&["no space", "disk full", "os error 112", "storagefull"]) {
        "err.disk-full"
    } else if has(&["avcodec_open2", "encoder not found", "no hardware encoder"]) {
        "err.encoder"
    } else if has(&["capture", "duplication", "duplicateoutput", "video pipeline", "graphics device"]) {
        "err.capture"
    } else if has(&["error sending request", "dns", "connection", "github", "network", "timed out"]) {
        "err.network"
    } else {
        return None;
    };
    Some(t(lang, key).to_string())
}

/// The sound of a notification: something was saved (or a recording runs),
/// or a key was pressed to save and nothing was.
fn chime_of(kind: &str) -> Option<Chime> {
    match kind {
        "clip" | "recording" | "screenshot" | "recording-start" => Some(Chime::Saved),
        "error" | "already-saved" | "replay-off-hint" | "replay-wait" | "replay-paused" => Some(Chime::NotSaved),
        _ => None,
    }
}

fn audible(when: SoundWhen, in_game: bool) -> bool {
    match when {
        SoundWhen::Off => false,
        SoundWhen::Games => in_game,
        SoundWhen::Always => true,
    }
}

/// A fullscreen game is in front. Whether it lets a window of ours be seen
/// over it Windows doesn't say for sure, so all of them count.
#[cfg(windows)]
fn over_a_game() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
    geniusclip_engine::game::foreground_fullscreen_game().is_some() || unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// A game runs: where its window is, Wayland doesn't say.
#[cfg(target_os = "linux")]
fn over_a_game() -> bool {
    geniusclip_engine::game::fullscreen_app(0, 0, 0, 0).is_some()
}

pub fn toast(app: &AppHandle, toast: Toast) {
    let st = app.state::<AppState>();
    let s = st.settings.read().clone();
    let in_game = over_a_game();
    let chime = chime_of(&toast.kind).filter(|_| s.overlay.enabled && audible(s.overlay.sound, in_game));
    // For problem reports: what became of a key press.
    log::info!(
        "notification: {}{}{}{}{}",
        toast.kind,
        if toast.seconds > 0.0 { format!(" of {:.0} s", toast.seconds) } else { String::new() },
        if in_game { ", over a fullscreen game" } else { "" },
        if s.overlay.enabled { "" } else { ", notifications are off" },
        if chime.is_some() { ", with a sound" } else { "" },
    );
    // Errors and the answers to the overhead check's button always show.
    if !s.overlay.enabled && toast.kind != "error" && !toast.kind.starts_with("check-") {
        return;
    }
    if let Some(chime) = chime {
        crate::sound::play(chime);
    }
    let lang = s.lang();
    let title = toast.title.clone().unwrap_or_else(|| t(lang, &format!("ov.{}", toast.kind)).to_string());
    let sub = match toast.kind.as_str() {
        _ if toast.sub.is_some() => toast.sub.clone().unwrap_or_default(),
        "error" => friendly_error(lang, &toast.message).unwrap_or_else(|| toast.message.clone()),
        "replay-off-hint" => t(lang, "ov.replay-off-hint.sub").to_string(),
        "already-saved" => t(lang, "ov.already-saved.sub").to_string(),
        "replay-wait" => t(lang, if cfg!(windows) { "ov.replay-wait.sub" } else { "ov.replay-wait.linux" }).to_string(),
        "replay-paused" => t(lang, "ov.replay-paused.sub").to_string(),
        "copied" => t(lang, "ov.copied.sub").to_string(),
        "menu-unavailable" => t(lang, "ov.menu-unavailable.sub").to_string(),
        "perf-on" => t(lang, "ov.perf-on.sub").to_string(),
        "check-aborted" => t(lang, "ov.check-aborted.sub").to_string(),
        "check-no-fps" => t(lang, "ov.check-no-fps.sub").to_string(),
        "check-recording" => t(lang, "ov.check-recording.sub").to_string(),
        "check-no-access" => t(lang, "ov.check-no-access.sub").to_string(),
        "disk-low" => {
            let (free, drive) = toast.disk.clone().unwrap_or_default();
            t(lang, "ov.disk-low.sub").replace("{free}", &crate::disk::fmt_size(lang, free)).replace("{drive}", &drive)
        }
        _ => {
            let mut parts = Vec::new();
            if toast.seconds > 0.0 {
                parts.push(fmt_duration(toast.seconds));
            }
            if !toast.game.is_empty() {
                parts.push(toast.game.clone());
            }
            parts.join(" · ")
        }
    };
    let bar = match toast.kind.as_str() {
        "error" | "recording-start" => REC_RED,
        "replay-off" | "replay-off-hint" | "already-saved" | "replay-wait" | "replay-paused" | "perf-off" | "check-aborted" | "check-no-access" | "check-no-fps" | "check-recording" => MUTED,
        "disk-low" => WARNING,
        _ => accent(&s.accent),
    };

    sys::show(Shown {
        title,
        sub,
        error: toast.kind == "error",
        bar,
        right: !s.overlay.corner.ends_with("left"),
        bottom: s.overlay.corner.starts_with("bottom"),
        monitor: s.engine.monitor.clone(),
    });
}

pub fn create(_app: &AppHandle) -> tauri::Result<()> {
    sys::create();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_is_heard_and_so_is_not_saving() {
        for kind in ["clip", "recording", "recording-start", "screenshot"] {
            assert_eq!(chime_of(kind), Some(Chime::Saved), "{kind}");
        }
        // What a press of "save clip" that saves nothing ends in.
        for kind in ["error", "already-saved", "replay-off-hint", "replay-wait", "replay-paused"] {
            assert_eq!(chime_of(kind), Some(Chime::NotSaved), "{kind}");
        }
        for kind in ["replay-on", "replay-off", "disk-low", "copied", "perf-on", "check-aborted", "menu-unavailable"] {
            assert_eq!(chime_of(kind), None, "{kind}");
        }
    }

    #[test]
    fn in_games_means_only_over_a_game() {
        let heard = |when| (audible(when, false), audible(when, true));
        assert_eq!(heard(SoundWhen::Off), (false, false));
        assert_eq!(heard(SoundWhen::Games), (false, true));
        assert_eq!(heard(SoundWhen::Always), (true, true));
    }
}
