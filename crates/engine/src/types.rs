//! What the engine and the app exchange, the same on every platform.

use serde::Serialize;
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum EngineEvent {
    Status(EngineStatus),
    #[serde(rename_all = "camelCase")]
    ClipSaved { path: PathBuf, seconds: f64 },
    #[serde(rename_all = "camelCase")]
    ClipFailed { error: String },
    #[serde(rename_all = "camelCase")]
    RecordingStarted { path: PathBuf },
    #[serde(rename_all = "camelCase")]
    RecordingSaved { path: PathBuf },
    #[serde(rename_all = "camelCase")]
    RecordingFailed { error: String },
    #[serde(rename_all = "camelCase")]
    ScreenshotSaved { path: PathBuf },
    #[serde(rename_all = "camelCase")]
    ScreenshotFailed { error: String },
    #[serde(rename_all = "camelCase")]
    Error { message: String },
}

#[derive(Clone, Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EngineStatus {
    /// Capture pipeline is running.
    pub running: bool,
    pub replay_enabled: bool,
    pub replay_seconds: u32,
    pub recording: bool,
    pub recording_seconds: f64,
    pub buffer_seconds: f64,
    pub buffer_bytes: u64,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    /// Capture ticks per second that had an image to show, encoded or
    /// unchanged (with a variable frame rate a static screen is not slow).
    pub fps: f32,
    pub dropped_frames: u64,
    /// Frames dropped during the last 10 seconds (0 when capture keeps up).
    pub dropped_recent: u64,
    /// Capture is paused (display off, locked, or on battery by choice).
    pub paused: bool,
    pub last_error: Option<String>,
    /// Noise suppression is on but its model failed to load.
    pub noise_unavailable: bool,
    /// The codec asked for, when the GPU can't encode it and capture runs in H.264.
    pub codec_fallback: Option<crate::config::Codec>,
}

/// Result of a save request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Writing started; `ClipSaved`/`ClipFailed` follows.
    Started,
    /// Everything in the buffer is already in the previous clip.
    NothingNew,
}

pub enum MonitorEvent {
    /// Peak levels (0..1) before and after noise suppression, ~20 per second.
    Level { before: f32, after: f32 },
    /// The monitor ended by itself (error or time limit).
    Stopped { error: Option<String> },
}

pub type MonitorSink = Box<dyn Fn(MonitorEvent) + Send>;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    /// GDI device name, e.g. `\\.\DISPLAY1` — stable identifier used in settings.
    pub id: String,
    /// Human readable monitor name from EDID, e.g. "DELL S2721DGF".
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
    pub hdr: bool,
    pub adapter: String,
    pub vendor_id: u32,
    /// Refresh rate (Hz), 0 when unknown.
    pub refresh_hz: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    /// Connected over Bluetooth. An open Bluetooth microphone switches the
    /// headphones to the low-quality hands-free (headset) profile.
    pub bluetooth: bool,
}

/// Text of the card, in the app's language.
#[derive(Clone, Debug)]
pub struct HoldCard {
    pub title: String,
    pub subtitle: String,
    /// Accent colour of the icon, RGB.
    pub accent: [u8; 3],
}
