//! Short synthesized sounds (no assets): soft pops, dry and about a tenth of
//! a second long.

const RATE: u32 = 44_100;
const GAIN: f32 = 0.44;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// A pop that rises.
    Saved,
    /// A lower one that falls.
    NotSaved,
}

impl Chime {
    fn samples(self) -> Vec<f32> {
        use std::f32::consts::{PI, TAU};
        // The pitch it starts at and glides to, how fast it fades, its length.
        let (from, to, fade, secs) = match self {
            Chime::Saved => (290.0f32, 640.0f32, 42.0f32, 0.09f32),
            Chime::NotSaved => (430.0, 190.0, 34.0, 0.11),
        };
        // No clicks: it swells in 4 ms and is let down over the last 18.
        let ease = |x: f32| 0.5 - 0.5 * (PI * x.clamp(0.0, 1.0)).cos();
        let mut phase = 0.0;
        (0..(RATE as f32 * secs) as usize)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                phase += TAU * (to + (from - to) * (-t * 48.0).exp()) / RATE as f32;
                phase.sin() * (-t * fade).exp() * ease(t / 0.004) * ease((secs - t) / 0.018) * GAIN
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
pub fn play(chime: Chime) {
    // Returns once it is through.
    let _ = std::thread::Builder::new().name("gc-sound".into()).spawn(move || {
        if let Err(e) = geniusclip_engine::play_samples(&chime.samples(), RATE) {
            log::info!("sound: {e:#}");
        }
    });
}

#[cfg(windows)]
fn wav(chime: Chime) -> &'static [u8] {
    static WAVS: [std::sync::OnceLock<Vec<u8>>; 2] = [const { std::sync::OnceLock::new() }; 2];
    WAVS[chime as usize].get_or_init(|| {
        let samples: Vec<i16> = chime.samples().into_iter().map(|v| (v * i16::MAX as f32) as i16).collect();
        let data_len = (samples.len() * 2) as u32;
        let mut w = Vec::with_capacity(44 + data_len as usize);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&1u16.to_le_bytes()); // mono
        w.extend_from_slice(&RATE.to_le_bytes());
        w.extend_from_slice(&(RATE * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            w.extend_from_slice(&s.to_le_bytes());
        }
        w
    })
}

#[cfg(windows)]
pub fn play(chime: Chime) {
    use windows::core::PCWSTR;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    let wav = wav(chime);
    unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn chimes_are_short_whole_wav_files() {
        for chime in [Chime::Saved, Chime::NotSaved] {
            let (w, samples) = (wav(chime), chime.samples());
            let at = |i: usize| u32::from_le_bytes(w[i..i + 4].try_into().unwrap()) as usize;
            assert_eq!((&w[..4], &w[8..16], &w[36..40]), (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
            assert_eq!((at(4), at(40)), (w.len() - 8, samples.len() * 2));
            assert!(samples.len() < RATE as usize / 2 && samples.iter().all(|v| v.abs() < 0.5));
        }
        assert_ne!(wav(Chime::Saved), wav(Chime::NotSaved));
    }

    /// To listen to them: cargo test --lib chimes_to_files -- --ignored
    #[test]
    #[ignore]
    fn chimes_to_files() {
        for (name, chime) in [("saved", Chime::Saved), ("not-saved", Chime::NotSaved)] {
            std::fs::write(format!("{}/../target/chime-{name}.wav", env!("CARGO_MANIFEST_DIR")), wav(chime)).unwrap();
        }
    }
}
