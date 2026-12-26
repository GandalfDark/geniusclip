//! The Linux engine: gpu-screen-recorder (a separate program, GPL-3.0)
//! captures the screen and sound, encodes them on the GPU and keeps the
//! replay; this drives it and finishes the clips it writes.
//!
//! - `gsr`: its command line, what it reports, its control socket;
//! - `engine`: the `Engine` the app talks to;
//! - `finish`: volumes, noise suppression, tracks and titles of a clip;
//! - `pulse`: the microphone check and the "saved" sound.

mod engine;
mod finish;
mod gsr;
mod pulse;

pub use engine::Engine;
pub use gsr::{has_hw_encoder, list_audio_devices, list_monitors, supported_codecs, PORTAL};
pub use pulse::play as play_samples;
