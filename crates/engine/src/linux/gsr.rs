//! gpu-screen-recorder: its command line, what it reports about the system,
//! and the socket it is controlled through.

use crate::aac::TrackMix;
use crate::config::{output_size, target_bitrate, Codec, EngineConfig};
use crate::types::{AudioDevice, MonitorInfo};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// The "monitor" that lets the desktop's own dialog pick what is shared.
pub const PORTAL: &str = "portal";

/// Discord's official client and the usual others, as PipeWire names them.
const DISCORD_APPS: &[&str] = &["Discord", "WEBRTC VoiceEngine", "vesktop", "Vesktop", "equibop", "legcord"];

/// The first version with a control socket.
const MIN_VERSION: (u32, u32) = (6, 0);

pub fn command() -> Command {
    let mut c = Command::new(std::env::var_os("GENIUSCLIP_RECORDER").unwrap_or_else(|| "gpu-screen-recorder".into()));
    c.stdin(Stdio::null());
    c
}

/// Runs a query and returns what it prints; an error when that is only a
/// complaint. Bounded: a hung graphics driver must not hang the app.
fn query(args: &[&str]) -> Result<String> {
    let mut child = command().args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().context("gpu-screen-recorder isn't installed")?;
    let read = |out: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            if let Some(mut out) = out {
                let _ = out.read_to_end(&mut s);
            }
            String::from_utf8_lossy(&s).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|o| Box::new(o) as _));
    let err = read(child.stderr.take().map(|o| Box::new(o) as _));
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if child.try_wait()?.is_some() {
            let out = out.join().unwrap_or_default();
            if out.trim().is_empty() {
                let err = err.join().unwrap_or_default();
                if let Some(why) = err.lines().find_map(|l| l.split_once("gsr error:")) {
                    bail!("capture isn't possible: {}", why.1.trim());
                }
            }
            return Ok(out);
        }
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            bail!("gpu-screen-recorder {} doesn't answer", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What the recorder says about this PC (asked once: it opens the GPU).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub version: String,
    pub wayland: bool,
    /// Sound of single apps can be told apart (PipeWire).
    pub app_audio: bool,
    /// "nvidia", "amd", "intel"
    pub vendor: String,
    pub codecs: Vec<String>,
}

fn parse_info(text: &str) -> Info {
    let mut info = Info::default();
    let mut section = "";
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(name) = line.strip_prefix("section=") {
            section = name;
            continue;
        }
        let (key, value) = line.split_once('|').unwrap_or((line, ""));
        match (section, key) {
            ("system_info", "display_server") => info.wayland = value == "wayland",
            ("system_info", "supports_app_audio") => info.app_audio = value == "yes",
            ("system_info", "gsr_version") => info.version = value.into(),
            ("gpu_info", "vendor") => info.vendor = value.into(),
            ("video_codecs", _) => info.codecs.push(key.into()),
            _ => {}
        }
    }
    info
}

pub fn info() -> Result<Info> {
    static INFO: OnceLock<Info> = OnceLock::new();
    if let Some(i) = INFO.get() {
        return Ok(i.clone());
    }
    let i = parse_info(&query(&["--info"])?);
    if i.version.is_empty() && i.codecs.is_empty() {
        bail!("gpu-screen-recorder reports nothing about this PC");
    }
    log::info!("gpu-screen-recorder {}: {:?} GPU, {}, app audio {}, codecs {:?}", i.version, i.vendor, if i.wayland { "Wayland" } else { "X11" }, i.app_audio, i.codecs);
    Ok(INFO.get_or_init(|| i).clone())
}

impl Info {
    pub fn check_version(&self) -> Result<()> {
        let mut parts = self.version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
        let v = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
        if v < MIN_VERSION {
            bail!("gpu-screen-recorder {} is too old: {}.{} or newer is needed", self.version, MIN_VERSION.0, MIN_VERSION.1);
        }
        Ok(())
    }

    fn vendor_id(&self) -> u32 {
        match self.vendor.as_str() {
            "nvidia" => 0x10DE,
            "amd" => 0x1002,
            "intel" => 0x8086,
            _ => 0,
        }
    }

    /// The GPU encodes the codec.
    pub fn encodes(&self, codec: Codec) -> bool {
        self.codecs.iter().any(|c| c == codec_name(codec))
    }

    /// Whole monitors can be captured without asking anyone: on X11 with
    /// NVIDIA always, else through the helper that a package gave the right
    /// to read the screen (`gsr-kms-server`; without it a password is asked).
    pub fn captures_monitors(&self) -> bool {
        (!self.wayland && self.vendor == "nvidia") || helper_allowed()
    }
}

fn codec_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    }
}

/// Every program of this name in PATH, in its order.
fn in_path(name: &str) -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).map(|d| d.join(name)).filter(|p| p.is_file()).collect()
}

/// A `gsr-kms-server` that may read the screen: packages give it the right
/// when they install it; on NixOS the one in the recorder's own package has
/// none, and a wrapper elsewhere has it.
fn helper_allowed() -> bool {
    let beside = in_path("gpu-screen-recorder").into_iter().filter_map(|p| Some(p.canonicalize().ok()?.with_file_name("gsr-kms-server")));
    let wrapper = PathBuf::from("/run/wrappers/bin/gsr-kms-server");
    beside.chain(in_path("gsr-kms-server")).chain([wrapper]).any(|p| may_read_screen(&p))
}

/// The file has a capability, or runs as root.
fn may_read_screen(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if path.metadata().is_ok_and(|m| m.uid() == 0 && m.permissions().mode() & 0o4000 != 0) {
        return true;
    }
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    unsafe { libc::getxattr(path.as_ptr(), c"security.capability".as_ptr(), std::ptr::null_mut(), 0) > 0 }
}

fn parse_monitors(text: &str) -> Vec<(String, u32, u32)> {
    text.lines()
        .filter_map(|l| {
            let (name, size) = l.trim().split_once('|')?;
            // Cameras are listed too: "/dev/video0|1280x720@30hz|mjpeg".
            if name.starts_with('/') {
                return None;
            }
            let (w, h) = size.split('|').next()?.split_once('x')?;
            Some((name.to_string(), w.parse().ok()?, h.parse().ok()?))
        })
        .collect()
}

/// What can be captured right now. Asked for every start: monitors come and
/// go, and the desktop's screen sharing may not be up yet at login.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sources {
    pub monitors: Vec<(String, u32, u32)>,
    pub portal: bool,
}

pub fn sources() -> Result<Sources> {
    let text = query(&["--list-capture-options"])?;
    let mut s = parse_sources(&text);
    // On X11 with NVIDIA the options name only "screen".
    if s.monitors.is_empty() {
        s.monitors = parse_monitors(&query(&["--list-monitors"]).unwrap_or_default());
    }
    Ok(s)
}

fn parse_sources(text: &str) -> Sources {
    Sources { monitors: parse_monitors(text), portal: text.lines().any(|l| l.trim() == PORTAL) }
}

/// The monitors, and on Wayland the desktop's own picker (`PORTAL`).
pub fn list_monitors() -> Result<Vec<MonitorInfo>> {
    let info = info()?;
    let sources = sources()?;
    let mut mons: Vec<MonitorInfo> = sources
        .monitors
        .into_iter()
        .enumerate()
        .map(|(i, (name, width, height))| MonitorInfo {
            id: name.clone(),
            name,
            width,
            height,
            x: 0,
            y: 0,
            // The one recorded when none is picked.
            primary: i == 0,
            hdr: false,
            adapter: info.vendor.to_uppercase(),
            vendor_id: info.vendor_id(),
            refresh_hz: 0.0,
        })
        .collect();
    if sources.portal {
        let (width, height) = mons.first().map_or((1920, 1080), |m| (m.width, m.height));
        mons.push(MonitorInfo { id: PORTAL.into(), name: PORTAL.into(), width, height, primary: mons.is_empty(), x: 0, y: 0, hdr: false, adapter: info.vendor.to_uppercase(), vendor_id: info.vendor_id(), refresh_hz: 0.0 });
    }
    Ok(mons)
}

fn parse_devices(text: &str, capture: bool) -> Vec<AudioDevice> {
    text.lines()
        .filter_map(|l| {
            let (id, name) = l.trim().split_once('|')?;
            // The defaults are what "not picked" records.
            if id.is_empty() || id == "default_output" || id == "default_input" {
                return None;
            }
            // An output is recorded from its monitor.
            let output = id.ends_with(".monitor");
            (output != capture).then(|| AudioDevice {
                id: id.into(),
                name: name.trim_start_matches("Monitor of ").into(),
                is_default: false,
                bluetooth: id.contains("bluez"),
            })
        })
        .collect()
}

pub fn list_audio_devices(capture: bool) -> Result<Vec<AudioDevice>> {
    Ok(parse_devices(&query(&["--list-audio-devices"])?, capture))
}

/// The codecs the GPU can encode.
pub fn supported_codecs(_monitor: Option<&str>) -> Result<Vec<Codec>> {
    let info = info()?;
    let mut codecs: Vec<Codec> = [Codec::H264, Codec::Hevc, Codec::Av1].into_iter().filter(|c| info.encodes(*c)).collect();
    // Without a hardware encoder H.264 is encoded on the CPU.
    if !codecs.contains(&Codec::H264) {
        codecs.insert(0, Codec::H264);
    }
    Ok(codecs)
}

/// The GPU encodes H.264; else the CPU has to.
pub fn has_hw_encoder() -> bool {
    info().is_ok_and(|i| i.encodes(Codec::H264))
}

/// What to capture for the setting: a monitor's name, "screen" (the first
/// one) or the portal; and its size.
pub fn source(cfg: &EngineConfig, info: &Info, there: &Sources) -> (String, (u32, u32)) {
    let first = there.monitors.first().map_or((1920, 1080), |m| (m.1, m.2));
    match cfg.monitor.as_deref() {
        Some(PORTAL) => (PORTAL.into(), first),
        // A monitor that isn't there now (unplugged): the first one.
        Some(id) if there.monitors.iter().any(|m| m.0 == id) => {
            let size = there.monitors.iter().find(|m| m.0 == id).map_or(first, |m| (m.1, m.2));
            (id.into(), size)
        }
        _ if there.portal && !info.captures_monitors() => (PORTAL.into(), first),
        _ => ("screen".into(), first),
    }
}

/// Leaves out sound devices that aren't there: the recorder would refuse to
/// start over one (a headset that was unplugged, a PC without a microphone).
pub fn drop_missing_devices(cfg: &mut EngineConfig) {
    let Ok(text) = query(&["--list-audio-devices"]) else { return };
    fit_devices(cfg, &parse_devices(&text, false), &parse_devices(&text, true));
}

fn fit_devices(cfg: &mut EngineConfig, outputs: &[AudioDevice], inputs: &[AudioDevice]) {
    let fit = |on: &mut bool, picked: &mut Option<String>, there: &[AudioDevice], what: &str| {
        if !*on {
            return;
        }
        if there.is_empty() {
            log::warn!("no {what}: recording without it");
            *on = false;
        } else if picked.as_ref().is_some_and(|id| !there.iter().any(|d| d.id == *id)) {
            log::warn!("the {what} picked isn't there: using the default one");
            *picked = None;
        }
    };
    fit(&mut cfg.system_audio, &mut cfg.system_device, outputs, "sound output");
    fit(&mut cfg.mic, &mut cfg.mic_device, inputs, "microphone");
}

/// The recorder's audio arguments, one track each.
fn audio_source(track: TrackMix, cfg: &EngineConfig, voice: bool) -> String {
    let device = |id: &Option<String>, default: &str| id.as_ref().map_or(default.to_string(), |id| format!("device:{id}"));
    let system = device(&cfg.system_device, "default_output");
    let mic = device(&cfg.mic_device, "default_input");
    let apps = |kind: &str| DISCORD_APPS.iter().map(|a| format!("{kind}:{a}")).collect::<Vec<_>>().join("|");
    match track {
        TrackMix::Mix if cfg.mic => format!("{system}|{mic}"),
        TrackMix::Mix => system,
        TrackMix::System if voice => apps("app-inverse"),
        TrackMix::System => system,
        TrackMix::Mic => mic,
        TrackMix::Voice => apps("app"),
    }
}

/// Arguments for a capture of `source` with these audio tracks. `size` is
/// the source's own.
pub fn capture_args(cfg: &EngineConfig, info: &Info, source: &str, size: (u32, u32), tracks: &[TrackMix], token: &Path) -> Vec<String> {
    let codec = if info.encodes(cfg.codec) { cfg.codec } else { Codec::H264 };
    let sized = EngineConfig { codec, ..cfg.clone() };
    let (w, h) = output_size(&sized, size.0, size.1);
    let kbps = target_bitrate(&sized, w, h, cfg.fps) / 1000;
    let yes_no = |on: bool| if on { "yes" } else { "no" }.to_string();
    let mut a: Vec<String> = vec!["-w".into(), source.into()];
    let mut arg = |k: &str, v: String| a.extend([k.to_string(), v]);
    arg("-f", cfg.fps.clamp(10, 240).to_string());
    arg("-fm", if cfg.constant_fps { "cfr" } else { "vfr" }.into());
    if (w, h) != (size.0 & !1, size.1 & !1) {
        arg("-s", format!("{w}x{h}"));
    }
    arg("-k", codec_name(codec).into());
    arg("-bm", "cbr".into());
    arg("-q", kbps.to_string());
    arg("-keyint", "1".into());
    arg("-cursor", yes_no(cfg.capture_cursor));
    arg("-c", "mp4".into());
    arg("-ac", "aac".into());
    arg("-fallback-cpu-encoding", "yes".into());
    arg("-v", "yes".into());
    if source == PORTAL {
        // The desktop asks once; after that the same choice is used again.
        arg("-restore-portal-session", "yes".into());
        arg("-portal-session-token-filepath", token.to_string_lossy().into_owned());
    }
    let voice = tracks.contains(&TrackMix::Voice);
    for t in tracks {
        arg("-a", audio_source(*t, cfg, voice));
    }
    a
}

/// One request on the control socket; returns the reply's data.
pub fn request(sock: &Path, name: &str, data: Value, timeout: Duration) -> Result<Value> {
    let mut s = UnixStream::connect(sock).context("the recorder doesn't answer")?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut line = json!({ "id": 1, "name": name, "data": data }).to_string();
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).context("the recorder doesn't answer")?;
    parse_reply(&reply).with_context(|| name.to_string())
}

fn parse_reply(line: &str) -> Result<Value> {
    let mut v: Value = serde_json::from_str(line.trim()).with_context(|| format!("unexpected reply {line:?}"))?;
    if v["result"] == "ok" {
        return Ok(v["data"].take());
    }
    let why = ["message", "data", "error"].iter().find_map(|k| v[*k].as_str()).unwrap_or("refused");
    bail!("{why}")
}

/// Why the recorder ended, by its exit code.
pub fn exit_reason(code: Option<i32>) -> &'static str {
    match code {
        Some(2) => "capture isn't supported on this system",
        Some(3) => "capture failed while running",
        Some(22) => "the graphics device can't be used",
        Some(50) => "capture: an audio device or the screen sharing dialog failed",
        Some(51) => "capture: the monitor wasn't found",
        Some(52 | 54) => "no hardware encoder for this codec",
        Some(53) => "capture: the resolution isn't supported by the encoder",
        Some(60) => "screen sharing was declined",
        None => "capture ended by a signal",
        _ => "capture ended unexpectedly",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "section=system_info\ndisplay_server|wayland\nsupports_app_audio|yes\nis_steam_deck|no\ngsr_version|6.2.4\nsection=gpu_info\nvendor|amd\ncard_path|/dev/dri/card1\nsection=video_codecs\nh264\nh264_software\nhevc\nsection=capture_options\nDP-1|2560x1440\nregion\nportal\n";

    #[test]
    fn info_sections() {
        let i = parse_info(INFO);
        assert_eq!((i.version.as_str(), i.wayland, i.app_audio, i.vendor.as_str()), ("6.2.4", true, true, "amd"));
        assert!(i.encodes(Codec::Hevc) && !i.encodes(Codec::Av1));
        assert!(i.check_version().is_ok());
        assert!(Info { version: "5.13.8".into(), ..i }.check_version().is_err());
    }

    #[test]
    fn lists() {
        assert_eq!(parse_monitors("DP-1|2560x1440\nHDMI-A-1|1920x1080\nbad\n"), [("DP-1".into(), 2560, 1440), ("HDMI-A-1".into(), 1920, 1080)]);
        let text = "default_output|Default output\ndefault_input|Default input\nalsa_output.pci.monitor|Monitor of Speakers\nbluez_input.AA|Headset\n";
        let out = parse_devices(text, false);
        assert_eq!((out.len(), out[0].name.as_str(), out[0].bluetooth), (1, "Speakers", false));
        let mic = parse_devices(text, true);
        assert_eq!((mic.len(), mic[0].id.as_str(), mic[0].bluetooth), (1, "bluez_input.AA", true));
    }

    #[test]
    fn what_is_captured() {
        let info = parse_info(INFO);
        let there = parse_sources("DP-1|2560x1440\nHDMI-A-1|1920x1080\nregion\n/dev/video0|1280x720@30hz|mjpeg\nportal\n");
        assert_eq!((there.monitors.len(), there.portal), (2, true));
        let pick = |m: Option<&str>| source(&EngineConfig { monitor: m.map(String::from), ..Default::default() }, &info, &there);
        assert_eq!(pick(Some("HDMI-A-1")), ("HDMI-A-1".into(), (1920, 1080)));
        assert_eq!(pick(Some(PORTAL)).0, PORTAL);
        // An unplugged one: whatever no choice would give.
        assert_eq!(pick(Some("DP-9")), pick(None));
    }

    #[test]
    fn missing_devices_are_left_out() {
        let dev = |id: &str| AudioDevice { id: id.into(), name: id.into(), is_default: false, bluetooth: false };
        let mut cfg = EngineConfig { mic_device: Some("headset".into()), system_device: Some("tv".into()), ..Default::default() };
        fit_devices(&mut cfg, &[dev("tv")], &[dev("webcam")]);
        assert_eq!((cfg.system_device.as_deref(), cfg.mic, cfg.mic_device.as_deref()), (Some("tv"), true, None));
        fit_devices(&mut cfg, &[dev("tv")], &[]);
        assert!(cfg.system_audio && !cfg.mic);
    }

    #[test]
    fn arguments() {
        let info = parse_info(INFO);
        let cfg = EngineConfig { codec: Codec::Av1, resolution: crate::config::Resolution::P1080, voice_separate: true, ..Default::default() };
        let tracks = [TrackMix::Mix, TrackMix::System, TrackMix::Mic, TrackMix::Voice];
        let a = capture_args(&cfg, &info, "DP-1", (2560, 1440), &tracks, Path::new("/t"));
        let value = |k: &str| a.iter().position(|x| x == k).map(|i| a[i + 1].as_str());
        // AV1 isn't among the codecs: H.264 instead.
        assert_eq!((value("-w"), value("-k"), value("-s")), (Some("DP-1"), Some("h264"), Some("1920x1080")));
        assert_eq!(value("-restore-portal-session"), None);
        let audio: Vec<&str> = a.iter().zip(a.iter().skip(1)).filter(|(k, _)| *k == "-a").map(|(_, v)| v.as_str()).collect();
        assert_eq!((audio.len(), audio[0], audio[2]), (4, "default_output|default_input", "default_input"));
        assert!(audio[1].starts_with("app-inverse:Discord|") && audio[3].starts_with("app:Discord|"));
        let native = capture_args(&EngineConfig::default(), &info, PORTAL, (2560, 1440), &[], Path::new("/t"));
        assert!(!native.contains(&"-s".to_string()) && native.contains(&"/t".to_string()) && !native.contains(&"-a".to_string()));
    }

    #[test]
    fn replies() {
        assert_eq!(parse_reply("{\"id\":1,\"result\":\"ok\",\"data\":\"/a.mp4\"}\n").unwrap(), "/a.mp4");
        assert!(parse_reply("{\"id\":1,\"result\":\"error\",\"message\":\"no frames\"}").unwrap_err().to_string().contains("no frames"));
        assert!(parse_reply("nonsense").is_err());
    }
}
