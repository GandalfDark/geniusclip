//! What a clip still needs after gpu-screen-recorder wrote it.
//!
//! The recorder gives a mix and every source on a track of its own, as they
//! were heard. If a volume differs from 100% or the microphone's noise is
//! suppressed, the tracks are processed and the mix is made again from them;
//! otherwise everything is copied. Either way the tracks get the titles the
//! gallery and the trim editor know.

use crate::aac::{layout, TrackMix};
use crate::config::EngineConfig;
use crate::media;
use crate::remix::{self, AudioEdit};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// The audio tracks a recorder was started with.
#[derive(Clone, Debug)]
pub struct Tracks {
    /// In the file as recorded, separate ones always included.
    pub raw: Vec<(TrackMix, &'static str)>,
    /// How many of them, from the first, the finished clip keeps.
    pub keep: usize,
}

impl Tracks {
    pub fn new(cfg: &EngineConfig) -> Tracks {
        let keep = layout(cfg).len();
        let all = EngineConfig { separate_tracks: true, ..cfg.clone() };
        // The voices only have a track when the clip is to have one.
        let all = EngineConfig { voice_separate: cfg.voice_track(), ..all };
        Tracks { raw: layout(&all).iter().map(|t| (t.0, t.1)).collect(), keep }
    }

    fn titles(&self) -> Vec<&'static str> {
        self.raw.iter().map(|t| t.1).collect()
    }

    fn gains(&self, cfg: &EngineConfig) -> Vec<f32> {
        let mic = if cfg.mic_muted { 0.0 } else { cfg.mic_volume };
        self.raw
            .iter()
            .map(|(mix, _)| match mix {
                TrackMix::Mix => 1.0,
                TrackMix::System | TrackMix::Voice => cfg.system_volume,
                TrackMix::Mic => mic,
            })
            .collect()
    }

    fn mic(&self) -> Option<usize> {
        self.raw.iter().position(|t| t.0 == TrackMix::Mic)
    }
}

/// Makes the clip `dst` of the recorder's file `raw`, which is then removed.
/// Returns where it went and its length in seconds.
pub fn finish(raw: &Path, dst: &Path, tracks: &Tracks, cfg: &EngineConfig, comment: &str) -> Result<(PathBuf, f64)> {
    let info = media::probe(raw).with_context(|| format!("read {}", raw.display()))?;
    if info.width == 0 || !(info.duration > 0.0) {
        bail!("nothing was recorded");
    }
    let titles = tracks.titles();
    let gains = tracks.gains(cfg);
    let clean = tracks.mic().filter(|&k| cfg.noise_suppression && cfg.noise_strength > 0 && gains[k] > 0.0);
    let edited = clean.is_some() || gains.iter().any(|g| (g - 1.0).abs() > 0.001);
    // A source that couldn't be opened leaves the recorder with other tracks
    // than asked for: they are kept as they are.
    let as_asked = info.audio_tracks as usize == tracks.raw.len();
    if !as_asked && info.audio_tracks > 0 {
        log::warn!("{} audio tracks instead of {}", info.audio_tracks, tracks.raw.len());
    }
    if as_asked && edited && !titles.is_empty() {
        let edit = AudioEdit {
            gains: &gains,
            titles: Some(&titles),
            comment: Some(comment),
            clean: clean.map(|k| (k, cfg.noise_strength)),
            keep: Some(tracks.keep),
            fast: true,
        };
        remix::export(raw, dst, 0.0, info.duration, &edit)?;
    } else {
        media::copy(raw, dst, 0.0, info.duration, as_asked.then_some(&titles[..tracks.keep.min(titles.len())]), Some(comment))?;
    }
    if let Err(e) = std::fs::remove_file(raw) {
        log::warn!("remove {}: {e}", raw.display());
    }
    Ok((dst.to_path_buf(), info.duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_sources_are_always_recorded() {
        let cfg = EngineConfig { separate_tracks: false, voice_separate: true, ..Default::default() };
        let t = Tracks::new(&cfg);
        assert_eq!(t.titles(), ["Game + Mic", "Game", "Mic"]);
        assert_eq!(t.keep, 1);
        let cfg = EngineConfig { separate_tracks: true, voice_separate: true, ..Default::default() };
        let t = Tracks::new(&cfg);
        assert_eq!(t.titles(), ["Game + Voice + Mic", "Game", "Mic", "Voice"]);
        assert_eq!((t.keep, t.mic()), (4, Some(2)));
        let cfg = EngineConfig { mic: false, separate_tracks: true, voice_separate: false, system_volume: 0.5, ..Default::default() };
        let t = Tracks::new(&cfg);
        assert_eq!((t.titles(), t.gains(&cfg), t.keep), (vec!["Game"], vec![0.5], 1));
    }
}
