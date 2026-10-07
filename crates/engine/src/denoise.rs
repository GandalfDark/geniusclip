//! Microphone noise suppression (48 kHz, 10 ms hops) with one of two
//! models: RNNoise at low strengths, where it is enough, and DeepFilterNet 3
//! above, which removes more but costs about 7 times as much per hop (see
//! `LIGHT_MAX` and the `cost_per_hop` test).
//!
//! DeepFilterNet is not `Send`, so the models live on their own thread: the
//! capture thread hands over resampled chunks and the denoise thread writes
//! the result into the microphone ring. Loading the model (~0.3 s)
//! therefore never stalls capture. On/off and strength are read live per
//! chunk, so changing them does not restart the pipeline or clear the
//! replay buffer; a strength crossing `LIGHT_MAX` swaps the models in place
//! (see `Denoiser::switch`).
//!
//! Output that arrives after the mixer has read that time is dropped, so a
//! thread that falls behind (a game using every core) passes the audio
//! through unprocessed until it has caught up, rather than losing the mic.
//!
//! DeepFilterNet sleeps through silence (see `Gate`), and both rest while
//! the microphone is muted, which is most of the time for most people.
//! RNNoise runs on every hop: it costs less awake than DeepFilterNet does
//! with the gate (which leaves it awake 30-70% of the time in a game), and
//! it keeps its noise estimate up to date only by hearing the noise.

use crate::audio::RATE;
use anyhow::Result;
use crossbeam_channel::{Receiver, Sender};
use df::tract::{DfParams, DfTract, RuntimeParams};
use df::Complex32;
use ndarray::Array2;
use nnnoiseless::DenoiseState;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL};

/// Chunks queued for the denoise thread (WASAPI packets, usually 10 ms).
/// When full, the capture thread writes the audio itself, unprocessed.
const QUEUE: usize = 64;
/// A chunk that waited longer is passed through: denoised it would reach
/// the ring too late (model latency up to 30 ms, mixer ≈ 125 ms, mic check
/// 90 ms).
const MAX_WAIT: Duration = Duration::from_millis(40);

/// Live settings, shared with whoever feeds microphone audio.
#[derive(Default)]
pub struct DenoiseControl {
    enabled: AtomicBool,
    strength: AtomicU32,
    /// Set when the model could not be loaded (audio then passes through).
    failed: AtomicBool,
}

impl DenoiseControl {
    pub fn set(&self, enabled: bool, strength: u32) {
        self.strength.store(strength.min(100), Ordering::Relaxed);
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn get(&self) -> (bool, u32) {
        (self.enabled.load(Ordering::Relaxed), self.strength.load(Ordering::Relaxed))
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

/// Peak levels since the last `take`, for meters.
#[derive(Default)]
pub struct Levels {
    before: AtomicU32,
    after: AtomicU32,
}

impl Levels {
    fn raise(slot: &AtomicU32, samples: &[f32]) {
        let peak = samples.iter().fold(0f32, |m, x| m.max(x.abs()));
        let _ = slot.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| (peak > f32::from_bits(b)).then_some(peak.to_bits()));
    }

    /// (before, after) peaks since the previous call.
    pub fn take(&self) -> (f32, f32) {
        (f32::from_bits(self.before.swap(0, Ordering::Relaxed)), f32::from_bits(self.after.swap(0, Ordering::Relaxed)))
    }
}

/// Strength 0..=100 → attenuation limit in dB. Low values keep a little
/// background (more natural voice); 100 removes all noise.
pub fn atten_db(strength: u32) -> f32 {
    if strength >= 100 {
        100.0
    } else {
        6.0 + strength as f32 * 0.44
    }
}

/// What the model leaves of pure noise: the attenuation limit as a gain
/// (none at all at 100 dB, which the model treats as "no limit").
fn limit_gain(atten_db: f32) -> f32 {
    if atten_db >= 100.0 {
        0.0
    } else {
        10f32.powf(-atten_db / 20.0)
    }
}

/// Mean power of a hop in dB (full scale = 0 dB).
fn energy_db(samples: &[f32]) -> f32 {
    let power = samples.iter().map(|x| x * x).sum::<f32>() / samples.len().max(1) as f32;
    10.0 * (power + 1e-10).log10()
}

/// Strengths up to this (an attenuation limit of 23.6 dB) use RNNoise: it
/// takes most steady noise down that far (not all: see
/// `light_reduces_noise_by_the_limit`) at a seventh of the cost. Above it
/// DeepFilterNet, which can take noise away entirely.
const LIGHT_MAX: u32 = 40;
/// Samples per hop, both models: 10 ms.
const HOP: usize = DenoiseState::FRAME_SIZE;
/// RNNoise's latency: it overlaps two-hop windows, so a hop comes out as
/// the next one goes in (measured, see the tests).
const LIGHT_DELAY: usize = HOP;
/// RNNoise works on 16-bit sample values.
const I16: f32 = 32768.0;
/// Hops of recent input a model taking over is warmed up on (see
/// `Denoiser::switch`): RNNoise needs about a second to settle on a noise.
/// DeepFilterNet runs its network on the last `PREROLL` of them only, the
/// rest go to its feature normalization (≈1 s time constant).
const WARMUP: usize = 100;

/// The model's local SNR estimate (dB) below which it hears only noise: it
/// then applies a zero mask, so its output is the input at the attenuation
/// limit.
const NOISE_LSNR: f32 = -10.0;
/// Noise-only hops in a row before the model sleeps (≈300 ms).
const SLEEP_AFTER: u32 = 30;
/// After a wake by a short sound the model called noise (a key, a mouse
/// click): quiet noise-only hops before it sleeps again. Typing or a game's
/// keys would otherwise keep it awake (a click every <300 ms resets the
/// count above), though it only ever outputs them at the limit, as asleep.
const RESLEEP_AFTER: u32 = 3;
/// A hop this much louder (dB) than the noise floor wakes the model.
const WAKE_DB: f32 = 6.0;
/// Noise-only hops must also be within this (dB) of the floor to count
/// towards sleeping, so loud sounds the model calls noise keep it awake.
const QUIET_DB: f32 = 3.0;
/// Hops replayed into a waking model, output discarded, so its buffers and
/// recurrent state hold the audio just before the wake instead of the
/// moment it fell asleep.
const PREROLL: usize = 5;

/// What the gate saw, for the log at the end of a session: why the model
/// ran when it did.
#[derive(Default, Clone, Copy)]
struct GateCounts {
    /// Hops that woke the model (louder than the floor by `WAKE_DB`).
    wakes: u64,
    /// Hops it slept through.
    asleep: u64,
    /// Awake hops the model judged speech (lsnr >= `NOISE_LSNR`)...
    speech: u64,
    /// ...or noise, but louder than the floor by `QUIET_DB` or more...
    loud: u64,
    /// ...or quiet noise: the hangover before it sleeps again.
    quiet: u64,
}

/// Silence gate: the model costs the same for silence as for speech, and a
/// microphone is silent most of the time. While it sleeps, the output is
/// the input at the attenuation limit, delayed like the model's output,
/// which is what the model itself gives for noise.
#[derive(Default)]
struct Gate {
    asleep: bool,
    /// Noise-only hops in a row while awake.
    quiet: u32,
    /// Running noise floor (hop energy, dB): hops the model called noise
    /// and, while asleep, every hop that did not wake it.
    floor: Option<f32>,
    /// Woke and has heard only noise since: a key or a click woke it.
    only_noise: bool,
    counts: GateCounts,
}

impl Gate {
    /// After the model ran on a hop of `energy` dB and estimated `lsnr`.
    /// True when it can sleep from the next hop on.
    fn heard(&mut self, lsnr: f32, energy: f32) -> bool {
        if lsnr < NOISE_LSNR {
            let floor = self.track(energy);
            if energy < floor + QUIET_DB {
                self.quiet += 1;
                self.counts.quiet += 1;
            } else {
                self.quiet = 0;
                self.counts.loud += 1;
            }
        } else {
            self.quiet = 0;
            self.only_noise = false;
            self.counts.speech += 1;
        }
        if self.quiet >= SLEEP_AFTER || (self.only_noise && self.quiet >= RESLEEP_AFTER) {
            self.asleep = true;
            self.quiet = 0;
        }
        self.asleep
    }

    /// While asleep: true when a hop of `energy` dB wakes the model.
    fn wakes(&mut self, energy: f32) -> bool {
        if self.floor.is_none_or(|f| energy > f + WAKE_DB) {
            self.wake();
            self.counts.wakes += 1;
            return true;
        }
        self.track(energy);
        self.counts.asleep += 1;
        false
    }

    fn wake(&mut self) {
        self.asleep = false;
        self.quiet = 0;
        self.only_noise = true;
    }

    /// For a model that has just taken over: awake, with no floor yet (the
    /// counts go on).
    fn restart(&mut self) {
        *self = Gate { counts: self.counts, ..Gate::default() };
    }

    /// Follows falling noise quickly and rising noise slowly, so a burst of
    /// keyboard noise hardly lifts the floor a wake is measured against.
    fn track(&mut self, energy: f32) -> f32 {
        let floor = match self.floor {
            None => energy,
            Some(f) => f + (energy - f) * if energy < f { 0.2 } else { 0.02 },
        };
        self.floor = Some(floor);
        floor
    }
}

/// DeepFilterNet 3 and its buffers.
struct Deep {
    model: DfTract,
    inp: Array2<f32>,
    outp: Array2<f32>,
    /// Scratch for `track_noise`: spectrum and features of a hop.
    spec: Vec<Complex32>,
    erb_feat: Vec<f32>,
    cplx_feat: Vec<Complex32>,
    /// Loaded to take over from RNNoise: warmed up on the input up to this
    /// sample (`Denoiser::fed` then).
    warmed_to: Option<i64>,
}

impl Deep {
    fn load(atten: f32) -> Result<Box<Deep>> {
        let model = DfTract::new(DfParams::default(), &RuntimeParams::default_with_ch(1).with_atten_lim(atten))?;
        anyhow::ensure!(model.sr as i64 == RATE && model.hop_size == HOP, "model sample rate {}, hop {}", model.sr, model.hop_size);
        let (n_freqs, nb_erb, nb_df) = (model.n_freqs, model.nb_erb, model.nb_df);
        Ok(Box::new(Deep {
            model,
            inp: Array2::zeros((1, HOP)),
            outp: Array2::zeros((1, HOP)),
            spec: vec![Complex32::default(); n_freqs],
            erb_feat: vec![0.0; nb_erb],
            cplx_feat: vec![Complex32::default(); nb_df],
            warmed_to: None,
        }))
    }

    /// Runs the network over `history` (whole hops), output discarded: a
    /// model started cold lets noise through for most of a second while its
    /// recurrent state settles.
    fn warm(&mut self, history: &[f32]) {
        let mut y = vec![0.0; HOP];
        for hop in history.chunks_exact(HOP) {
            self.infer(hop, &mut y);
        }
    }

    /// Measured: output lags input by (lookahead + 1) hops = 30 ms.
    fn delay(&self) -> usize {
        HOP * (self.model.lookahead + 1)
    }

    /// Denoises a hop into `y`; returns the model's local SNR estimate.
    fn infer(&mut self, hop: &[f32], y: &mut [f32]) -> f32 {
        for (d, s) in self.inp.iter_mut().zip(hop) {
            *d = *s;
        }
        let lsnr = match self.model.process(self.inp.view(), self.outp.view_mut()) {
            Ok(lsnr) => lsnr,
            Err(e) => {
                log::warn!("denoise: {e:#}");
                self.outp.assign(&self.inp);
                0.0
            }
        };
        for (d, s) in y.iter_mut().zip(self.outp.iter()) {
            *d = *s;
        }
        lsnr
    }

    /// Asleep: feeds a hop to the model's feature normalization only (a
    /// small FFT, no network). Its running means (≈1 s time constant) would
    /// otherwise wake up as they were when the model fell asleep rather
    /// than as an always-running model would have them.
    fn track_noise(&mut self, hop: &[f32]) {
        let alpha = self.model.alpha;
        let nb_df = self.model.nb_df;
        let st = &mut self.model.df_states[0];
        st.analysis(hop, &mut self.spec);
        st.feat_erb(&self.spec, alpha, &mut self.erb_feat);
        st.feat_cplx(&self.spec[..nb_df], alpha, &mut self.cplx_feat);
    }

    /// Replays the hops before the current (last) one in `raw` into the
    /// model, output discarded, so it wakes with the recent past in its
    /// buffers. Returns how many.
    fn preroll(&mut self, raw: &VecDeque<f32>) -> u64 {
        let n = (raw.len() / HOP).saturating_sub(1).min(PREROLL);
        let first = raw.len() - (n + 1) * HOP;
        for h in 0..n {
            for (j, d) in self.inp.iter_mut().enumerate() {
                *d = raw[first + h * HOP + j];
            }
            if let Err(e) = self.model.process(self.inp.view(), self.outp.view_mut()) {
                log::warn!("denoise: {e:#}");
            }
        }
        n as u64
    }
}

/// DeepFilterNet loaded on another thread, handed to the denoise thread.
struct Loaded(Box<Deep>);

// SAFETY: `DfTract` is not `Send` only because tract keeps tensors in `Rc`s
// and operator states in boxes not marked `Send`. All of them are created by
// `Deep::load` on the loading thread and are reachable from this value
// alone: that thread keeps no handle to any of them and ends once it has
// returned the value, so the whole graph changes threads at once and only
// one thread ever uses it. (Loading it on the denoise thread instead would
// stall the microphone for the ~0.3 s it takes.)
unsafe impl Send for Loaded {}

/// RNNoise and its buffers.
struct Light {
    state: Box<DenoiseState<'static>>,
    /// A hop in 16-bit sample values.
    inp: Vec<f32>,
}

impl Light {
    fn new() -> Light {
        Light { state: DenoiseState::new(), inp: vec![0.0; HOP] }
    }

    /// Denoises a hop into `y`; returns RNNoise's voice probability.
    fn infer(&mut self, hop: &[f32], y: &mut [f32]) -> f32 {
        for (d, s) in self.inp.iter_mut().zip(hop) {
            *d = s * I16;
        }
        let voice = self.state.process_frame(y, &self.inp);
        for s in y.iter_mut() {
            *s /= I16;
        }
        voice
    }
}

enum Model {
    Deep(Box<Deep>),
    Light(Light),
}

impl Model {
    fn delay(&self) -> usize {
        match self {
            Model::Deep(m) => m.delay(),
            Model::Light(_) => LIGHT_DELAY,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Model::Deep(_) => "DeepFilterNet",
            Model::Light(_) => "RNNoise",
        }
    }
}

/// Streaming denoiser on the shared 48 kHz timeline.
pub struct Denoiser {
    model: Model,
    /// The strength calls for DeepFilterNet.
    want_deep: bool,
    /// DeepFilterNet loading on a thread of its own, and warming up on the
    /// input up to the sample given: RNNoise goes on until it is ready.
    loading: Option<(JoinHandle<Result<Loaded>>, i64)>,
    /// DeepFilterNet could not be loaded: RNNoise stays.
    deep_failed: bool,
    hop: usize,
    /// Model latency in samples; output timestamps are shifted back by it.
    delay: i64,
    atten: f32,
    /// `limit_gain(atten)`: what is left of the input in noise.
    lim: f32,
    /// Timeline index of input sample 0 (re-based after large gaps).
    base: Option<i64>,
    fed: i64,
    produced: i64,
    pending: Vec<f32>,
    /// The last input samples (mono, the last one is number `fed - 1`),
    /// `delay + hop` at least: what the model has not output yet when it is
    /// bypassed, the input side of a fade, the pre-roll of a wake and the
    /// warm-up of a model taking over.
    raw: VecDeque<f32>,
    raw_cap: usize,
    /// The model's output for the hop being processed.
    y: Vec<f32>,
    /// Output samples still to drop: the model's latency holds audio from
    /// before it started or was bypassed (that time is already written).
    discard: usize,
    /// Output samples left in the fade from the input (times `fade_from`)
    /// to the model's output: 1 after a start or resume (unprocessed), the
    /// limit after a wake (what sleeping gave), 0 after muted silence.
    fade: usize,
    fade_from: f32,
    /// Instead of the input: the output of the model being replaced, over
    /// the hop its successor starts with (see `switch`).
    xfade: Option<Vec<f32>>,
    /// DeepFilterNet's silence gate (RNNoise has none, see the module docs).
    gate: Gate,
    /// Off: DeepFilterNet runs on every hop (tests compare against that).
    gated: bool,
    /// DeepFilterNet's runs (pre-roll and warm-up included), and how many
    /// of them were pre-roll.
    calls: u64,
    prerolled: u64,
    /// Hops processed with each model, and the RNNoise ones it heard voice in.
    deep_hops: u64,
    light_hops: u64,
    light_voice: u64,
}

impl Denoiser {
    pub fn new(strength: u32) -> Result<Denoiser> {
        let atten = atten_db(strength);
        let want_deep = strength > LIGHT_MAX;
        // Without DeepFilterNet the microphone still gets RNNoise, not nothing.
        let (model, deep_failed) = if want_deep {
            match Deep::load(atten) {
                Ok(d) => (Model::Deep(d), false),
                Err(e) => {
                    log::error!("noise suppression: DeepFilterNet unavailable, using RNNoise: {e:#}");
                    (Model::Light(Light::new()), true)
                }
            }
        } else {
            (Model::Light(Light::new()), false)
        };
        let delay = model.delay();
        // The warm-up, the current hop and the most a model can lag behind
        // (DeepFilterNet: 3 hops); also covers the pre-roll.
        let raw_cap = (WARMUP + 4) * HOP;
        debug_assert!(raw_cap >= delay + HOP && raw_cap >= (PREROLL + 1) * HOP);
        Ok(Denoiser {
            model,
            want_deep,
            loading: None,
            deep_failed,
            delay: delay as i64,
            hop: HOP,
            atten,
            lim: limit_gain(atten),
            base: None,
            fed: 0,
            produced: 0,
            pending: Vec::with_capacity(HOP),
            raw: VecDeque::with_capacity(raw_cap),
            raw_cap,
            y: vec![0.0; HOP],
            // Output before the first input is the model's warm-up.
            discard: delay,
            fade: HOP,
            fade_from: 1.0,
            xfade: None,
            gate: Gate::default(),
            gated: true,
            calls: 0,
            prerolled: 0,
            deep_hops: 0,
            light_hops: 0,
            light_voice: 0,
        })
    }

    /// The model is bypassed from the next chunk on (behind, or turned off).
    /// Replaces `out` with what it took in but has not output yet — its
    /// latency plus a partial hop — unprocessed, and returns its timeline
    /// index, so the switch leaves no silent gap.
    pub fn bypass(&mut self, out: &mut Vec<f32>) -> Option<i64> {
        out.clear();
        let base = self.base?;
        // First input sample whose output has not been written.
        let from = (self.produced + self.discard as i64 - self.delay).max(self.fed - self.raw.len() as i64).max(0);
        for k in from..self.fed {
            let x = self.raw[self.raw.len() - (self.fed - k) as usize];
            out.push(x);
            out.push(x);
        }
        (!out.is_empty()).then_some(base + from)
    }

    /// Continues the stream at `idx` after chunks bypassed the model, rather
    /// than feeding the skipped time to it as silence. `from`: the level
    /// (gain on the input) of what was written meanwhile, faded out.
    pub fn resume_at(&mut self, idx: i64, from: f32) {
        // Input from before the bypass went out unprocessed (see `bypass`):
        // processing it now, as if it ran on into the new input, would click.
        self.fed -= self.pending.len() as i64;
        self.pending.clear();
        self.raw.clear();
        if self.base.is_some() {
            self.base = Some(idx - self.fed);
        }
        // The model still holds `delay` samples from before; then fade in.
        self.discard = self.delay as usize;
        self.fade = self.hop;
        self.fade_from = from;
        self.xfade = None;
        // Its state is stale anyway: let it judge the new audio itself.
        self.gate.wake();
    }

    pub fn set_strength(&mut self, strength: u32) {
        let a = atten_db(strength);
        if a != self.atten {
            if let Model::Deep(m) = &mut self.model {
                m.model.set_atten_lim(a);
            }
            self.atten = a;
            self.lim = limit_gain(a);
        }
        self.want_deep = strength > LIGHT_MAX;
        if self.want_deep && !matches!(self.model, Model::Deep(_)) && self.loading.is_none() && !self.deep_failed {
            // The recent input in whole hops, up to the last one processed,
            // for the model to warm up on as it loads.
            let end = self.raw.len() - self.pending.len();
            let history: Vec<f32> = self.raw.range(end % self.hop..end).copied().collect();
            let spawned = std::thread::Builder::new().name("gc-denoise-load".into()).spawn(move || {
                // RNNoise carries on meanwhile: no hurry.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                }
                let mut m = Deep::load(a)?;
                m.warm(&history);
                Ok(Loaded(m))
            });
            match spawned {
                Ok(h) => self.loading = Some((h, self.fed - self.pending.len() as i64)),
                Err(e) => self.deep_unavailable(&e),
            }
        }
    }

    fn deep_unavailable(&mut self, e: &dyn std::fmt::Display) {
        log::error!("noise suppression: DeepFilterNet unavailable, staying with RNNoise: {e:#}");
        self.deep_failed = true;
    }

    /// Feeds interleaved stereo samples whose first sample is at timeline
    /// `idx`. Replaces `out` with denoised stereo and returns the timeline
    /// index of its first sample (None when a full hop is not ready yet).
    pub fn process(&mut self, idx: i64, stereo: &[f32], out: &mut Vec<f32>) -> Option<i64> {
        out.clear();
        let base = *self.base.get_or_insert(idx);
        let gap = idx - (base + self.fed);
        if gap.abs() > RATE / 2 {
            // Long pause or clock jump: continue the stream from here.
            self.base = Some(idx - self.fed);
        }
        let mut start = None;
        if gap > RATE / 40 && gap <= RATE / 2 {
            // Short hole (dropped packets): keep the timeline with silence.
            for _ in 0..gap {
                self.push(0.0, out, &mut start);
            }
        }
        for f in stereo.chunks_exact(2) {
            self.push((f[0] + f[1]) * 0.5, out, &mut start);
        }
        start
    }

    /// Feeds one sample; a full hop is processed and appended to `out`
    /// (`start` gets the timeline index of the first sample appended).
    fn push(&mut self, x: f32, out: &mut Vec<f32>, start: &mut Option<i64>) {
        self.pending.push(x);
        if self.raw.len() == self.raw_cap {
            self.raw.pop_front();
        }
        self.raw.push_back(x);
        self.fed += 1;
        if self.pending.len() < self.hop {
            return;
        }
        match self.next_model() {
            Some(next) => self.switch(next, out, start),
            None => {
                let (a, b) = self.run(true);
                self.emit(a, b, out, start);
            }
        }
        match self.model {
            Model::Deep(_) => self.deep_hops += 1,
            Model::Light(_) => self.light_hops += 1,
        }
        self.pending.clear();
    }

    /// The model to hand over to at this hop: the other one, if the
    /// strength calls for it and it is ready.
    fn next_model(&mut self) -> Option<Model> {
        let deep = matches!(self.model, Model::Deep(_));
        if self.want_deep == deep {
            // Loaded for nothing (the strength went back): let it go.
            if self.loading.as_ref().is_some_and(|(h, _)| h.is_finished()) {
                self.loading = None;
            }
            return None;
        }
        if !self.want_deep {
            return Some(Model::Light(Light::new()));
        }
        if !self.loading.as_ref()?.0.is_finished() {
            return None;
        }
        let (h, warmed_to) = self.loading.take()?;
        match h.join() {
            Ok(Ok(Loaded(mut m))) => {
                // The strength may have changed while it loaded.
                m.model.set_atten_lim(self.atten);
                m.warmed_to = Some(warmed_to);
                Some(Model::Deep(m))
            }
            Ok(Err(e)) => {
                self.deep_unavailable(&format!("{e:#}"));
                None
            }
            Err(_) => {
                self.deep_unavailable(&"the loading thread panicked");
                None
            }
        }
    }

    /// Hands over to `next` at the current hop without a click or a hole:
    /// the current model outputs what it can of this hop, kept aside rather
    /// than written; the new one is warmed up on the recent input and
    /// replays it up to the first sample not written yet, which is where
    /// its output starts, faded in from the kept hop. With more latency
    /// than its predecessor (DeepFilterNet after RNNoise) it reaches that
    /// sample only a few hops later: the output pauses meanwhile, as the
    /// mixer reads well behind.
    fn switch(&mut self, next: Model, out: &mut Vec<f32>, start: &mut Option<i64>) {
        let (t, name) = (Instant::now(), next.name());
        let hop = self.hop as i64;
        // First input sample whose output has not been written.
        let from = self.produced + self.discard as i64 - self.delay;
        if self.discard == 0 {
            let (a, b) = self.run(false);
            let mut last = Vec::with_capacity(2 * self.hop);
            self.emit(a, b, &mut last, &mut None);
            self.xfade = Some(last.into_iter().step_by(2).collect());
            self.fade = self.hop;
        }
        self.model = next;
        self.delay = self.model.delay() as i64;
        // The oldest input still at hand, in whole hops.
        let oldest = self.fed - (self.raw.len() / self.hop * self.hop) as i64;
        let warm = (from - WARMUP as i64 * hop).max(oldest);
        debug_assert!(warm <= from, "input from {from} is gone ({warm})");
        // The hops the network replays, the first of them at `first`.
        let first = match &mut self.model {
            Model::Light(_) => warm,
            Model::Deep(m) => {
                self.gate.restart();
                // It was warmed up on the input as it loaded: the network
                // carries on from where that ended, or, after a longer gap,
                // runs over the last few hops (as when it wakes) once its
                // normalization has caught up with the gap. It has to start
                // before `from` (its output for what it was warmed up on is
                // gone): if it ended later, those hops go through it again.
                let preroll = (from - PREROLL as i64 * hop).max(warm);
                let (track, first) = match m.warmed_to.take() {
                    Some(w) if w > from => (preroll, preroll),
                    Some(w) if w >= oldest && (self.fed - w) % hop == 0 => (w, w.max(preroll)),
                    _ => (warm, preroll),
                };
                for h in (track..first).step_by(self.hop) {
                    let at = self.raw.len() - (self.fed - h) as usize;
                    self.pending.clear();
                    self.pending.extend(self.raw.range(at..at + self.hop));
                    m.track_noise(&self.pending);
                }
                first
            }
        };
        // Output number n is input sample n - delay; only from `from` on is
        // it kept.
        self.produced = first;
        self.discard = (from - first + self.delay) as usize;
        for h in (first..self.fed).step_by(self.hop) {
            let at = self.raw.len() - (self.fed - h) as usize;
            self.pending.clear();
            self.pending.extend(self.raw.range(at..at + self.hop));
            let (a, b) = self.run(false);
            self.emit(a, b, out, start);
        }
        log::info!("noise suppression: {name} from now on (took over in {:.1} ms)", t.elapsed().as_secs_f64() * 1e3);
    }

    /// Runs the model on the hop in `pending`, its output into `y`, and
    /// returns `(a, b)`: the hop's output is `a` times the input it belongs
    /// to plus `b` times `y` (see `emit`). `live`: new audio, which may
    /// wake DeepFilterNet and which its gate learns from (rather than a
    /// replay, or the last hop before a switch).
    fn run(&mut self, live: bool) -> (f32, f32) {
        match &mut self.model {
            Model::Light(m) => {
                let voice = m.infer(&self.pending, &mut self.y);
                self.light_voice += (live && voice >= 0.5) as u64;
                // The attenuation limit, applied as DeepFilterNet does it: some
                // of the input mixed back in, so noise never goes below the
                // limit and voice is left as it is.
                (self.lim, 1.0 - self.lim)
            }
            Model::Deep(m) => {
                let energy = energy_db(&self.pending);
                if self.gate.asleep {
                    if !(live && self.gate.wakes(energy)) {
                        if live {
                            m.track_noise(&self.pending);
                        }
                        // What the model gives for noise, through the same latency.
                        return (self.lim, 0.0);
                    }
                    let n = m.preroll(&self.raw);
                    self.calls += n;
                    self.prerolled += n;
                    // From what sleeping gave (the input at the limit) to the model.
                    self.fade = self.hop;
                    self.fade_from = self.lim;
                    self.xfade = None;
                }
                let lsnr = m.infer(&self.pending, &mut self.y);
                self.calls += 1;
                if live && self.gated {
                    self.gate.heard(lsnr, energy);
                }
                (0.0, 1.0)
            }
        }
    }

    /// Appends the hop's output to `out` (as stereo), past the samples to
    /// discard and through a fade: `a` times the input it belongs to plus
    /// `b` times the model's output in `y`.
    fn emit(&mut self, a: f32, b: f32, out: &mut Vec<f32>, start: &mut Option<i64>) {
        for i in 0..self.hop {
            if self.discard > 0 {
                self.discard -= 1;
                continue;
            }
            // Output number n is input sample n - delay.
            let k = self.produced + i as i64 - self.delay;
            start.get_or_insert(self.base.unwrap() + k);
            let back = (self.fed - k) as usize;
            let x = (1..=self.raw.len()).contains(&back).then(|| self.raw[self.raw.len() - back]);
            let mut y = b * self.y[i] + a * x.unwrap_or(0.0);
            if self.fade > 0 {
                // From the input (at `fade_from`), or the previous model's
                // output, to this model's output, so the model's start,
                // restart, wake or takeover does not click.
                let from = match &self.xfade {
                    Some(f) => Some(f[self.hop - self.fade]),
                    None => x.map(|x| x * self.fade_from),
                };
                if let Some(f) = from {
                    let w = 1.0 - self.fade as f32 / self.hop as f32;
                    y = f + (y - f) * w;
                }
                self.fade -= 1;
                if self.fade == 0 {
                    self.xfade = None;
                }
            }
            out.push(y);
            out.push(y);
        }
        self.produced += self.hop as i64;
    }

    /// What the models did, for the log at the end of a session.
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.deep_hops > 0 {
            let (n, c) = (self.deep_hops as f64 / 100.0, &self.gate.counts);
            parts.push(format!(
                "the model ran on {:.0}% of {} hops (DeepFilterNet; {} wakes, pre-roll {:.0}%; awake: speech {:.0}%, loud noise {:.0}%, quiet noise before sleeping {:.0}%; asleep {:.0}%)",
                self.calls as f64 / n,
                self.deep_hops,
                c.wakes,
                self.prerolled as f64 / n,
                c.speech as f64 / n,
                c.loud as f64 / n,
                c.quiet as f64 / n,
                c.asleep as f64 / n,
            ));
        }
        if self.light_hops > 0 {
            parts.push(format!("RNNoise ran on {} hops (voice in {:.0}%)", self.light_hops, self.light_voice as f64 * 100.0 / self.light_hops as f64));
        }
        parts.join("; ")
    }
}

/// A chunk of microphone audio: timeline index, interleaved stereo, and
/// when it was queued.
pub type Chunk = (i64, Vec<f32>, Instant);

/// Runs a denoise thread. Every chunk sent to the returned channel (up to
/// `QUEUE`) comes back through `write` — denoised while enabled and keeping
/// up, untouched otherwise. While `muted()` (the microphone is muted or at
/// volume 0) and suppression is on, the model rests and silence is written:
/// the mixer applies the volume only when it reads, ≈125 ms later, so
/// unprocessed audio would be heard just after unmuting. The thread ends
/// when the sender is dropped.
/// How long the model stays loaded with suppression off.
const MODEL_IDLE: Duration = Duration::from_secs(30);

pub fn spawn(
    control: Arc<DenoiseControl>,
    levels: Option<Arc<Levels>>,
    muted: impl Fn() -> bool + Send + 'static,
    write: impl Fn(i64, &[f32]) + Send + 'static,
) -> std::io::Result<Sender<Chunk>> {
    let (tx, rx): (Sender<Chunk>, Receiver<Chunk>) = crossbeam_channel::bounded(QUEUE);
    let watch = control.clone();
    std::thread::Builder::new().name("gc-denoise".into()).spawn(move || {
        // A panic ends the thread (the capture thread then writes the
        // microphone unprocessed): say so in the log and the UI.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            // Not above the game's threads: it runs 100 times a second, and a
            // chunk it is late for goes out unprocessed (`MAX_WAIT`) rather than
            // lost.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
            }
            let mut model: Option<Denoiser> = None;
            let mut failed = false;
            let (mut out, mut tail, mut zeros) = (Vec::new(), Vec::new(), Vec::new());
            // Behind: chunks pass through until the queue has drained. Skipped:
            // the model missed chunks and continues from the next one it gets.
            let (mut behind, mut skipped) = (false, false);
            // The last chunk written was silence for a muted microphone.
            let mut silenced = false;
            // What queued up while the model loaded is expected: no warning.
            let mut load_backlog = false;
            let mut warned: Option<Instant> = None;
            // Suppression is off (chunks arrive only for the mic check then, see
            // `capture_thread`): the model is let go after a while.
            let mut off_since: Option<Instant> = None;
            loop {
                let (idx, samples, queued) = match rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(chunk) => chunk,
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        if control.get().0 {
                            off_since = None;
                        } else if model.is_some() && off_since.get_or_insert_with(Instant::now).elapsed() > MODEL_IDLE {
                            log::info!("noise suppression model unloaded (off)");
                            model = None;
                            skipped = false;
                            off_since = None;
                        }
                        continue;
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                };
                let was_behind = behind;
                behind = queued.elapsed() > MAX_WAIT || (behind && !rx.is_empty());
                load_backlog &= behind;
                let (on, strength) = control.get();
                let mute = on && muted();
                if on && model.is_none() && !failed {
                    match Denoiser::new(strength) {
                        Ok(d) => {
                            model = Some(d);
                            load_backlog = true;
                        }
                        Err(e) => {
                            log::error!("noise suppression unavailable: {e:#}");
                            control.failed.store(true, Ordering::Relaxed);
                            failed = true;
                        }
                    }
                }
                let quiet = load_backlog || warned.is_some_and(|t| t.elapsed() < Duration::from_secs(60));
                if on && !mute && behind && !was_behind && model.is_some() && !quiet {
                    log::warn!("noise suppression fell behind, passing the microphone through until it catches up");
                    warned = Some(Instant::now());
                }
                let processed = match model.as_mut().filter(|_| on && !mute && !behind) {
                    Some(d) => {
                        if std::mem::take(&mut skipped) {
                            // Fade in from what was written meanwhile.
                            d.resume_at(idx, if silenced { 0.0 } else { 1.0 });
                        }
                        silenced = false;
                        d.set_strength(strength);
                        let at = d.process(idx, &samples, &mut out);
                        if let Some(at) = at {
                            write(at, &out);
                        }
                        &out[..]
                    }
                    None => {
                        if let Some(d) = model.as_mut() {
                            // First chunk past the model: what it still holds goes
                            // out unprocessed instead of leaving a 30-40 ms hole.
                            if !std::mem::replace(&mut skipped, true) {
                                if let Some(at) = d.bypass(&mut tail) {
                                    write(at, &tail);
                                }
                            }
                        }
                        silenced = mute;
                        if mute {
                            zeros.clear();
                            zeros.resize(samples.len(), 0.0);
                            write(idx, &zeros);
                            &zeros[..]
                        } else {
                            write(idx, &samples);
                            &samples[..]
                        }
                    }
                };
                if let Some(l) = &levels {
                    Levels::raise(&l.before, &samples);
                    Levels::raise(&l.after, processed);
                }
            }
            if let Some(d) = model.filter(|d| d.deep_hops + d.light_hops > 0) {
                log::info!("noise suppression: {}", d.summary());
            }
        }));
        if res.is_err() {
            log::error!("noise suppression stopped: its thread panicked");
            watch.failed.store(true, Ordering::Relaxed);
        }
    })?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// White noise, uniform in ±`amp`.
    fn noise(len: usize, amp: f32, seed: &mut u32) -> Vec<f32> {
        (0..len)
            .map(|_| {
                *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (*seed as f32 / u32::MAX as f32 - 0.5) * 2.0 * amp
            })
            .collect()
    }

    /// Pink noise (-3 dB an octave, like room tone or a fan) at `dbfs` RMS
    /// (Paul Kellet's filter on white noise).
    fn pink(len: usize, dbfs: f32, seed: &mut u32) -> Vec<f32> {
        let mut b = [0f32; 7];
        let mut out: Vec<f32> = noise(len, 1.0, seed)
            .into_iter()
            .map(|x| {
                b[0] = 0.99886 * b[0] + x * 0.0555179;
                b[1] = 0.99332 * b[1] + x * 0.0750759;
                b[2] = 0.96900 * b[2] + x * 0.1538520;
                b[3] = 0.86650 * b[3] + x * 0.3104856;
                b[4] = 0.55000 * b[4] + x * 0.5329522;
                b[5] = -0.7616 * b[5] - x * 0.0168980;
                let p = b.iter().sum::<f32>() + x * 0.5362;
                b[6] = x * 0.115926;
                p
            })
            .collect();
        let gain = 10f32.powf(dbfs / 20.0) / (energy(&out) / len as f64).sqrt() as f32;
        out.iter_mut().for_each(|x| *x *= gain);
        out
    }

    fn energy(v: &[f32]) -> f64 {
        v.iter().map(|x| (*x as f64).powi(2)).sum()
    }

    fn db(a: f64, b: f64) -> f64 {
        10.0 * (a / b.max(1e-30)).log10()
    }

    /// Blocks until DeepFilterNet, if it is loading, is ready to take over.
    fn wait_for_load(d: &Denoiser) {
        while d.loading.as_ref().is_some_and(|(h, _)| !h.is_finished()) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Feeds mono `input` (timeline index = sample number) in chunks of
    /// `chunk` samples, calling `before` with each chunk's number first.
    /// Returns the output by timeline index (NaN where none was written),
    /// asserting that each piece continues where the previous one ended
    /// and that all is written up to the model's latency.
    fn run_through(d: &mut Denoiser, input: &[f32], chunk: usize, mut before: impl FnMut(&mut Denoiser, usize)) -> Vec<f32> {
        let mut y = vec![f32::NAN; input.len()];
        let (mut first, mut end, mut out) = (None::<i64>, None::<i64>, Vec::new());
        for (c, part) in input.chunks(chunk).enumerate() {
            before(d, c);
            let stereo: Vec<f32> = part.iter().flat_map(|&x| [x, x]).collect();
            if let Some(s) = d.process((c * chunk) as i64, &stereo, &mut out) {
                assert_eq!(s, end.unwrap_or(s), "output continues where it ended, chunk {c}");
                first.get_or_insert(s);
                for (i, f) in out.chunks_exact(2).enumerate() {
                    y[s as usize + i] = f[0];
                }
                end = Some(s + out.len() as i64 / 2);
            }
        }
        assert_eq!(first, Some(0), "output starts with the input");
        assert!(end.unwrap() >= input.len() as i64 - d.delay - d.hop as i64, "output keeps up");
        y
    }

    /// Loads the embedded model (also catches tract rejecting it in debug
    /// builds) and checks that pure noise is removed while a tone survives.
    #[test]
    fn model_loads_and_removes_noise() {
        let mut d = Denoiser::new(100).expect("model loads");
        let mut out = Vec::new();
        let mut seed = 7u32;
        let (mut noise_in, mut noise_out) = (0f64, 0f64);
        for block in 0..300 {
            let stereo: Vec<f32> = (0..480)
                .flat_map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    let x = (seed as f32 / u32::MAX as f32 - 0.5) * 0.05;
                    [x, x]
                })
                .collect();
            d.process(block * 480, &stereo, &mut out);
            if block > 50 {
                noise_in += stereo.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
                noise_out += out.iter().map(|x| (*x as f64).powi(2)).sum::<f64>();
            }
        }
        let reduction_db = 10.0 * (noise_in / noise_out.max(1e-12)).log10();
        assert!(reduction_db > 20.0, "noise only reduced by {reduction_db:.1} dB");
    }

    /// Output, the unprocessed tail at a bypass and the output after a
    /// resume follow each other on the timeline without holes or overlaps:
    /// with RNNoise, with DeepFilterNet, and with either one bypassed just
    /// after taking over from the other (its output not started yet).
    #[test]
    fn bypass_and_resume_keep_the_timeline() {
        for (strength, then) in [(20, None), (50, None), (38, Some(42)), (42, Some(38))] {
            let mut d = Denoiser::new(strength).expect("model loads");
            let mut out = Vec::new();
            // Not a multiple of the hop: a partial hop is pending at the bypass.
            let n = 441i64;
            let chunk = vec![0.01f32; n as usize * 2];
            let (mut idx, mut end) = (1000i64, None);
            let feed = |d: &mut Denoiser, idx: i64, end: &mut Option<i64>, out: &mut Vec<f32>| {
                if let Some(at) = d.process(idx, &chunk, out) {
                    assert_eq!(at, end.unwrap_or(at), "output continues where it ended");
                    *end = Some(at + out.len() as i64 / 2);
                }
            };
            for c in 0..20 {
                if let Some(s) = then.filter(|_| c == 19) {
                    d.set_strength(s);
                    wait_for_load(&d);
                }
                feed(&mut d, idx, &mut end, &mut out);
                if end.is_none() {
                    assert!(out.is_empty());
                }
                idx += n;
            }
            assert_eq!(matches!(d.model, Model::Deep(_)), then.unwrap_or(strength) > LIGHT_MAX, "switched");
            assert!(end.is_some());
            let at = d.bypass(&mut out).expect("tail");
            assert_eq!(Some(at), end);
            assert_eq!(at + out.len() as i64 / 2, idx, "tail reaches the end of the input");
            // Passed through meanwhile, then back to the model.
            idx += 10 * n;
            d.resume_at(idx, 1.0);
            end = Some(idx);
            for _ in 0..20 {
                feed(&mut d, idx, &mut end, &mut out);
                idx += n;
            }
            // Behind the input by the model's latency and at most a hop.
            assert!(end.unwrap() >= idx - d.delay - d.hop as i64, "output resumed");
        }
    }

    /// RNNoise outputs a hop as the next one goes in: its latency is one
    /// hop, and the denoiser's output lines up with the input on the
    /// timeline.
    #[test]
    fn light_latency_is_one_hop() {
        let hops = 200;
        let mut input = noise(hops * HOP, 0.01, &mut 5);
        for (x, v) in input[50 * HOP..].iter_mut().zip(vowel(100 * HOP)) {
            *x += v;
        }
        let lag_of = |y: &[f32], lags: std::ops::Range<i64>| {
            let corr = |lag: i64| (3 * HOP..input.len() - 3 * HOP).map(|n| y[n] as f64 * input[(n as i64 - lag) as usize] as f64).sum::<f64>();
            lags.max_by(|a, b| corr(*a).total_cmp(&corr(*b))).unwrap()
        };
        let mut m = Light::new();
        let mut y = vec![0.0; input.len()];
        for (x, o) in input.chunks(HOP).zip(y.chunks_mut(HOP)) {
            m.infer(x, o);
        }
        let lag = lag_of(&y, 0..3 * HOP as i64);
        println!("RNNoise latency: {lag} samples");
        assert_eq!(lag, LIGHT_DELAY as i64);
        let mut d = Denoiser::new(30).expect("model loads");
        let y = run_through(&mut d, &input, 441, |_, _| {});
        assert_eq!(lag_of(&y, -100..100), 0, "output aligned with the input");
    }

    /// RNNoise takes room noise down to about the attenuation limit (and
    /// not below) at every strength it is used for. For reference, what
    /// either model removes of louder steady noise with no limit: RNNoise
    /// leaves white noise at about -40..-55 dBFS and pink noise at about
    /// -30..-45 dBFS nearly as it is (it takes it for voice), where
    /// DeepFilterNet removes the white noise and part of the pink.
    #[test]
    fn light_reduces_noise_by_the_limit() {
        for strength in [0, 20, 30, 40] {
            let mut d = Denoiser::new(strength).expect("model loads");
            assert!(matches!(d.model, Model::Light(_)));
            let input = pink(400 * HOP, -55.0, &mut 3);
            let y = run_through(&mut d, &input, 441, |_, _| {});
            // After a second to settle.
            let span = 100 * HOP..395 * HOP;
            let reduction = db(energy(&input[span.clone()]), energy(&y[span]));
            let atten = atten_db(strength) as f64;
            println!("strength {strength}: room noise down {reduction:.1} dB, limit {atten:.1} dB");
            assert!(reduction > atten - 2.5 && reduction < atten + 0.5, "strength {strength}: noise down {reduction:.1} dB, limit {atten:.1} dB");
        }
        for (name, input) in [("white noise at -45 dBFS", noise(400 * HOP, 0.0097, &mut 4)), ("pink noise at -45 dBFS", pink(400 * HOP, -45.0, &mut 4))] {
            let mut deep = Deep::load(atten_db(100)).expect("model loads");
            let mut light = Light::new();
            let (mut yd, mut yl) = (vec![0.0; input.len()], vec![0.0; input.len()]);
            for ((x, d), l) in input.chunks(HOP).zip(yd.chunks_mut(HOP)).zip(yl.chunks_mut(HOP)) {
                deep.infer(x, d);
                light.infer(x, l);
            }
            let down = |y: &[f32], delay: usize| db(energy(&input[100 * HOP - delay..390 * HOP - delay]), energy(&y[100 * HOP..390 * HOP]));
            println!("{name}: RNNoise takes {:.1} dB off, DeepFilterNet {:.1} dB", down(&yl, LIGHT_DELAY), down(&yd, deep.delay()));
        }
    }

    /// A vowel in noise comes through RNNoise at its own level, and as
    /// itself: every 10 ms of it close to the clean vowel.
    #[test]
    fn light_keeps_the_vowel() {
        for strength in [0, 20, 40] {
            let mut d = Denoiser::new(strength).expect("model loads");
            let (at, len) = (150 * HOP, 100 * HOP);
            let mut input = pink(300 * HOP, -55.0, &mut 4);
            let voice = vowel(len);
            for (x, v) in input[at..].iter_mut().zip(&voice) {
                *x += v;
            }
            let y = run_through(&mut d, &input, 441, |_, _| {});
            let out = &y[at..at + len];
            let level = db(energy(out), energy(&voice));
            // How far each 10 ms of the output is from the clean vowel.
            let worst = out
                .chunks(HOP)
                .zip(voice.chunks(HOP))
                .map(|(o, v)| db(energy(&o.iter().zip(v).map(|(o, v)| o - v).collect::<Vec<_>>()), energy(v)))
                .fold(f64::MIN, f64::max);
            println!("strength {strength}: vowel level {level:+.1} dB, worst 10 ms off the clean vowel by {worst:.1} dB");
            assert!(level.abs() < 2.0, "strength {strength}: vowel level {level:+.1} dB");
            assert!(worst < -10.0, "strength {strength}: 10 ms of the vowel off by {worst:.1} dB");
        }
    }

    /// The strength crossing `LIGHT_MAX` each way, in noise and in a vowel:
    /// the models swap without a hole on the timeline, a burst or a dip.
    #[test]
    fn switching_models_keeps_the_output_continuous() {
        let hops = 800;
        let mut input = pink(hops * HOP, -55.0, &mut 9);
        let voice = vowel(100 * HOP);
        for at in [250, 500] {
            for (x, v) in input[at * HOP..].iter_mut().zip(&voice) {
                *x += v;
            }
        }
        // Where the strength changes (hop, strength), in noise and at the
        // loudest of a syllable (≈0.25 s into one).
        let plan = [(150, 42), (275, 38), (525, 42), (700, 38)];
        let chunk = 441;
        // What either model gives without a switch, to compare with.
        let light = run_through(&mut Denoiser::new(38).expect("model loads"), &input, chunk, |_, _| {});
        let deep = run_through(&mut Denoiser::new(42).expect("model loads"), &input, chunk, |_, _| {});
        // Level (dB) of hops `r` of an output.
        let level = |v: &[f32], r: std::ops::Range<usize>| db(energy(&v[r.start * HOP..r.end * HOP]), ((r.end - r.start) * HOP) as f64);
        // DeepFilterNet ready (and warmed up) right at the change, 3 hops
        // before it and 40 (as when it takes 0.4 s to load): it carries on
        // from its warm-up, runs again over the last hops it was warmed up
        // on, or catches up with the gap since.
        for early in [0, 3, 40] {
            let mut ready = None;
            let mut switched: Vec<(usize, bool)> = Vec::new();
            let mut d = Denoiser::new(38).expect("model loads");
            let y = run_through(&mut d, &input, chunk, |d, c| {
                for &(hop, s) in &plan {
                    let to_deep = s > LIGHT_MAX;
                    if to_deep && early > 0 && c == (hop - early) * HOP / chunk {
                        // Loaded and warmed up on the input so far, held back.
                        d.set_strength(s);
                        wait_for_load(d);
                        ready = d.loading.take();
                        d.set_strength(38);
                    }
                    if c == hop * HOP / chunk {
                        d.loading = d.loading.take().or(ready.take());
                        d.set_strength(s);
                        wait_for_load(d);
                        switched.push((hop, to_deep));
                    }
                }
                if let Some(&(hop, to_deep)) = switched.last() {
                    // Swapped at the first hop after the change.
                    assert!(c < hop * HOP / chunk + 2 || matches!(d.model, Model::Deep(_)) == to_deep, "chunk {c}: not swapped");
                }
            });
            assert_eq!(switched.len(), plan.len());
            for (hop, to_deep) in switched {
                let in_vowel = (250..350).contains(&hop) || (500..600).contains(&hop);
                let what = format!(
                    "{} to {}",
                    if in_vowel { "in a vowel," } else { "in noise," },
                    if to_deep { format!("DeepFilterNet (ready {early} hops early)") } else { "RNNoise".into() }
                );
                // No click: no step from one sample to the next much larger
                // than either model makes there.
                let r = (hop - 8) * HOP..(hop + 8) * HOP;
                let step = |v: &[f32]| r.clone().skip(1).map(|i| (v[i] - v[i - 1]).abs()).fold(0f32, f32::max);
                let (step, steps) = (step(&y), step(&light).max(step(&deep)));
                // No dip or burst where the models cross-fade: each 10 ms
                // near the levels before and after, or (DeepFilterNet may
                // call the synthetic vowel noise for a while, as it does
                // all along) the attenuation limit.
                let (before, after) = (level(&y, hop - 14..hop - 6), level(&y, hop + 4..hop + 12));
                let limit = level(&input, hop - 6..hop + 4) - atten_db(42) as f64;
                let (lo, hi) = (hop - 6..hop + 4).map(|h| level(&y, h..h + 1)).fold((f64::MAX, f64::MIN), |(lo, hi), l| (lo.min(l), hi.max(l)));
                // Settled at once: as loud as the same model running all
                // along, 100 ms at a time over the next 0.6 s. (Not for
                // DeepFilterNet in the vowel: how much of a synthetic vowel
                // it lets through depends on what it heard before.)
                let all_along = if to_deep { &deep } else { &light };
                let settle = (0..6)
                    .map(|k| level(&y, hop + 4 + 10 * k..hop + 14 + 10 * k) - level(all_along, hop + 4 + 10 * k..hop + 14 + 10 * k))
                    .fold(0f64, |m, d| if d.abs() > m.abs() { d } else { m });
                println!(
                    "{what}: largest step {step:.4} (models {steps:.4}); 10 ms levels {lo:.1}..{hi:.1} dB, {before:.1} dB before, {after:.1} dB after, limit {limit:.1} dB; then at most {settle:+.1} dB off the model running all along"
                );
                assert!(step < 1.5 * steps, "{what}: a step of {step:.4} (models {steps:.4})");
                assert!(
                    lo > before.min(after).min(limit) - 4.0 && hi < before.max(after) + 4.0,
                    "{what}: 10 ms at {lo:.1}..{hi:.1} dB, {before:.1} dB before, {after:.1} dB after, limit {limit:.1} dB"
                );
                assert!(settle.abs() < 3.0 || (to_deep && in_vowel), "{what}: {settle:+.1} dB off the model running all along");
            }
        }
    }

    /// Average cost of a hop for each model on the same input (noise and a
    /// vowel), single-threaded and interleaved so that both see the same
    /// load. For numbers that mean something, run it alone:
    /// `cargo test -p geniusclip-engine cost_per_hop -- --nocapture --test-threads=1`.
    #[test]
    fn cost_per_hop() {
        let t = Instant::now();
        let mut deep = Deep::load(atten_db(80)).expect("model loads");
        let load = t.elapsed();
        let mut light = Light::new();
        let hops = 1000;
        let mut input = noise(hops * HOP, 0.01, &mut 6);
        for (x, v) in input[300 * HOP..].iter_mut().zip(vowel(400 * HOP)) {
            *x += v;
        }
        let mut y = vec![0.0; HOP];
        let (mut t_deep, mut t_light) = (Duration::ZERO, Duration::ZERO);
        for (h, hop) in input.chunks(HOP).enumerate() {
            let t = Instant::now();
            deep.infer(hop, &mut y);
            let t2 = Instant::now();
            light.infer(hop, &mut y);
            // The first hops plan FFTs and fill caches.
            if h >= 50 {
                t_deep += t2 - t;
                t_light += t2.elapsed();
            }
        }
        let n = (hops - 50) as f64;
        let (us_deep, us_light) = (t_deep.as_secs_f64() * 1e6 / n, t_light.as_secs_f64() * 1e6 / n);
        println!(
            "per hop: DeepFilterNet {us_deep:.0} µs, RNNoise {us_light:.1} µs ({:.0} times less); DeepFilterNet loaded in {:.0} ms",
            us_deep / us_light,
            load.as_secs_f64() * 1e3
        );
        assert!(us_light * 4.0 < us_deep, "RNNoise {us_light:.1} µs a hop, DeepFilterNet {us_deep:.0} µs");
    }

    /// The gate's decisions from (lsnr, energy) per hop.
    #[test]
    fn gate_state_machine() {
        let mut g = Gate::default();
        for _ in 1..SLEEP_AFTER {
            assert!(!g.heard(-15.0, -50.0));
        }
        assert!(g.heard(-15.0, -50.0), "sleeps after ~300 ms of noise");
        assert!(!g.wakes(-47.0), "noise does not wake it");
        assert!(g.wakes(-42.0), "a hop 6+ dB above the floor wakes it");
        // Woken by a short sound the model calls noise (a key): asleep again
        // as soon as it has died away.
        for _ in 1..RESLEEP_AFTER {
            assert!(!g.heard(-15.0, -50.0));
        }
        assert!(g.heard(-15.0, -50.0), "asleep again after a click");
        assert!(g.wakes(-42.0));
        // Speech: the full count after it.
        g.heard(5.0, -30.0);
        for _ in 1..SLEEP_AFTER {
            assert!(!g.heard(-15.0, -50.0));
        }
        assert!(g.heard(-15.0, -50.0));
        g.wakes(-20.0);
        // Loud sounds the model calls noise (a rustle, a fan up close) keep
        // it awake while they last, and hardly lift the floor.
        for _ in 0..2 * SLEEP_AFTER {
            assert!(!g.heard(-15.0, -30.0));
        }
        assert!(g.floor.unwrap() < -35.0, "floor {:?}", g.floor);
        // What it saw, for the log.
        let c = g.counts;
        let quiet = 2 * SLEEP_AFTER + RESLEEP_AFTER;
        assert_eq!((c.wakes, c.asleep, c.speech, c.loud, c.quiet), (3, 1, 1, 2 * SLEEP_AFTER as u64, quiet as u64));
    }

    /// The end-of-session log line names what kept DeepFilterNet awake.
    #[test]
    fn summary_says_why_the_model_ran() {
        let mut d = Denoiser::new(80).expect("model loads");
        let (mut input, _) = typing(300, HOP, &mut 3);
        for (x, v) in input[100 * HOP..].iter_mut().zip(vowel(50 * HOP)) {
            *x += v;
        }
        run_through(&mut d, &input, HOP, |d, c| {
            if c == 250 {
                d.set_strength(20);
            }
        });
        let s = d.summary();
        println!("{s}");
        assert!(s.starts_with("the model ran on ") && s.contains(" wakes, ") && s.contains("speech ") && s.contains("RNNoise ran on 50 hops"), "{s}");
        let c = d.gate.counts;
        assert!(c.speech > 0 && c.wakes > 0 && c.asleep > 0, "{s}");
        assert_eq!(d.deep_hops + d.light_hops, 300);
    }

    /// Room noise with key clicks every 120..500 ms (typing, a game's keys).
    fn typing(hops: usize, hop: usize, seed: &mut u32) -> (Vec<f32>, Vec<bool>) {
        let mut rnd = || {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *seed as f32 / u32::MAX as f32
        };
        let len = hops * hop;
        let mut x: Vec<f32> = (0..len).map(|_| (rnd() - 0.5) * 0.006).collect();
        let mut click_hop = vec![false; hops];
        let mut at = (0.2 * RATE as f32) as usize;
        while at < len {
            // A 4 ms knock decaying over ~3 ms.
            for i in 0..(0.012 * RATE as f32) as usize {
                if let Some(s) = x.get_mut(at + i) {
                    *s += (rnd() - 0.5) * 0.4 * (-(i as f32) / (0.003 * RATE as f32)).exp();
                }
            }
            click_hop[at / hop] = true;
            at += ((0.12 + 0.38 * rnd()) * RATE as f32) as usize;
        }
        (x, click_hop)
    }

    /// Typing (or a game's keys) between words: the model sleeps through
    /// most of it, as each click is noise to it.
    #[test]
    fn typing_lets_the_model_sleep() {
        let mut d = Denoiser::new(80).expect("model loads");
        let hop = d.hop;
        let hops = 2000;
        let (mut input, clicks) = typing(hops, hop, &mut 7);
        // A word in the middle of it.
        let voice_at = 1000;
        for (i, v) in vowel(100 * hop).into_iter().enumerate() {
            input[voice_at * hop + i] += v;
        }
        let mut out = Vec::new();
        let mut asleep = 0;
        for (c, chunk) in input.chunks(hop).enumerate() {
            let stereo: Vec<f32> = chunk.iter().flat_map(|&x| [x, x]).collect();
            d.process((c * hop) as i64, &stereo, &mut out);
            asleep += d.gate.asleep as usize;
            if (voice_at..voice_at + 100).contains(&c) {
                assert!(!d.gate.asleep, "asleep in the word, hop {}", c - voice_at);
            }
        }
        let share = d.calls as f64 / hops as f64;
        println!("typing: model ran on {:.0}% of hops, asleep {:.0}%", share * 100.0, asleep as f64 * 100.0 / hops as f64);
        println!("typing: {}", d.summary());
        assert!(share < 0.5, "the model ran on {:.0}% of the hops", share * 100.0);
        // What the model says about click hops and the noise between them.
        let mut m = Deep::load(atten_db(80)).expect("model loads");
        let mut y = vec![0.0; hop];
        let (mut on_click, mut after, mut between) = (Vec::new(), Vec::new(), Vec::new());
        for (c, chunk) in input.chunks(hop).enumerate() {
            let lsnr = m.infer(chunk, &mut y);
            if clicks[c] {
                on_click.push(lsnr);
            } else if c > 0 && clicks[c - 1] {
                after.push(lsnr);
            } else {
                between.push(lsnr);
            }
        }
        let stats = |v: &[f32]| {
            let mut v = v.to_vec();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let below = v.iter().filter(|&&x| x < NOISE_LSNR).count() as f64 * 100.0 / v.len() as f64;
            format!("n {} median {:.1} p90 {:.1} below -10: {below:.0}%", v.len(), v[v.len() / 2], v[v.len() * 9 / 10])
        };
        println!("lsnr on a click hop: {}", stats(&on_click));
        println!("lsnr on the hop after: {}", stats(&after));
        println!("lsnr between clicks: {}", stats(&between));
    }

    /// A sung vowel ("ah"): a glottal pulse train with a gliding pitch
    /// through three formant resonators, in two syllables, ≈ -20 dBFS.
    fn vowel(len: usize) -> Vec<f32> {
        let sr = RATE as f32;
        let mut ys = [[0f32; 2]; 3];
        let (mut phase, mut out) = (0f32, Vec::with_capacity(len));
        for n in 0..len {
            let t = n as f32 / sr;
            phase += (130.0 + 25.0 * (std::f32::consts::TAU * 2.0 * t).sin()) / sr;
            let mut x = if phase >= 1.0 {
                phase -= 1.0;
                1.0
            } else {
                0.0
            };
            for (k, (f, bw)) in [(730.0f32, 90.0f32), (1090.0, 110.0), (2440.0, 170.0)].into_iter().enumerate() {
                let r = (-std::f32::consts::PI * bw / sr).exp();
                let c = 2.0 * r * (std::f32::consts::TAU * f / sr).cos();
                let y = x * (1.0 - r) + c * ys[k][0] - r * r * ys[k][1];
                ys[k] = [y, ys[k][0]];
                x = y;
            }
            // Two syllables with a short dip between them.
            let env = (std::f32::consts::PI * (t / 0.5).fract()).sin().max(0.15);
            out.push(x * env);
        }
        let rms = (out.iter().map(|x| x * x).sum::<f32>() / len as f32).sqrt();
        out.iter().map(|x| x * 0.1 / rms.max(1e-9)).collect()
    }

    /// Feeds noise, a voice-like sound and noise again through a gated and
    /// an ungated denoiser: the gated one sleeps through the noise, wakes at
    /// once for the voice, keeps the timeline, and sounds like the other.
    #[test]
    fn silence_gate_sleeps_and_wakes_cleanly() {
        let mut gated = Denoiser::new(80).expect("model loads");
        let mut plain = Denoiser::new(80).expect("model loads");
        plain.gated = false;
        let hop = gated.hop;
        let (noise_hops, voice_hops) = (200usize, 100usize);
        let total = 2 * noise_hops + voice_hops;
        let mut seed = 11u32;
        let mut input = Vec::with_capacity(total * hop);
        let voice = vowel(voice_hops * hop);
        for n in 0..total * hop {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let mut x = (seed as f32 / u32::MAX as f32 - 0.5) * 0.01;
            if let Some(v) = n.checked_sub(noise_hops * hop).and_then(|i| voice.get(i)) {
                x += v;
            }
            input.push(x);
        }
        // Timeline-indexed outputs; chunks of 10 ms like WASAPI's.
        let (mut ya, mut yb) = (vec![f32::NAN; input.len()], vec![f32::NAN; input.len()]);
        let (mut end_a, mut end_b) = (None::<i64>, None::<i64>);
        let mut asleep = Vec::new();
        let mut out = Vec::new();
        for (c, chunk) in input.chunks(hop).enumerate() {
            let stereo: Vec<f32> = chunk.iter().flat_map(|&x| [x, x]).collect();
            let at = (c * hop) as i64;
            for (d, y, end) in [(&mut gated, &mut ya, &mut end_a), (&mut plain, &mut yb, &mut end_b)] {
                if let Some(s) = d.process(at, &stereo, &mut out) {
                    assert_eq!(s, end.unwrap_or(s), "output continues where it ended");
                    for (i, f) in out.chunks_exact(2).enumerate() {
                        y[s as usize + i] = f[0];
                    }
                    *end = Some(s + out.len() as i64 / 2);
                }
            }
            asleep.push(gated.gate.asleep);
        }
        assert_eq!(end_a, end_b);
        // Asleep within ~0.5 s of noise, awake for the whole voice (woken
        // by its first hop), asleep again once the model has called the
        // noise after it noise for ~300 ms (its estimate settles slowly).
        assert!(asleep[50..noise_hops].iter().all(|&a| a), "sleeps through the first noise");
        assert!(asleep[noise_hops..noise_hops + voice_hops].iter().all(|&a| !a), "awake for the voice");
        assert!(asleep[noise_hops + voice_hops + 100..].iter().all(|&a| a), "sleeps again after it");
        let share = gated.calls as f64 / plain.calls as f64;
        assert!(share < 0.5, "the model ran on {:.0}% of the hops", share * 100.0);

        let energy = |f: &dyn Fn(usize) -> f32, r: std::ops::Range<usize>| r.map(|i| (f(i) as f64).powi(2)).sum::<f64>();
        // Asleep: the model's own result for noise, to rounding.
        let quiet = 60 * hop..(noise_hops - 3) * hop;
        let quiet_err = db(energy(&|i| ya[i] - yb[i], quiet.clone()), energy(&|i| input[i], quiet.clone()));
        // What comes out at the wake is still noise, faded from the sleeping
        // output to the pre-rolled model's: the same again. (Without the
        // pre-roll the model would start from where it fell asleep.)
        let wake = (noise_hops - 3) * hop..(noise_hops - 2) * hop;
        let wake_err = db(energy(&|i| ya[i] - yb[i], wake.clone()), energy(&|i| yb[i], wake.clone()));
        // The start of the voice is not held back more than by a model that
        // never slept. (Past the wake the two models' recurrent states
        // differ, and DeepFilterNet reacts to them strongly on a synthetic
        // vowel, so later samples are not compared.)
        let onset = noise_hops * hop..(noise_hops + 10) * hop;
        let onset_db = db(energy(&|i| ya[i], onset.clone()), energy(&|i| yb[i], onset.clone()));
        println!(
            "off the ungated model: asleep {quiet_err:.1} dB, wake {wake_err:.1} dB; voice onset {onset_db:+.1} dB vs never sleeping; model ran on {:.0}% of hops",
            share * 100.0
        );
        assert!(quiet_err < -80.0, "asleep output differs by {quiet_err:.1} dB");
        assert!(wake_err < -40.0, "output at the wake differs by {wake_err:.1} dB");
        assert!(onset_db > -3.0, "voice onset {onset_db:.1} dB lower");
    }
}
