//! GeniusClip capture engine: DXGI desktop duplication → GPU colour
//! conversion → hardware encoding (NVENC/AMF/MF) → in-memory replay buffer,
//! plus WASAPI audio, live recording, screenshots and clip utilities.

mod audio;
mod card;
mod buffer;
pub mod clock;
mod config;
mod convert;
mod cursor;
mod d3d;
mod dup;
mod engine;
mod ffutil;
pub mod game;
mod denoise;
mod disk;
pub mod media;
mod monitor;
pub mod remix;
pub mod finalize;
mod mux;
mod venc;
mod voice;

pub use audio::{audio_bitrate, list_devices as list_audio_devices, AudioDevice};
pub use card::HoldCard;
pub use config::{matched_fps, Codec, EngineConfig, Quality, Resolution};
pub use d3d::{list_monitors, MonitorInfo};
pub use engine::{Engine, EngineEvent, EngineStatus, MonitorEvent, SaveOutcome};
pub use venc::{output_size, supported_codecs, target_bitrate};

pub fn ffmpeg_version() -> String {
    unsafe { std::ffi::CStr::from_ptr(ffmpeg_sys_next::av_version_info()).to_string_lossy().into_owned() }
}
