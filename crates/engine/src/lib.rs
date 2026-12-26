//! GeniusClip's capture engine.
//!
//! Windows: DXGI desktop duplication -> GPU colour conversion -> hardware
//! encoding (NVENC/AMF/MF) -> in-memory replay buffer, plus WASAPI audio,
//! live recording and screenshots.
//!
//! Linux (`linux`): the same `Engine` on top of gpu-screen-recorder, which
//! captures, encodes and keeps the replay; saved clips then get volumes,
//! noise suppression and the usual audio tracks here.
//!
//! The clip tools (`media`, `remix`, `finalize`) are shared.

mod aac;
mod config;
mod denoise;
mod ffutil;
pub mod clock;
pub mod finalize;
pub mod game;
pub mod media;
mod prio;
pub mod remix;
mod types;

// Only the Windows engine buffers and writes packets itself; on Linux the
// clip tools use a part of it.
#[cfg_attr(not(windows), allow(dead_code))]
mod buffer;
#[cfg_attr(not(windows), allow(dead_code))]
mod disk;
#[cfg_attr(not(windows), allow(dead_code))]
mod mux;

#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod card;
#[cfg(windows)]
mod convert;
#[cfg(windows)]
mod cursor;
#[cfg(windows)]
mod d3d;
#[cfg(windows)]
mod dup;
#[cfg(windows)]
mod engine;
#[cfg(windows)]
mod monitor;
#[cfg(windows)]
mod venc;
#[cfg(windows)]
mod voice;

#[cfg(target_os = "linux")]
mod linux;

pub use aac::audio_bitrate;
pub use config::{matched_fps, output_size, target_bitrate, Codec, EngineConfig, Quality, Resolution};
pub use types::{AudioDevice, EngineEvent, EngineStatus, HoldCard, MonitorEvent, MonitorInfo, SaveOutcome};

#[cfg(windows)]
pub use {audio::list_devices as list_audio_devices, d3d::list_monitors, engine::Engine, venc::supported_codecs};

#[cfg(target_os = "linux")]
pub use linux::{has_hw_encoder, list_audio_devices, list_monitors, play_samples, supported_codecs, Engine, PORTAL};

pub fn ffmpeg_version() -> String {
    unsafe { std::ffi::CStr::from_ptr(ffmpeg_sys_next::av_version_info()).to_string_lossy().into_owned() }
}
