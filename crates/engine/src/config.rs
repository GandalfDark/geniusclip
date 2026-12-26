use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Low,
    Medium,
    High,
    Ultra,
}

impl Quality {
    /// Target Mbit/s for 1080p60 H.264; other sizes/codecs are scaled from this.
    pub fn reference_mbps(self) -> f64 {
        match self {
            Quality::Low => 8.0,
            Quality::Medium => 14.0,
            Quality::High => 20.0,
            Quality::Ultra => 32.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    Native,
    P720,
    P1080,
    P1440,
    P2160,
}

impl Resolution {
    pub fn height(self) -> Option<u32> {
        match self {
            Resolution::Native => None,
            Resolution::P720 => Some(720),
            Resolution::P1080 => Some(1080),
            Resolution::P1440 => Some(1440),
            Resolution::P2160 => Some(2160),
        }
    }
}

/// Everything that affects the capture/encode pipeline. Changing any field
/// restarts the pipeline (and clears the replay buffer).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct EngineConfig {
    /// GDI device name of the monitor (`\\.\DISPLAY1`); None = primary.
    pub monitor: Option<String>,
    pub fps: u32,
    pub resolution: Resolution,
    pub codec: Codec,
    pub quality: Quality,
    /// Overrides `quality` when set.
    pub bitrate_kbps: Option<u32>,
    pub capture_cursor: bool,
    pub system_audio: bool,
    /// Endpoint id; None = follow the Windows default device.
    pub system_device: Option<String>,
    pub system_volume: f32,
    pub mic: bool,
    pub mic_device: Option<String>,
    pub mic_volume: f32,
    /// Also store game and microphone as separate audio tracks (for editing).
    pub separate_tracks: bool,
    /// With separate tracks: Discord's audio (voice chat) gets a track of
    /// its own and is left out of the game track (Windows 10 2004 or later;
    /// while Discord runs, system audio comes from the default output
    /// device whatever `system_device` says). Without separate tracks it
    /// changes nothing: voices are in the single mix either way.
    pub voice_separate: bool,
    /// Keep the replay buffer in temporary files instead of RAM.
    pub disk_buffer: bool,
    /// Microphone noise suppression; applies live (no pipeline restart).
    pub noise_suppression: bool,
    /// 0..=100, how much noise is removed (100 = all of it).
    pub noise_strength: u32,
    /// Microphone left out of recordings (applies live).
    pub mic_muted: bool,
    /// Encode every tick, as video editors expect. Off (the default), an
    /// unchanged screen is encoded only a few times per second (variable
    /// frame rate), which saves most of the GPU encoder's work on a static
    /// desktop.
    pub constant_fps: bool,
    /// Capture at a whole fraction of the monitor's refresh rate near `fps`
    /// (see `matched_fps`): 60 on a 144 Hz screen takes refreshes 2, 3, 2,
    /// 3... apart and judders, 72 takes every second one.
    pub match_refresh: bool,
}

/// The capture rate near `fps` that is a whole fraction of a display
/// refreshing at `hz` (and itself a whole number of frames a second, as
/// video timestamps count whole ticks): 144 Hz gives 144, 72, 48, 36, 24...
/// The nearest to `fps` wins, the higher one on a tie. `fps` itself when
/// the refresh rate is unknown or nothing fits within a quarter of it.
/// 59.94 Hz counts as 60 (and 119.88 as 120): the tolerance is relative.
pub fn matched_fps(fps: u32, hz: f64) -> u32 {
    if !(hz >= 23.0) {
        return fps;
    }
    let mut best: Option<u32> = None;
    for n in 1..=(hz / 10.0) as u32 {
        let rate = hz / n as f64;
        let whole = rate.round();
        if (rate - whole).abs() > whole * 0.002 || !(10.0..=240.0).contains(&whole) {
            continue;
        }
        let r = whole as u32;
        if r.abs_diff(fps) * 4 > fps {
            continue;
        }
        let closer = best.is_none_or(|b| r.abs_diff(fps) < b.abs_diff(fps) || (r.abs_diff(fps) == b.abs_diff(fps) && r > b));
        if closer {
            best = Some(r);
        }
    }
    best.unwrap_or(fps)
}

impl EngineConfig {
    /// True when the configs differ only in settings that apply live.
    pub fn same_pipeline(&self, other: &EngineConfig) -> bool {
        let mut a = self.clone();
        a.noise_suppression = other.noise_suppression;
        a.noise_strength = other.noise_strength;
        a.system_volume = other.system_volume;
        a.mic_volume = other.mic_volume;
        a.mic_muted = other.mic_muted;
        a == *other
    }

    /// Discord's audio gets a track of its own (see `voice_separate`).
    pub fn voice_track(&self) -> bool {
        self.voice_separate && self.system_audio && self.separate_tracks
    }
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            monitor: None,
            fps: 60,
            resolution: Resolution::Native,
            codec: Codec::H264,
            quality: Quality::High,
            bitrate_kbps: None,
            capture_cursor: true,
            system_audio: true,
            system_device: None,
            system_volume: 1.0,
            mic: true,
            mic_device: None,
            mic_volume: 1.0,
            separate_tracks: true,
            voice_separate: false,
            disk_buffer: false,
            noise_suppression: false,
            noise_strength: 80,
            mic_muted: false,
            constant_fps: false,
            match_refresh: true,
        }
    }
}

/// Bitrate in bits/s for the configured quality at the given size/fps.
pub fn target_bitrate(cfg: &EngineConfig, w: u32, h: u32, fps: u32) -> i64 {
    if let Some(kbps) = cfg.bitrate_kbps.filter(|&k| k > 0) {
        return kbps as i64 * 1000;
    }
    // Reference: Mbit/s for 1080p60 H.264, scaled sub-linearly with pixel rate.
    let base = cfg.quality.reference_mbps();
    let ratio = (w as f64 * h as f64 * fps as f64) / (1920.0 * 1080.0 * 60.0);
    let codec_factor = match cfg.codec {
        Codec::H264 => 1.0,
        Codec::Hevc => 0.7,
        Codec::Av1 => 0.65,
    };
    (base * ratio.powf(0.75) * codec_factor * 1_000_000.0) as i64
}

/// Even dimensions no larger than the codec allows, preserving aspect.
pub fn output_size(cfg: &EngineConfig, src_w: u32, src_h: u32) -> (u32, u32) {
    let (mut w, mut h) = match cfg.resolution.height() {
        Some(th) if th < src_h => ((src_w as f64 * th as f64 / src_h as f64).round() as u32, th),
        _ => (src_w, src_h),
    };
    let max_w = match cfg.codec {
        Codec::H264 => 4096,
        _ => 8192,
    };
    if w > max_w {
        h = (h as f64 * max_w as f64 / w as f64).round() as u32;
        w = max_w;
    }
    (w & !1, h & !1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_that_divide_the_refresh() {
        assert_eq!(matched_fps(60, 144.0), 72);
        assert_eq!(matched_fps(60, 143.98), 72);
        assert_eq!(matched_fps(30, 144.0), 36);
        assert_eq!(matched_fps(144, 144.0), 144);
        assert_eq!(matched_fps(120, 144.0), 144);
        assert_eq!(matched_fps(60, 165.0), 55);
        assert_eq!(matched_fps(30, 165.0), 33);
        assert_eq!(matched_fps(60, 240.0), 60);
        assert_eq!(matched_fps(144, 240.0), 120);
        assert_eq!(matched_fps(60, 59.94), 60);
        assert_eq!(matched_fps(60, 75.0), 75);
        assert_eq!(matched_fps(60, 120.0), 60);
        // NTSC-style rates are their round ones.
        assert_eq!(matched_fps(120, 119.88), 120);
        assert_eq!(matched_fps(60, 119.88), 60);
        assert_eq!(matched_fps(30, 59.94), 30);
        assert_eq!(matched_fps(144, 239.76), 120);
        // Nothing near enough: as asked.
        assert_eq!(matched_fps(120, 165.0), 120);
        assert_eq!(matched_fps(60, 500.0), 50);
        assert_eq!(matched_fps(30, 480.0), 30);
        // Unknown refresh rate: as asked.
        assert_eq!(matched_fps(60, 0.0), 60);
        assert_eq!(matched_fps(60, f64::NAN), 60);
    }
}
