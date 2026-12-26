//! The microphone check and short sounds, through the PulseAudio protocol
//! (PipeWire speaks it too).

use crate::aac::RATE;
use crate::denoise::{self, DenoiseControl, Levels};
use crate::types::{MonitorEvent, MonitorSink};
use anyhow::{anyhow, bail, Result};
use libpulse_binding::def::BufferAttr;
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Direction;
use libpulse_simple_binding::Simple;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Safety net in case the UI never stops it (you would hear yourself forever).
const MAX_RUN: Duration = Duration::from_secs(10 * 60);
/// 10 ms of stereo at 48 kHz, one hop of the noise suppression.
const CHUNK: usize = RATE as usize / 100;
/// What is heard stays this far behind the microphone at most (in samples of
/// one channel); more has piled up and is dropped.
const MAX_BEHIND: usize = RATE as usize * 150 / 1000;

fn open(direction: Direction, device: Option<&str>, what: &str, rate: u32, channels: u8, latency_ms: u32) -> Result<Simple> {
    let spec = Spec { format: Format::FLOAT32NE, channels, rate };
    let bytes = rate * channels as u32 * 4 * latency_ms / 1000;
    let attr = BufferAttr { maxlength: u32::MAX, tlength: bytes, prebuf: u32::MAX, minreq: u32::MAX, fragsize: bytes };
    Simple::new(None, "GeniusClip", direction, device, what, &spec, None, Some(&attr)).map_err(|e| anyhow!("{what}: {}", e.to_string().unwrap_or_else(|| format!("{e:?}"))))
}

fn as_bytes(samples: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(samples.as_ptr().cast(), std::mem::size_of_val(samples)) }
}

fn as_bytes_mut(samples: &mut [f32]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(samples.as_mut_ptr().cast(), std::mem::size_of_val(samples)) }
}

/// Plays mono samples on the default output; returns once they are through.
pub fn play(samples: &[f32], rate: u32) -> Result<()> {
    let out = open(Direction::Playback, None, "Notification", rate, 1, 100)?;
    out.write(as_bytes(samples)).map_err(|e| anyhow!("{e:?}"))?;
    out.drain().map_err(|e| anyhow!("{e:?}"))
}

/// Plays the microphone back through the noise suppression, with its live
/// settings, and reports the levels before and after it.
pub struct MicMonitor {
    stop: Arc<AtomicBool>,
}

impl MicMonitor {
    pub fn start(device: Option<String>, volume: f32, control: Arc<DenoiseControl>, sink: MonitorSink) -> Result<MicMonitor> {
        let stop = Arc::new(AtomicBool::new(false));
        let monitor = MicMonitor { stop: stop.clone() };
        std::thread::Builder::new().name("gc-monitor".into()).spawn(move || {
            let res = run(device.as_deref(), volume.clamp(0.0, 4.0), control, &sink, &stop);
            let user_stopped = stop.swap(true, Ordering::Relaxed);
            if let Err(e) = &res {
                log::warn!("mic monitor: {e:#}");
            }
            if !user_stopped {
                sink(MonitorEvent::Stopped { error: res.err().map(|e| format!("{e:#}")) });
            }
        })?;
        Ok(monitor)
    }
}

impl Drop for MicMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(device: Option<&str>, volume: f32, control: Arc<DenoiseControl>, sink: &MonitorSink, stop: &Arc<AtomicBool>) -> Result<()> {
    let levels = Arc::new(Levels::default());
    // Cleaned samples on their way to the speakers.
    let queue: Arc<Mutex<VecDeque<f32>>> = Arc::default();
    let q = queue.clone();
    let tx = denoise::spawn(control, Some(levels.clone()), || false, move |_, s| q.lock().extend(s))?;
    let mic = open(Direction::Record, device, "Microphone check", RATE as u32, 2, 10)?;
    {
        let stop = stop.clone();
        std::thread::Builder::new().name("gc-monitor-play".into()).spawn(move || {
            let res = (|| -> Result<()> {
                let out = open(Direction::Playback, None, "Microphone check", RATE as u32, 2, 40)?;
                let mut chunk = vec![0f32; CHUNK * 2];
                while !stop.load(Ordering::Relaxed) {
                    {
                        let mut q = queue.lock();
                        let extra = q.len().saturating_sub(MAX_BEHIND * 2);
                        q.drain(..extra);
                        for s in chunk.iter_mut() {
                            *s = (q.pop_front().unwrap_or(0.0) * volume).clamp(-1.0, 1.0);
                        }
                    }
                    // Blocks at the pace of the output.
                    out.write(as_bytes(&chunk)).map_err(|e| anyhow!("{e:?}"))?;
                }
                Ok(())
            })();
            if let Err(e) = res {
                log::warn!("mic monitor playback: {e:#}");
            }
        })?;
    }
    let started = Instant::now();
    let mut next_level = Instant::now();
    let mut idx = 0i64;
    while !stop.load(Ordering::Relaxed) {
        if started.elapsed() > MAX_RUN {
            bail!("time limit");
        }
        let mut chunk = vec![0f32; CHUNK * 2];
        mic.read(as_bytes_mut(&mut chunk)).map_err(|e| anyhow!("microphone: {e:?}"))?;
        let _ = tx.send((idx, chunk, Instant::now()));
        idx += CHUNK as i64;
        if Instant::now() >= next_level {
            next_level = Instant::now() + Duration::from_millis(50);
            let (before, after) = levels.take();
            sink(MonitorEvent::Level { before: (before * volume).min(1.0), after: (after * volume).min(1.0) });
        }
    }
    Ok(())
}
