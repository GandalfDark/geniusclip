//! Short synthesized chimes (no assets).

const RATE: u32 = 44_100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// Two soft rising notes.
    Saved,
    /// Two low falling ones.
    NotSaved,
}

impl Chime {
    fn samples(self) -> Vec<f32> {
        // Frequency and length of the notes, how fast they fade, loudness.
        let (notes, fade, gain) = match self {
            Chime::Saved => ([(1046.5f32, 0.075f32), (1568.0, 0.11)], 28.0f32, 0.28f32),
            Chime::NotSaved => ([(523.25, 0.11), (349.23, 0.17)], 16.0, 0.34),
        };
        let mut samples = Vec::new();
        for (freq, dur) in notes {
            let n = (RATE as f32 * dur) as usize;
            for i in 0..n {
                let t = i as f32 / RATE as f32;
                let attack = (t / 0.006).min(1.0);
                let decay = (-t * fade).exp();
                samples.push((t * freq * std::f32::consts::TAU).sin() * attack * decay * gain);
            }
        }
        samples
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
}
