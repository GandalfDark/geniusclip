//! Audio track tools for saved clips: list tracks, extract them for preview,
//! and trim with per-track volume (video is copied, audio re-encoded).

use crate::aac::{AudioEncoder, BLOCK, RATE};
use crate::denoise::Denoiser;
use crate::ffutil::*;
use crate::media::{dict_get, Input};
use crate::mux::Muxer;
use anyhow::{bail, Result};
use ffmpeg_sys_next as ff;
use std::collections::VecDeque;
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::ptr;

/// Titles of the audio tracks, in file order.
pub fn audio_tracks(path: &Path) -> Result<Vec<String>> {
    let input = Input::open(path)?;
    let mut out = Vec::new();
    unsafe {
        for &st in input.streams() {
            if (*(*st).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_AUDIO {
                out.push(dict_get((*st).metadata, "handler_name").unwrap_or_default());
            }
        }
    }
    Ok(out)
}

/// GeniusClip's own layout: a mixed track followed by the tracks it is the
/// sum of (game, mic if recorded, and Discord's voices when split off).
/// For it, the mix is rebuilt from the separate tracks. The mix's own title
/// is not checked: it names what went into it.
pub fn is_mix_layout(titles: &[String]) -> bool {
    let parts: Vec<&str> = titles.iter().skip(1).map(String::as_str).collect();
    matches!(parts[..], ["Game", "Mic"] | ["Game", "Voice"] | ["Game", "Mic", "Voice"])
}

/// A waveform slice gets about this many decoded packets at most (a slice
/// of a four-hour recording spans over 500 per track: every few is enough
/// to show its level).
const PEAK_PACKETS_PER_SLICE: f64 = 48.0;

/// The audio of a clip for the trim editor, in one read of the file: each
/// track copied into its own .m4a (no re-encode) to preview volumes live,
/// and its waveform, the peak level (0..1) in each of `buckets` equal
/// slices. Only audio is read: the demuxer skips over the video's bytes,
/// which are nearly all of the file. Tracks in `skip` get no file (an empty
/// path) and an empty waveform. `progress` gets 0..1 as the file is read.
pub fn prepare_tracks(
    path: &Path,
    out_dir: &Path,
    stem: &str,
    buckets: usize,
    skip: &[usize],
    progress: &mut dyn FnMut(f32),
) -> Result<(Vec<PathBuf>, Vec<Vec<f32>>)> {
    std::fs::create_dir_all(out_dir)?;
    let input = Input::open(path)?;
    unsafe {
        let duration = (*input.0).duration as f64 / ff::AV_TIME_BASE as f64;
        if !(duration > 0.0) || buckets == 0 {
            bail!("unknown duration");
        }
        let per_bucket = duration * RATE as f64 / buckets as f64;
        let mut files = Vec::new();
        let mut peaks: Vec<Vec<f32>> = Vec::new();
        // Per read stream: its track, muxer, decoder, time base, decode stride.
        struct Track {
            stream: usize,
            k: usize,
            mux: Muxer,
            dec: Option<CodecCtx>,
            tb: ff::AVRational,
            stride: u64,
            count: u64,
            next: i64,
        }
        let mut tracks: Vec<Track> = Vec::new();
        for (i, &st) in input.streams().iter().enumerate() {
            let par = (*st).codecpar;
            if (*par).codec_type != ff::AVMediaType::AVMEDIA_TYPE_AUDIO {
                (*st).discard = ff::AVDiscard::AVDISCARD_ALL;
                continue;
            }
            let k = files.len();
            files.push(PathBuf::new());
            peaks.push(Vec::new());
            if skip.contains(&k) {
                (*st).discard = ff::AVDiscard::AVDISCARD_ALL;
                continue;
            }
            let dst = out_dir.join(format!("{stem}_{k}.m4a"));
            let desc = StreamDesc { kind: StreamKind::Audio, params: CodecParams::from_params(par)?, time_base: (*st).time_base, title: String::new() };
            let mux = Muxer::create(&dst, &[desc], false, "")?;
            files[k] = dst;
            let codec = ff::avcodec_find_decoder((*par).codec_id);
            let dec = if codec.is_null() {
                None
            } else {
                let dec = CodecCtx(ff::avcodec_alloc_context3(codec));
                check(ff::avcodec_parameters_to_context(dec.0, par), "parameters_to_context")?;
                (*dec.0).pkt_timebase = (*st).time_base;
                check(ff::avcodec_open2(dec.0, codec, ptr::null_mut()), "open audio decoder")?;
                peaks[k] = vec![0f32; buckets];
                Some(dec)
            };
            let frame = if (*par).frame_size > 0 { (*par).frame_size } else { 1024 } as f64;
            let rate = if (*par).sample_rate > 0 { (*par).sample_rate } else { RATE as c_int } as f64;
            let per_slice = duration * rate / frame / buckets as f64;
            let stride = (per_slice / PEAK_PACKETS_PER_SLICE).floor().max(1.0) as u64;
            tracks.push(Track { stream: i, k, mux, dec, tb: (*st).time_base, stride, count: 0, next: 0 });
        }
        let pkt = AvPacket::new();
        let frame = AvFrame::new();
        let take = |f: *const ff::AVFrame, tb: ff::AVRational, slot: &mut Vec<f32>, next: &mut i64| {
            let f = &*f;
            if f.format != ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int {
                return;
            }
            let n = f.nb_samples as usize;
            let idx = if f.pts == ff::AV_NOPTS_VALUE { *next } else { rescale(f.pts, tb, q(1, RATE as i32)) };
            *next = idx + n as i64;
            for c in 0..(f.ch_layout.nb_channels.clamp(1, 2) as usize) {
                let s = std::slice::from_raw_parts(f.data[c] as *const f32, n);
                for (j, v) in s.iter().enumerate() {
                    let b = ((idx + j as i64).max(0) as f64 / per_bucket) as usize;
                    if let Some(p) = slot.get_mut(b) {
                        *p = p.max(v.abs());
                    }
                }
            }
        };
        let mut reported = 0.0f32;
        while ff::av_read_frame(input.0, pkt.0) >= 0 {
            let si = (*pkt.0).stream_index as usize;
            if let Some(t) = tracks.iter_mut().find(|t| t.stream == si) {
                let p = Packet::from_av(pkt.0, t.tb);
                t.mux.write(0, &p, 0)?;
                if let Some(dec) = &t.dec {
                    if t.count % t.stride == 0 && ff::avcodec_send_packet(dec.0, pkt.0) >= 0 {
                        while ff::avcodec_receive_frame(dec.0, frame.0) >= 0 {
                            take(frame.0, t.tb, &mut peaks[t.k], &mut t.next);
                            ff::av_frame_unref(frame.0);
                        }
                    }
                }
                t.count += 1;
                let done = (p.time_us as f64 / 1e6 / duration).clamp(0.0, 1.0) as f32;
                if done - reported >= 0.01 {
                    reported = done;
                    progress(done);
                }
            }
            ff::av_packet_unref(pkt.0);
        }
        for t in &mut tracks {
            if let Some(dec) = &t.dec {
                ff::avcodec_send_packet(dec.0, ptr::null());
                while ff::avcodec_receive_frame(dec.0, frame.0) >= 0 {
                    take(frame.0, t.tb, &mut peaks[t.k], &mut t.next);
                    ff::av_frame_unref(frame.0);
                }
            }
        }
        for t in tracks {
            t.mux.finish()?;
        }
        for p in peaks.iter_mut().flat_map(|t| t.iter_mut()) {
            *p = (p.min(1.0) * 1000.0).round() / 1000.0;
        }
        Ok((files, peaks))
    }
}

/// Decoded samples of one input track on the 48 kHz timeline.
struct Source {
    stream: usize,
    dec: CodecCtx,
    tb: ff::AVRational,
    /// Sample index of `buf[0]`, once known.
    first: Option<i64>,
    /// Interleaved stereo.
    buf: VecDeque<f32>,
    eof: bool,
    /// Noise suppression on the way in.
    clean: Option<Denoiser>,
}

impl Source {
    fn end(&self) -> Option<i64> {
        self.first.map(|f| f + (self.buf.len() / 2) as i64)
    }

    unsafe fn push_frame(&mut self, f: *const ff::AVFrame) {
        let f = &*f;
        let n = f.nb_samples as usize;
        let ch = f.ch_layout.nb_channels.max(1) as usize;
        let idx = if f.pts == ff::AV_NOPTS_VALUE { self.end().unwrap_or(0) } else { rescale(f.pts, self.tb, q(1, RATE as i32)) };
        let l = std::slice::from_raw_parts(f.data[0] as *const f32, n);
        let r = if ch > 1 { std::slice::from_raw_parts(f.data[1] as *const f32, n) } else { l };
        let samples = l.iter().zip(r).flat_map(|(l, r)| [*l, *r]);
        match self.clean.as_mut() {
            None => self.append(idx, samples),
            Some(d) => {
                let samples: Vec<f32> = samples.collect();
                let mut out = Vec::new();
                if let Some(at) = d.process(idx, &samples, &mut out) {
                    self.append(at, out.into_iter());
                }
            }
        }
    }

    fn append(&mut self, idx: i64, samples: impl Iterator<Item = f32>) {
        match self.end() {
            None => self.first = Some(idx),
            // Fill small gaps with silence; overlaps are trimmed.
            Some(e) if idx > e => self.buf.extend(std::iter::repeat(0.0).take(((idx - e) as usize).min(RATE as usize) * 2)),
            _ => {}
        }
        self.buf.extend(samples);
    }

    /// The input ended: what the noise suppression still holds comes out.
    fn finish(&mut self) {
        if let Some(mut d) = self.clean.take() {
            let mut out = Vec::new();
            // Past its latency (the current hop and three more at most).
            let next = d.next_index();
            if let Some(at) = d.process(next, &[0.0; 8 * 480], &mut out) {
                self.append(at, out.into_iter());
            }
        }
        self.eof = true;
    }

    /// Takes BLOCK stereo samples starting at `pos` (silence where missing).
    fn take(&mut self, pos: i64, out: &mut [f32]) {
        out.fill(0.0);
        let Some(first) = self.first else { return };
        // Drop anything before pos.
        if first < pos {
            let drop = (((pos - first) * 2) as usize).min(self.buf.len());
            self.buf.drain(..drop);
            self.first = Some(first + (drop / 2) as i64);
        }
        let first = self.first.unwrap();
        let offset = ((first - pos).max(0) * 2) as usize;
        let avail = self.buf.len().min(out.len().saturating_sub(offset));
        for i in 0..avail {
            out[offset + i] = self.buf[i];
        }
        let consumed = (pos + BLOCK as i64 - first).max(0) as usize * 2;
        let consumed = consumed.min(self.buf.len());
        self.buf.drain(..consumed);
        self.first = Some(first + (consumed / 2) as i64);
    }

    /// True when samples up to `until` are available (or the input ended).
    fn ready(&self, until: i64) -> bool {
        self.eof || self.end().is_some_and(|e| e >= until)
    }
}

/// What `export` does to a clip's audio.
#[derive(Default)]
pub struct AudioEdit<'a> {
    /// Per track (1.0 = unchanged, 0.0 = muted); tracks past the end stay as
    /// they are.
    pub gains: &'a [f32],
    /// Instead of the tracks' own titles.
    pub titles: Option<&'a [&'a str]>,
    /// Instead of the clip's own comment.
    pub comment: Option<&'a str>,
    /// Suppress noise in this track, at this strength.
    pub clean: Option<(usize, u32)>,
    /// Write only the first tracks (the others still count in the mix).
    pub keep: Option<usize>,
    /// The fast AAC coder: right after recording, when time matters.
    pub fast: bool,
}

/// Lossless video trim with re-encoded audio at the given per-track gains
/// (1.0 = unchanged, 0.0 = muted). With GeniusClip's mix layout, the mix
/// track is rebuilt as the sum of the tracks after it, each at its gain
/// (game × gains[1] + mic × gains[2] + …); gains[0] is not used.
pub fn trim_with_gains(input_path: &Path, output: &Path, start: f64, end: f64, gains: &[f32]) -> Result<()> {
    export(input_path, output, start, end, &AudioEdit { gains, ..Default::default() })
}

/// `trim_with_gains` with more to do to the audio.
pub fn export(input_path: &Path, output: &Path, start: f64, end: f64, edit: &AudioEdit) -> Result<()> {
    let gains = edit.gains;
    if end <= start {
        bail!("empty selection");
    }
    let input = Input::open(input_path)?;
    let start_us = (start * 1e6) as i64;
    let end_us = (end * 1e6) as i64;
    let start_s = (start * RATE as f64).round() as i64;
    let end_s = (end * RATE as f64).round() as i64;
    unsafe {
        let mut video: Option<(usize, StreamDesc)> = None;
        let mut sources: Vec<Source> = Vec::new();
        let mut titles = Vec::new();
        let mut bitrates = Vec::new();
        for (i, &st) in input.streams().iter().enumerate() {
            let par = (*st).codecpar;
            match (*par).codec_type {
                ff::AVMediaType::AVMEDIA_TYPE_VIDEO if video.is_none() => {
                    video = Some((i, StreamDesc { kind: StreamKind::Video, params: CodecParams::from_params(par)?, time_base: (*st).time_base, title: String::new() }));
                }
                ff::AVMediaType::AVMEDIA_TYPE_AUDIO => {
                    let codec = ff::avcodec_find_decoder((*par).codec_id);
                    if codec.is_null() {
                        bail!("no audio decoder");
                    }
                    let dec = CodecCtx(ff::avcodec_alloc_context3(codec));
                    check(ff::avcodec_parameters_to_context(dec.0, par), "parameters_to_context")?;
                    (*dec.0).pkt_timebase = (*st).time_base;
                    check(ff::avcodec_open2(dec.0, codec, ptr::null_mut()), "open audio decoder")?;
                    titles.push(dict_get((*st).metadata, "handler_name").unwrap_or_default());
                    bitrates.push(if (*par).bit_rate > 0 { (*par).bit_rate } else { 160_000 });
                    let clean = match edit.clean {
                        Some((k, strength)) if k == sources.len() => Some(Denoiser::new(strength)?),
                        _ => None,
                    };
                    sources.push(Source { stream: i, dec, tb: (*st).time_base, first: None, buf: VecDeque::new(), eof: false, clean });
                }
                _ => {}
            }
        }
        let Some((vidx, vdesc)) = video else { bail!("no video stream") };
        if let Some(t) = edit.titles.filter(|t| t.len() == titles.len()) {
            titles = t.iter().map(|t| t.to_string()).collect();
        }
        let remix = is_mix_layout(&titles);
        let gain: Vec<f32> = (0..titles.len()).map(|k| gains.get(k).copied().unwrap_or(1.0).clamp(0.0, 4.0)).collect();

        let mut encoders = Vec::new();
        let mut descs = vec![vdesc];
        for (k, t) in titles.iter().enumerate().take(edit.keep.unwrap_or(titles.len())) {
            // A one-off export: the default coder's quality is worth its time.
            let enc = AudioEncoder::new(bitrates[k].clamp(96_000, 256_000), edit.fast)?;
            descs.push(StreamDesc { kind: StreamKind::Audio, params: enc.params.clone(), time_base: enc.time_base, title: t.clone() });
            encoders.push(enc);
        }
        let comment = edit.comment.map(String::from).or_else(|| dict_get((*input.0).metadata, "comment")).unwrap_or_default();
        let mut mux = Muxer::create(output, &descs, false, &comment)?;

        ff::av_seek_frame(input.0, -1, start_us * ff::AV_TIME_BASE as i64 / 1_000_000, ff::AVSEEK_FLAG_BACKWARD as c_int);
        let pkt = AvPacket::new();
        let frame = AvFrame::new();
        let mut seen_key = false;
        let mut video_done = false;
        let mut pos = start_s;
        let n = sources.len();
        let mut blocks = vec![vec![0f32; BLOCK * 2]; n];
        let mut outs = vec![vec![0f32; BLOCK * 2]; n];

        // Mixes and encodes every block whose input samples are all available.
        let mut produce = |sources: &mut Vec<Source>, mux: &mut Muxer, encoders: &mut Vec<AudioEncoder>, pos: &mut i64| -> Result<()> {
            while *pos < end_s && sources.iter().all(|s| s.ready(*pos + BLOCK as i64)) {
                for (k, s) in sources.iter_mut().enumerate() {
                    s.take(*pos, &mut blocks[k]);
                }
                for k in 0..n {
                    let (src, g) = if remix && k == 0 { (None, 0.0) } else { (Some(k), gain[k]) };
                    if let Some(src) = src {
                        for i in 0..BLOCK * 2 {
                            outs[k][i] = (blocks[src][i] * g).clamp(-1.0, 1.0);
                        }
                    }
                }
                if remix {
                    for i in 0..BLOCK * 2 {
                        let sum = (2..n).fold(blocks[1][i] * gain[1], |s, k| s + blocks[k][i] * gain[k]);
                        outs[0][i] = sum.clamp(-1.0, 1.0);
                    }
                }
                for (k, enc) in encoders.iter_mut().enumerate() {
                    let mut res = Ok(());
                    enc.encode(&outs[k], *pos - start_s, &mut |p| {
                        if res.is_ok() {
                            res = mux.write(1 + k, &p, 0);
                        }
                    })?;
                    res?;
                }
                *pos += BLOCK as i64;
            }
            Ok(())
        };

        while ff::av_read_frame(input.0, pkt.0) >= 0 {
            let si = (*pkt.0).stream_index as usize;
            if si == vidx {
                let p = Packet::from_av(pkt.0, descs[0].time_base);
                ff::av_packet_unref(pkt.0);
                if p.time_us > end_us {
                    video_done = true;
                } else if seen_key || p.key {
                    seen_key = true;
                    mux.write(0, &p, start_us)?;
                }
            } else if let Some(s) = sources.iter_mut().find(|s| s.stream == si) {
                if ff::avcodec_send_packet(s.dec.0, pkt.0) >= 0 {
                    while ff::avcodec_receive_frame(s.dec.0, frame.0) >= 0 {
                        s.push_frame(frame.0);
                        ff::av_frame_unref(frame.0);
                    }
                }
                ff::av_packet_unref(pkt.0);
            } else {
                ff::av_packet_unref(pkt.0);
            }
            produce(&mut sources, &mut mux, &mut encoders, &mut pos)?;
            if video_done && pos >= end_s {
                break;
            }
        }
        // Drain decoders, then finish the audio up to the end with silence.
        for s in sources.iter_mut() {
            ff::avcodec_send_packet(s.dec.0, ptr::null());
            while ff::avcodec_receive_frame(s.dec.0, frame.0) >= 0 {
                s.push_frame(frame.0);
                ff::av_frame_unref(frame.0);
            }
            s.finish();
        }
        produce(&mut sources, &mut mux, &mut encoders, &mut pos)?;
        for (k, enc) in encoders.iter_mut().enumerate() {
            let mut res = Ok(());
            enc.flush(&mut |p| {
                if res.is_ok() {
                    res = mux.write(1 + k, &p, 0);
                }
            });
            res?;
        }
        mux.finish()?;
    }
    Ok(())
}


/// A slowed-down copy of a clip, `factor` (2 or 4) times longer. The video's
/// frames are copied as they are and only shown longer (a 120 fps recording
/// at half speed plays at 60), the audio is stretched with it, so it sounds
/// lower, like slow motion in a film, and re-encoded.
pub fn slow_down(input_path: &Path, output: &Path, factor: u32) -> Result<()> {
    if !(2..=8).contains(&factor) {
        bail!("slow-down factor {factor}");
    }
    let input = Input::open(input_path)?;
    unsafe {
        struct Track {
            stream: usize,
            out: usize,
            dec: CodecCtx,
            enc: AudioEncoder,
            stretch: Stretch,
            /// Stretched samples waiting for a whole block, interleaved stereo.
            queue: VecDeque<f32>,
            /// Next output sample's position (48 kHz), the encoder's pts.
            pts: i64,
        }
        let mut descs = Vec::new();
        let mut video: Option<(usize, ff::AVRational)> = None;
        let mut tracks: Vec<Track> = Vec::new();
        for (i, &st) in input.streams().iter().enumerate() {
            let par = (*st).codecpar;
            match (*par).codec_type {
                ff::AVMediaType::AVMEDIA_TYPE_VIDEO if video.is_none() => {
                    video = Some((i, (*st).time_base));
                    descs.push(StreamDesc { kind: StreamKind::Video, params: CodecParams::from_params(par)?, time_base: (*st).time_base, title: String::new() });
                }
                ff::AVMediaType::AVMEDIA_TYPE_AUDIO => {
                    let codec = ff::avcodec_find_decoder((*par).codec_id);
                    if codec.is_null() {
                        bail!("no audio decoder");
                    }
                    let dec = CodecCtx(ff::avcodec_alloc_context3(codec));
                    check(ff::avcodec_parameters_to_context(dec.0, par), "parameters_to_context")?;
                    (*dec.0).pkt_timebase = (*st).time_base;
                    check(ff::avcodec_open2(dec.0, codec, ptr::null_mut()), "open audio decoder")?;
                    let bitrate = if (*par).bit_rate > 0 { (*par).bit_rate } else { 160_000 };
                    let enc = AudioEncoder::new(bitrate.clamp(96_000, 256_000), false)?;
                    let title = dict_get((*st).metadata, "handler_name").unwrap_or_default();
                    descs.push(StreamDesc { kind: StreamKind::Audio, params: enc.params.clone(), time_base: enc.time_base, title });
                    tracks.push(Track { stream: i, out: descs.len() - 1, dec, enc, stretch: Stretch::new(factor), queue: VecDeque::new(), pts: 0 });
                }
                _ => {}
            }
        }
        let Some((vidx, vtb)) = video else { bail!("no video stream") };
        let comment = dict_get((*input.0).metadata, "comment").unwrap_or_default();
        let mut mux = Muxer::create(output, &descs, false, &comment)?;
        let k = factor as i64;

        let pkt = AvPacket::new();
        let frame = AvFrame::new();
        let mut block = vec![0f32; BLOCK * 2];
        // Encodes the whole blocks the track has queued (the rest too at the end).
        let drain = |t: &mut Track, mux: &mut Muxer, block: &mut Vec<f32>, last: bool| -> Result<()> {
            while t.queue.len() >= BLOCK * 2 || (last && !t.queue.is_empty()) {
                let n = t.queue.len().min(BLOCK * 2);
                block.fill(0.0);
                for (i, v) in t.queue.drain(..n).enumerate() {
                    block[i] = v;
                }
                let mut res = Ok(());
                t.enc.encode(block, t.pts, &mut |p| {
                    if res.is_ok() {
                        res = mux.write(t.out, &p, 0);
                    }
                })?;
                res?;
                t.pts += BLOCK as i64;
            }
            Ok(())
        };
        let decoded = |t: &mut Track| {
            while ff::avcodec_receive_frame(t.dec.0, frame.0) >= 0 {
                let f = &*frame.0;
                if f.format == ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int {
                    let n = f.nb_samples as usize;
                    let l = std::slice::from_raw_parts(f.data[0] as *const f32, n);
                    let r = if f.ch_layout.nb_channels > 1 { std::slice::from_raw_parts(f.data[1] as *const f32, n) } else { l };
                    for i in 0..n {
                        t.stretch.push(l[i], r[i], &mut t.queue);
                    }
                }
                ff::av_frame_unref(frame.0);
            }
        };
        while ff::av_read_frame(input.0, pkt.0) >= 0 {
            let si = (*pkt.0).stream_index as usize;
            if si == vidx {
                let mut p = Packet::from_av(pkt.0, vtb);
                p.pts *= k;
                p.dts *= k;
                p.duration *= k;
                p.time_us *= k;
                mux.write(0, &p, 0)?;
            } else if let Some(t) = tracks.iter_mut().find(|t| t.stream == si) {
                if ff::avcodec_send_packet(t.dec.0, pkt.0) >= 0 {
                    decoded(t);
                }
                drain(t, &mut mux, &mut block, false)?;
            }
            ff::av_packet_unref(pkt.0);
        }
        for t in tracks.iter_mut() {
            ff::avcodec_send_packet(t.dec.0, ptr::null());
            decoded(t);
            drain(t, &mut mux, &mut block, true)?;
            let mut res = Ok(());
            let out = t.out;
            t.enc.flush(&mut |p| {
                if res.is_ok() {
                    res = mux.write(out, &p, 0);
                }
            });
            res?;
        }
        mux.finish()?;
    }
    Ok(())
}

/// Stretches stereo audio `factor` times by linear interpolation: the
/// samples are played slower, so the pitch drops with the speed.
struct Stretch {
    step: f64,
    /// Position of the next output sample, in input samples after `prev`.
    at: f64,
    prev: Option<(f32, f32)>,
}

impl Stretch {
    fn new(factor: u32) -> Stretch {
        Stretch { step: 1.0 / factor as f64, at: 0.0, prev: None }
    }

    /// Takes the next input sample; queues the output samples that fall
    /// between the previous one and it.
    fn push(&mut self, l: f32, r: f32, out: &mut VecDeque<f32>) {
        let Some((pl, pr)) = self.prev.replace((l, r)) else { return };
        while self.at < 1.0 {
            let t = self.at as f32;
            out.push_back(pl + (l - pl) * t);
            out.push_back(pr + (r - pr) * t);
            self.at += self.step;
        }
        self.at -= 1.0;
    }
}

#[cfg(test)]
mod stretch_tests {
    use super::*;

    #[test]
    fn stretches_by_the_factor_and_interpolates() {
        let mut s = Stretch::new(4);
        let mut out = VecDeque::new();
        for i in 0..101 {
            s.push(i as f32, -(i as f32), &mut out);
        }
        // 100 intervals, 4 output samples each.
        assert_eq!(out.len() / 2, 400);
        let v: Vec<f32> = out.iter().step_by(2).copied().take(6).collect();
        assert_eq!(v, vec![0.0, 0.25, 0.5, 0.75, 1.0, 1.25]);
        assert_eq!(out[1], -0.0);
        assert_eq!(out[3], -0.25);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_layouts() {
        let is_mix = |t: &[&str]| is_mix_layout(&t.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(is_mix(&["Game + Mic", "Game", "Mic"]));
        assert!(is_mix(&["Game + Voice + Mic", "Game", "Mic", "Voice"]));
        assert!(is_mix(&["Game + Voice", "Game", "Voice"]));
        assert!(!is_mix(&[]));
        assert!(!is_mix(&["Game"]));
        assert!(!is_mix(&["Game", "Mic"]));
        assert!(!is_mix(&["SoundHandler", "SoundHandler", "SoundHandler"]));
        assert!(!is_mix(&["Game + Mic", "Game", "Mic", "Mic"]));
    }
}
