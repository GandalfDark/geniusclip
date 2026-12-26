//! AAC encoding, and which audio tracks a clip gets.

use crate::config::EngineConfig;
use crate::ffutil::*;
use anyhow::{bail, Result};
use ffmpeg_sys_next as ff;
use std::ffi::c_int;
use std::ptr;
use std::sync::Arc;

pub const RATE: i64 = 48_000;
pub(crate) const BLOCK: usize = 1024;

pub(crate) struct AudioEncoder {
    pub(crate) ctx: CodecCtx,
    frame: AvFrame,
    pkt: AvPacket,
    pub params: Arc<CodecParams>,
    pub time_base: ff::AVRational,
}

unsafe impl Send for AudioEncoder {}

impl AudioEncoder {
    /// `fast`: live capture, where up to four tracks are encoded all the
    /// time. The fast coder takes well under half the CPU of the default
    /// (two-loop) one, with no audible difference at these bitrates.
    pub fn new(bitrate: i64, fast: bool) -> Result<Self> {
        unsafe {
            let codec = ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_AAC);
            if codec.is_null() {
                bail!("AAC encoder missing");
            }
            let ctx = CodecCtx(ff::avcodec_alloc_context3(codec));
            let c = &mut *ctx.0;
            c.sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
            c.sample_rate = RATE as c_int;
            ff::av_channel_layout_default(&mut c.ch_layout, 2);
            c.bit_rate = bitrate;
            c.time_base = q(1, RATE as i32);
            c.flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as c_int;
            if fast {
                set_opt(c.priv_data, "aac_coder", "fast");
            }
            check(ff::avcodec_open2(ctx.0, codec, ptr::null_mut()), "avcodec_open2(aac)")?;

            let frame = AvFrame::new();
            let f = &mut *frame.0;
            f.nb_samples = (*ctx.0).frame_size.max(BLOCK as c_int);
            f.format = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as c_int;
            ff::av_channel_layout_default(&mut f.ch_layout, 2);
            f.sample_rate = RATE as c_int;
            check(ff::av_frame_get_buffer(frame.0, 0), "av_frame_get_buffer")?;

            Ok(AudioEncoder {
                params: CodecParams::from_context(ctx.0)?,
                time_base: (*ctx.0).time_base,
                ctx,
                frame,
                pkt: AvPacket::new(),
            })
        }
    }

    /// Encodes one block of interleaved stereo samples (BLOCK frames) at `pts`.
    /// Drains the encoder's delayed frames at the end of a stream.
    pub(crate) fn flush(&mut self, out: &mut dyn FnMut(Packet)) {
        unsafe {
            ff::avcodec_send_frame(self.ctx.0, ptr::null());
            while ff::avcodec_receive_packet(self.ctx.0, self.pkt.0) >= 0 {
                out(Packet::from_av(self.pkt.0, self.time_base));
                ff::av_packet_unref(self.pkt.0);
            }
        }
    }

    pub(crate) fn encode(&mut self, interleaved: &[f32], pts: i64, out: &mut dyn FnMut(Packet)) -> Result<()> {
        unsafe {
            check(ff::av_frame_make_writable(self.frame.0), "av_frame_make_writable")?;
            let f = &mut *self.frame.0;
            let n = (interleaved.len() / 2).min(f.nb_samples as usize);
            let l = std::slice::from_raw_parts_mut(f.data[0] as *mut f32, n);
            let r = std::slice::from_raw_parts_mut(f.data[1] as *mut f32, n);
            for i in 0..n {
                l[i] = interleaved[i * 2];
                r[i] = interleaved[i * 2 + 1];
            }
            f.pts = pts;
            let res = ff::avcodec_send_frame(self.ctx.0, self.frame.0);
            if res < 0 && !is_eagain(res) {
                check(res, "avcodec_send_frame(aac)")?;
            }
            loop {
                let r = ff::avcodec_receive_packet(self.ctx.0, self.pkt.0);
                if is_eagain(r) || r == ff::AVERROR_EOF {
                    break;
                }
                check(r, "avcodec_receive_packet(aac)")?;
                out(Packet::from_av(self.pkt.0, self.time_base));
                ff::av_packet_unref(self.pkt.0);
            }
            Ok(())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum TrackMix {
    Mix,
    System,
    Mic,
    Voice,
}

/// Bits per second of all the audio tracks for the config.
pub fn audio_bitrate(cfg: &EngineConfig) -> i64 {
    layout(cfg).iter().map(|t| t.2).sum()
}

/// The audio tracks for the config: (content, title, bitrate). A mix comes
/// first, followed by the tracks it is made of when they are kept apart;
/// `remix::is_mix_layout` must recognize every such layout.
pub(crate) fn layout(cfg: &EngineConfig) -> Vec<(TrackMix, &'static str, i64)> {
    let voice = cfg.voice_track();
    let mut tracks = Vec::new();
    match (cfg.system_audio, cfg.mic) {
        (true, true) => {
            tracks.push((TrackMix::Mix, if voice { "Game + Voice + Mic" } else { "Game + Mic" }, 192_000));
            if cfg.separate_tracks {
                tracks.push((TrackMix::System, "Game", 160_000));
                tracks.push((TrackMix::Mic, "Mic", 128_000));
            }
        }
        (true, false) if voice => {
            tracks.push((TrackMix::Mix, "Game + Voice", 192_000));
            tracks.push((TrackMix::System, "Game", 160_000));
        }
        (true, false) => tracks.push((TrackMix::System, "Game", 192_000)),
        (false, true) => tracks.push((TrackMix::Mic, "Mic", 160_000)),
        (false, false) => {}
    }
    if voice {
        tracks.push((TrackMix::Voice, "Voice", 128_000));
    }
    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without the voice track the layouts are what they always were, and
    /// the trim editor rebuilds the mix of every layout that has one.
    #[test]
    fn track_layouts() {
        let titles = |system_audio, mic, separate_tracks, voice_separate| {
            let cfg = EngineConfig { system_audio, mic, separate_tracks, voice_separate, ..Default::default() };
            layout(&cfg).iter().map(|t| t.1.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(titles(true, true, true, false), ["Game + Mic", "Game", "Mic"]);
        assert_eq!(titles(true, true, false, false), ["Game + Mic"]);
        assert_eq!(titles(true, false, true, false), ["Game"]);
        assert_eq!(titles(false, true, true, false), ["Mic"]);
        assert!(titles(false, false, true, false).is_empty());
        assert_eq!(titles(true, true, true, true), ["Game + Voice + Mic", "Game", "Mic", "Voice"]);
        assert_eq!(titles(true, false, true, true), ["Game + Voice", "Game", "Voice"]);
        // Without separate tracks (or system audio) the setting changes nothing.
        assert_eq!(titles(true, true, false, true), ["Game + Mic"]);
        assert_eq!(titles(true, false, false, true), ["Game"]);
        assert_eq!(titles(false, true, true, true), ["Mic"]);
        for sys in [true, false] {
            for mic in [true, false] {
                for voice in [true, false] {
                    let t = titles(sys, mic, true, voice);
                    assert_eq!(crate::remix::is_mix_layout(&t), t.len() > 1, "{t:?}");
                }
            }
        }
    }
}
