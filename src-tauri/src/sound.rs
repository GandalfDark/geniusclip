//! Short synthesized "saved" chime (no assets).

const RATE: u32 = 44_100;

/// Two soft rising notes.
fn chime() -> Vec<f32> {
    let notes = [(1046.5f32, 0.075f32), (1568.0, 0.11)];
    let mut samples = Vec::new();
    for (freq, dur) in notes {
        let n = (RATE as f32 * dur) as usize;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            let attack = (t / 0.006).min(1.0);
            let decay = (-t * 28.0).exp();
            samples.push((t * freq * std::f32::consts::TAU).sin() * attack * decay * 0.28);
        }
    }
    samples
}

#[cfg(target_os = "linux")]
pub fn play_saved() {
    // Returns once it is through.
    let _ = std::thread::Builder::new().name("gc-sound".into()).spawn(|| {
        if let Err(e) = geniusclip_engine::play_samples(&chime(), RATE) {
            log::info!("sound: {e:#}");
        }
    });
}

#[cfg(windows)]
fn wav() -> &'static [u8] {
    static WAV: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    WAV.get_or_init(|| {
        let samples: Vec<i16> = chime().into_iter().map(|v| (v * i16::MAX as f32) as i16).collect();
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
pub fn play_saved() {
    use windows::core::PCWSTR;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    let wav = wav();
    unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}
