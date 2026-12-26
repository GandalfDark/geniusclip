//! The engine on Linux: one gpu-screen-recorder process keeps the replay
//! (and records at the same time when asked), another one records while the
//! replay is off. Same interface as the Windows engine.

use super::finish::{finish, Tracks};
use super::gsr::{self, Info, Sources, PORTAL};
use super::pulse::MicMonitor;
use crate::config::{output_size, Codec, EngineConfig};
use crate::denoise::DenoiseControl;
use crate::types::{EngineEvent, EngineStatus, MonitorEvent, SaveOutcome};
use anyhow::{anyhow, bail, Context, Result};
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type EventSink = Arc<dyn Fn(EngineEvent) + Send + Sync>;

/// A continuation clip shorter than this is not worth a file.
const MIN_NEW: Duration = Duration::from_secs(1);
/// The recorder writes a long replay from RAM to a slow disk.
const SAVE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the recorder gets to stop: a recording's index is written then.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
/// Quitting waits this long for clips being finished; what isn't done by then
/// is found in the scratch folder at the next start.
const QUIT_WAIT: Duration = Duration::from_secs(20);
/// A capture that ran this long worked: a later end starts the count of
/// failures over.
const PROVEN: Duration = Duration::from_secs(30);

fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs([1, 2, 5, 15, 30][(failures.saturating_sub(1) as usize).min(4)])
}

/// Starts processes from one thread that lives as long as the app: they are
/// told to stop when their parent *thread* ends, so a crash of the app
/// doesn't leave the screen being recorded.
fn spawn(command: Command) -> std::io::Result<Child> {
    type Request = (Command, Sender<std::io::Result<Child>>);
    static SPAWNER: OnceLock<Mutex<Sender<Request>>> = OnceLock::new();
    let spawner = SPAWNER.get_or_init(|| {
        let (tx, rx) = channel::<Request>();
        let _ = std::thread::Builder::new().name("gc-spawn".into()).spawn(move || {
            for (mut c, reply) in rx {
                unsafe {
                    c.pre_exec(|| {
                        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGINT);
                        Ok(())
                    });
                }
                let _ = reply.send(c.spawn());
            }
        });
        Mutex::new(tx)
    });
    let gone = || std::io::Error::other("the process starter is gone");
    let (tx, rx) = channel();
    spawner.lock().send((command, tx)).map_err(|_| gone())?;
    rx.recv().map_err(|_| gone())?
}

/// A running recorder.
struct Run {
    pid: i32,
    /// Its control socket (a replay has one).
    sock: PathBuf,
    /// One request at a time: the recorder refuses a second save meanwhile.
    talk: Mutex<()>,
    /// Requests on their way: stopping it would lose what they ask for.
    asked: (Mutex<usize>, Condvar),
    /// Where it writes.
    scratch: PathBuf,
    tracks: Tracks,
    source: String,
    size: (u32, u32),
    encoder: String,
    fallback: Option<Codec>,
    started: Instant,
    /// When the first frames were reported: before that a dialog may be open.
    capturing: Mutex<Option<Instant>>,
    fps: AtomicU32,
    /// Asked to stop: its end is no failure.
    stopping: AtomicBool,
    /// The last error it printed.
    said: Mutex<String>,
    ended: (Mutex<bool>, Condvar),
}

/// A request to a recorder, from the moment it is decided on.
struct Asked(Arc<Run>);

impl Asked {
    fn new(run: &Arc<Run>) -> Asked {
        *run.asked.0.lock() += 1;
        Asked(run.clone())
    }

    fn request(self, name: &str, data: Value, timeout: Duration) -> Result<Value> {
        let _one_at_a_time = self.0.talk.lock();
        gsr::request(&self.0.sock, name, data, timeout)
    }

    /// A request that ends in a file. It gets a name of its own before the
    /// next request: the recorder's go by the second.
    fn file(self, name: &str, data: Value, timeout: Duration) -> Result<PathBuf> {
        let _one_at_a_time = self.0.talk.lock();
        let path = saved_path(gsr::request(&self.0.sock, name, data, timeout)?)?;
        let recording = path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Video_"));
        let own = path.with_file_name(format!("{}_{}.mp4", if recording { "Video" } else { "Replay" }, unique()));
        std::fs::rename(&path, &own).with_context(|| format!("rename {}", path.display()))?;
        Ok(own)
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        *self.0.asked.0.lock() -= 1;
        self.0.asked.1.notify_all();
    }
}

impl Run {
    fn busy(&self) -> bool {
        *self.asked.0.lock() > 0
    }

    /// Waits until nothing is asked of it any more.
    fn wait_idle(&self) {
        let until = Instant::now() + SAVE_TIMEOUT;
        let mut asked = self.asked.0.lock();
        while *asked > 0 && !self.asked.1.wait_until(&mut asked, until).timed_out() {}
    }

    fn signal(&self, sig: i32) {
        // Not once it is gone: the pid may belong to someone else.
        if !*self.ended.0.lock() {
            unsafe { libc::kill(self.pid, sig) };
        }
    }

    fn wait(&self, timeout: Duration) -> bool {
        let mut ended = self.ended.0.lock();
        let until = Instant::now() + timeout;
        while !*ended {
            if self.ended.1.wait_until(&mut ended, until).timed_out() {
                return *ended;
            }
        }
        true
    }

    fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.signal(libc::SIGINT);
        if !self.wait(STOP_TIMEOUT) {
            log::warn!("the recorder doesn't stop: ended by force");
            self.signal(libc::SIGKILL);
            self.wait(Duration::from_secs(2));
        }
        let _ = std::fs::remove_file(&self.sock);
    }

    /// Lines like "gsr info: update fps: 60, damage fps: 58" every second, and
    /// messages.
    fn heard(&self, line: &str) {
        if let Some(fps) = line.split_once("update fps:").and_then(|(_, r)| r.trim().split([',', ' ']).next()?.parse::<f32>().ok()) {
            self.fps.store(fps.to_bits(), Ordering::Relaxed);
            self.capturing.lock().get_or_insert_with(Instant::now);
            return;
        }
        // Apps of the voices track that don't run, and a list of those that do.
        if line.contains("no audio application with the name") || line.starts_with("  ") {
            return;
        }
        if line.contains("gsr error:") {
            log::warn!("recorder: {line}");
            *self.said.lock() = line.split("gsr error:").nth(1).unwrap_or(line).trim().to_string();
        } else if !line.trim().is_empty() {
            log::info!("recorder: {line}");
        }
    }
}

struct Recording {
    path: PathBuf,
    comment: String,
    since: Instant,
    /// The process of its own, and its file; None: the replay's.
    own: Option<(Arc<Run>, PathBuf)>,
    /// The replay process it is part of.
    run: Arc<Run>,
}

struct State {
    cfg: EngineConfig,
    replay_seconds: u32,
    replay_enabled: bool,
    paused: bool,
    scratch: PathBuf,
    run: Option<Arc<Run>>,
    recording: Option<Recording>,
    /// Footage before this moment is saved already, or was cleared.
    saved_until: Option<Instant>,
    cleared: Option<Instant>,
    last_error: Option<String>,
    failures: u32,
    /// Changes with every start and stop: a retry planned before is void.
    generation: u64,
    /// The user said no to screen sharing: not asked again until they turn
    /// the replay on or change the settings.
    declined: bool,
    /// Capturing a monitor directly didn't work here; the portal is tried.
    use_portal: bool,
}

struct Inner {
    st: Mutex<State>,
    events: EventSink,
    denoise: Arc<DenoiseControl>,
    monitor: Mutex<Option<MicMonitor>>,
    /// Clips being finished.
    writers: Mutex<Vec<JoinHandle<()>>>,
}

pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    pub fn new(events: impl Fn(EngineEvent) + Send + Sync + 'static) -> Engine {
        crate::ffutil::quiet_logs();
        Engine {
            inner: Arc::new(Inner {
                st: Mutex::new(State {
                    cfg: EngineConfig::default(),
                    replay_seconds: 300,
                    replay_enabled: false,
                    paused: false,
                    scratch: runtime_dir(),
                    run: None,
                    recording: None,
                    saved_until: None,
                    cleared: None,
                    last_error: None,
                    failures: 0,
                    generation: 0,
                    declined: false,
                    use_portal: false,
                }),
                events: Arc::new(events),
                denoise: Arc::default(),
                monitor: Mutex::new(None),
                writers: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Where the recorder writes before a clip is finished: on the clips'
    /// drive, as a long recording may not fit elsewhere.
    pub fn set_scratch(&self, dir: PathBuf) {
        self.inner.st.lock().scratch = dir;
    }

    pub fn configure(&self, cfg: EngineConfig, replay_seconds: u32) -> Result<()> {
        warm_up();
        let inner = &self.inner;
        inner.denoise.set(cfg.noise_suppression, cfg.noise_strength);
        let mut st = inner.st.lock();
        // A folder that went bad (its drive is gone) has to be left; a good
        // one may stay where it is until the next start.
        let homeless = st.run.as_ref().is_some_and(|r| r.scratch != st.scratch && !writable(&r.scratch));
        let same = st.cfg.same_pipeline(&cfg) && st.replay_seconds == replay_seconds && !homeless;
        st.cfg = cfg;
        st.replay_seconds = replay_seconds;
        if !same {
            st.declined = false;
            st.use_portal = false;
            inner.stop_replay(&mut st);
        }
        let res = inner.sync(&mut st);
        drop(st);
        inner.emit_status();
        res
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        let mut st = self.inner.st.lock();
        if st.paused == paused {
            return Ok(());
        }
        st.paused = paused;
        let res = self.inner.sync(&mut st);
        drop(st);
        self.inner.emit_status();
        res
    }

    pub fn clear_replay(&self) {
        self.inner.st.lock().cleared = Some(Instant::now());
    }

    pub fn set_replay_enabled(&self, on: bool) -> Result<()> {
        if on {
            warm_up();
        }
        let mut st = self.inner.st.lock();
        st.replay_enabled = on;
        st.declined = false;
        st.failures = 0;
        if !on {
            st.last_error = None;
        }
        let res = self.inner.sync(&mut st);
        drop(st);
        self.inner.emit_status();
        res
    }

    pub fn status(&self) -> EngineStatus {
        self.inner.status()
    }

    /// Saves the last `seconds` (default: the whole replay) to `path` in the
    /// background. With `continue_after_last`, footage already saved by the
    /// previous clip is skipped, so the new clip starts where that one ended.
    pub fn save_replay(&self, path: PathBuf, seconds: Option<u32>, comment: String, continue_after_last: bool) -> Result<SaveOutcome> {
        let (asked, cfg, ask, before) = {
            let mut st = self.inner.st.lock();
            let run = st.run.clone().ok_or_else(|| anyhow!("replay buffer is off"))?;
            let begun = (*run.capturing.lock()).ok_or_else(|| anyhow!("replay buffer is empty"))?;
            let floor = begun.max(st.cleared.unwrap_or(begun));
            let from = if continue_after_last { floor.max(st.saved_until.unwrap_or(floor)) } else { floor };
            let there = from.elapsed();
            if there < MIN_NEW {
                if from > floor {
                    return Ok(SaveOutcome::NothingNew);
                }
                bail!("replay buffer is empty");
            }
            let want = Duration::from_secs(seconds.unwrap_or(st.replay_seconds).into());
            // All there is needs no number; whole seconds otherwise.
            let ask = (want < there || from > begun).then(|| want.min(there).as_secs_f64().ceil() as u32);
            (Asked::new(&run), st.cfg.clone(), ask, st.saved_until.replace(Instant::now()))
        };
        let inner = self.inner.clone();
        self.inner.write("gc-save", move || {
            let tracks = asked.0.tracks.clone();
            let res = (|| {
                let mut data = json!({ "restart-replay": false });
                if let Some(s) = ask {
                    data["seconds"] = s.into();
                }
                let raw = asked.file("save-replay", data, SAVE_TIMEOUT)?;
                finish(&raw, &path, &tracks, &cfg, &comment)
            })();
            match res {
                Ok((path, seconds)) => (inner.events)(EngineEvent::ClipSaved { path, seconds }),
                Err(e) => {
                    // Not saved after all: let the next clip cover this footage.
                    inner.st.lock().saved_until = before;
                    (inner.events)(EngineEvent::ClipFailed { error: format!("{}: {e:#}", path.display()) });
                }
            }
        })?;
        Ok(SaveOutcome::Started)
    }

    pub fn is_recording(&self) -> bool {
        self.inner.st.lock().recording.is_some()
    }

    pub fn start_recording(&self, path: PathBuf, comment: String) -> Result<()> {
        warm_up();
        let inner = &self.inner;
        let mut st = inner.st.lock();
        if st.recording.is_some() {
            bail!("already recording");
        }
        // The replay's process records alongside; without one, a process of
        // its own does.
        let recording = match st.run.clone().filter(|r| r.capturing.lock().is_some()) {
            Some(run) => {
                Asked::new(&run).request("start-replay-recording", Value::Null, Duration::from_secs(10))?;
                Recording { path: path.clone(), comment, since: Instant::now(), own: None, run }
            }
            None => {
                let file = st.scratch.join(format!("Video_{}.mp4", unique()));
                let run = inner.start(&mut st, Some(&file))?;
                Recording { path: path.clone(), comment, since: Instant::now(), own: Some((run.clone(), file)), run }
            }
        };
        st.recording = Some(recording);
        drop(st);
        (inner.events)(EngineEvent::RecordingStarted { path });
        inner.emit_status();
        Ok(())
    }

    pub fn stop_recording(&self) -> Result<()> {
        let mut st = self.inner.st.lock();
        let rec = st.recording.take().ok_or_else(|| anyhow!("not recording"))?;
        self.inner.finish_recording(rec, st.cfg.clone())?;
        drop(st);
        self.inner.emit_status();
        Ok(())
    }

    pub fn screenshot(&self, path: PathBuf) -> Result<()> {
        let (run, cfg, scratch, portal) = {
            let st = self.inner.st.lock();
            (st.run.clone(), st.cfg.clone(), st.scratch.clone(), st.use_portal)
        };
        let inner = self.inner.clone();
        self.inner.write("gc-shot", move || {
            let res = shoot(run.as_ref(), &cfg, portal, &scratch, &path);
            (inner.events)(match res {
                Ok(()) => EngineEvent::ScreenshotSaved { path },
                Err(e) => EngineEvent::ScreenshotFailed { error: format!("{}: {e:#}", path.display()) },
            });
        })
    }

    pub fn start_mic_monitor(&self, on_event: impl Fn(MonitorEvent) + Send + 'static) -> Result<()> {
        let cfg = self.inner.st.lock().cfg.clone();
        let mut slot = self.inner.monitor.lock();
        slot.take();
        *slot = Some(MicMonitor::start(cfg.mic_device, cfg.mic_volume, self.inner.denoise.clone(), Box::new(on_event))?);
        Ok(())
    }

    pub fn stop_mic_monitor(&self) {
        self.inner.monitor.lock().take();
    }

    pub fn shutdown(&self) {
        self.stop_mic_monitor();
        let mut st = self.inner.st.lock();
        st.replay_enabled = false;
        if let Some(rec) = st.recording.take() {
            let cfg = st.cfg.clone();
            if let Err(e) = self.inner.finish_recording(rec, cfg) {
                log::warn!("finish recording: {e:#}");
            }
        }
        drop(st);
        // Clips on their way to the disk first: they need the recorder.
        let until = Instant::now() + QUIT_WAIT;
        let done = || self.inner.writers.lock().iter().all(JoinHandle::is_finished);
        while !done() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        let run = self.inner.st.lock().run.take();
        if let Some(run) = run {
            run.stop();
        }
        if !done() {
            log::warn!("quit with clips unfinished: they are recovered at the next start");
        }
    }
}

impl Inner {
    fn emit_status(&self) {
        (self.events)(EngineEvent::Status(self.status()));
    }

    fn status(&self) -> EngineStatus {
        let st = self.st.lock();
        let run = st.run.as_ref();
        let capturing = run.and_then(|r| *r.capturing.lock());
        let since = capturing.map(|c| c.max(st.cleared.unwrap_or(c)));
        EngineStatus {
            running: capturing.is_some(),
            replay_enabled: st.replay_enabled,
            replay_seconds: st.replay_seconds,
            recording: st.recording.is_some(),
            recording_seconds: st.recording.as_ref().map_or(0.0, |r| r.since.elapsed().as_secs_f64()),
            buffer_seconds: since.map_or(0.0, |s| s.elapsed().as_secs_f64().min(st.replay_seconds.into())),
            encoder: run.map(|r| r.encoder.clone()).unwrap_or_default(),
            width: run.map_or(0, |r| r.size.0),
            height: run.map_or(0, |r| r.size.1),
            fps: run.map_or(0.0, |r| f32::from_bits(r.fps.load(Ordering::Relaxed))),
            paused: st.paused,
            last_error: st.last_error.clone(),
            noise_unavailable: st.cfg.noise_suppression && self.denoise.failed(),
            codec_fallback: run.and_then(|r| r.fallback),
            ..Default::default()
        }
    }

    /// Runs work that ends in a file; `shutdown` waits for it.
    fn write(&self, name: &str, work: impl FnOnce() + Send + 'static) -> Result<()> {
        let mut writers = self.writers.lock();
        writers.retain(|w| !w.is_finished());
        writers.push(std::thread::Builder::new().name(name.into()).spawn(move || {
            crate::prio::below_normal();
            work()
        })?);
        Ok(())
    }

    /// Starts or stops the replay as the state wants it.
    fn sync(self: &Arc<Self>, st: &mut State) -> Result<()> {
        let want = st.replay_enabled && !st.paused;
        if !want {
            // A recording in the replay's process keeps it; the end of the
            // recording comes back here.
            if !st.recording.as_ref().is_some_and(|r| r.own.is_none()) {
                self.stop_replay(st);
            }
            return Ok(());
        }
        if st.run.is_some() || st.declined {
            return Ok(());
        }
        st.generation += 1;
        match self.start(st, None) {
            Ok(run) => {
                st.run = Some(run);
                st.saved_until = None;
                st.cleared = None;
                Ok(())
            }
            Err(e) => {
                // The desktop, the GPU or the clips drive may just not be
                // ready yet (started at login).
                st.last_error = Some(format!("{e:#}"));
                st.failures += 1;
                self.retry_later(st.generation, retry_delay(st.failures));
                Err(e)
            }
        }
    }

    /// Ends the replay's process; a recording in it is saved first.
    fn stop_replay(self: &Arc<Self>, st: &mut State) {
        st.generation += 1;
        let Some(run) = st.run.take() else { return };
        if st.recording.as_ref().is_some_and(|r| r.own.is_none()) {
            if let Some(rec) = st.recording.take() {
                if let Err(e) = self.finish_recording(rec, st.cfg.clone()) {
                    log::warn!("finish recording: {e:#}");
                }
            }
        }
        // Clips still being written there: it goes once they are, and the
        // next one starts beside it.
        if run.busy() {
            let waiting = run.clone();
            if self.write("gc-stop", move || {
                waiting.wait_idle();
                waiting.stop();
            })
            .is_ok()
            {
                return;
            }
        }
        run.stop();
    }

    fn finish_recording(self: &Arc<Self>, rec: Recording, cfg: EngineConfig) -> Result<()> {
        let inner = self.clone();
        // From now on the replay's process has to stay for it.
        let asked = rec.own.is_none().then(|| Asked::new(&rec.run));
        self.write("gc-save", move || {
            let raw = match (&rec.own, asked) {
                (Some((run, file)), _) => {
                    run.stop();
                    if file.is_file() { Ok(file.clone()) } else { Err(anyhow!("nothing was recorded: {}", run.said.lock())) }
                }
                (None, Some(asked)) => asked.file("stop-replay-recording", Value::Null, STOP_TIMEOUT),
                (None, None) => Err(anyhow!("nothing was recorded")),
            };
            // The replay may only have been kept running for this.
            let mut st = inner.st.lock();
            if let Err(e) = inner.sync(&mut st) {
                log::warn!("after the recording: {e:#}");
            }
            drop(st);
            inner.finish_raw(raw, rec, &cfg);
        })
    }

    fn finish_raw(&self, raw: Result<PathBuf>, rec: Recording, cfg: &EngineConfig) {
        match raw.and_then(|raw| finish(&raw, &rec.path, &rec.run.tracks, cfg, &rec.comment)) {
            Ok((path, _)) => (self.events)(EngineEvent::RecordingSaved { path }),
            Err(e) => (self.events)(EngineEvent::RecordingFailed { error: format!("{}: {e:#}", rec.path.display()) }),
        }
    }

    /// Starts the recorder: for the replay, or to record into `file`.
    fn start(self: &Arc<Self>, st: &mut State, file: Option<&Path>) -> Result<Arc<Run>> {
        let info = gsr::info()?;
        info.check_version()?;
        let there = gsr::sources()?;
        let mut cfg = st.cfg.clone();
        cfg.voice_separate &= info.app_audio;
        gsr::drop_missing_devices(&mut cfg);
        if st.use_portal && there.portal {
            cfg.monitor = Some(PORTAL.into());
        }
        let (source, size) = gsr::source(&cfg, &info, &there);
        let tracks = Tracks::new(&cfg);
        let kinds: Vec<_> = tracks.raw.iter().map(|t| t.0).collect();
        let mut args = gsr::capture_args(&cfg, &info, &source, size, &kinds, &token_path());
        std::fs::create_dir_all(&st.scratch).with_context(|| format!("create folder {}", st.scratch.display()))?;
        let sock = runtime_dir().join(format!("recorder-{}.sock", unique()));
        match file {
            Some(f) => args.extend(["-o".into(), f.to_string_lossy().into_owned()]),
            None => {
                let dir = st.scratch.to_string_lossy().into_owned();
                args.extend(["-r".into(), st.replay_seconds.to_string()]);
                args.extend(["-replay-storage".into(), if cfg.disk_buffer { "disk" } else { "ram" }.into()]);
                args.extend(["-o".into(), dir.clone(), "-ro".into(), dir]);
                args.extend(["-ipc".into(), sock.to_string_lossy().into_owned()]);
            }
        }
        log::info!("recorder: {}", args.join(" "));
        let mut command = gsr::command();
        command.args(&args).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn(command).context("gpu-screen-recorder isn't installed")?;
        let codec = if info.encodes(cfg.codec) { cfg.codec } else { Codec::H264 };
        let run = Arc::new(Run {
            pid: child.id() as i32,
            sock,
            talk: Mutex::new(()),
            asked: (Mutex::new(0), Condvar::new()),
            scratch: st.scratch.clone(),
            tracks,
            source,
            size: output_size(&EngineConfig { codec, ..cfg.clone() }, size.0, size.1),
            encoder: encoder_name(&info, codec),
            fallback: (codec != cfg.codec).then_some(cfg.codec),
            started: Instant::now(),
            capturing: Mutex::new(None),
            fps: AtomicU32::new(0),
            stopping: AtomicBool::new(false),
            said: Mutex::new(String::new()),
            ended: (Mutex::new(false), Condvar::new()),
        });
        let mut readers = Vec::new();
        for out in [child.stdout.take().map(|o| Box::new(o) as Box<dyn std::io::Read + Send>), child.stderr.take().map(|o| Box::new(o) as _)].into_iter().flatten() {
            let (r, inner) = (run.clone(), self.clone());
            readers.push(std::thread::Builder::new().name("gc-recorder".into()).spawn(move || {
                for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                    let waited = r.capturing.lock().is_none();
                    r.heard(&String::from_utf8_lossy(&line));
                    if waited && r.capturing.lock().is_some() {
                        inner.st.lock().last_error = None;
                        inner.emit_status();
                    }
                }
            })?);
        }
        let (r, inner, replay) = (run.clone(), self.clone(), file.is_none());
        std::thread::Builder::new().name("gc-recorder".into()).spawn(move || {
            let status = child.wait();
            // First: `stop` waits for this holding the state's lock, which
            // the readers may be waiting for.
            *r.ended.0.lock() = true;
            r.ended.1.notify_all();
            if r.stopping.load(Ordering::SeqCst) {
                return;
            }
            for t in readers {
                let _ = t.join();
            }
            inner.ended(&r, status.ok().and_then(|s| s.code()), replay);
        })?;
        Ok(run)
    }

    /// The recorder ended without being asked to.
    fn ended(self: &Arc<Self>, run: &Arc<Run>, code: Option<i32>, replay: bool) {
        let said = run.said.lock().clone();
        let reason = gsr::exit_reason(code);
        let error = if said.is_empty() { reason.to_string() } else { format!("{reason}: {said}") };
        log::error!("recorder ended ({code:?}) after {:.0} s: {error}", run.started.elapsed().as_secs_f32());
        let _ = std::fs::remove_file(&run.sock);
        let mut st = self.st.lock();
        // What was recorded up to here is in the file.
        if st.recording.as_ref().is_some_and(|r| Arc::ptr_eq(&r.run, run)) {
            if let Some(rec) = st.recording.take() {
                let raw = rec.own.as_ref().map(|(_, f)| f.clone()).filter(|f| f.is_file()).ok_or_else(|| anyhow!("{error}"));
                let cfg = st.cfg.clone();
                let inner = self.clone();
                let _ = self.write("gc-save", move || inner.finish_raw(raw, rec, &cfg));
            }
        }
        if replay && st.run.as_ref().is_some_and(|r| Arc::ptr_eq(r, run)) {
            st.run = None;
            st.last_error = Some(error.clone());
            let captured = run.capturing.lock().is_some();
            st.failures = if captured && run.started.elapsed() > PROVEN { 1 } else { st.failures + 1 };
            // Trouble with the sound is no reason to ask about the screen.
            let sound = code == Some(50) || said.to_lowercase().contains("audio");
            if code == Some(60) {
                st.declined = true;
            } else if !captured && !sound && run.source != PORTAL {
                // No right to read the screen directly (the password prompt
                // was refused, or there is none): the desktop's own dialog.
                log::info!("capturing {} doesn't work here: trying screen sharing", run.source);
                st.use_portal = true;
            }
            if !st.declined {
                st.generation += 1;
                self.retry_later(st.generation, retry_delay(st.failures));
            }
        }
        drop(st);
        (self.events)(EngineEvent::Error { message: error });
        self.emit_status();
    }

    fn retry_later(self: &Arc<Self>, generation: u64, delay: Duration) {
        let inner = self.clone();
        let _ = std::thread::Builder::new().name("gc-retry".into()).spawn(move || {
            std::thread::sleep(delay);
            let mut st = inner.st.lock();
            if st.generation == generation {
                if let Err(e) = inner.sync(&mut st) {
                    log::warn!("restart capture: {e:#}");
                }
            }
        });
    }
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".probe-{}", unique()));
    std::fs::write(&probe, b"").is_ok() && std::fs::remove_file(&probe).is_ok()
}

/// Asks the recorder about the PC before the state is locked: the first
/// time takes a moment, and the UI must not wait for it.
fn warm_up() {
    if let Err(e) = gsr::info() {
        log::warn!("{e:#}");
    }
}

fn encoder_name(info: &Info, codec: Codec) -> String {
    let name = match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    };
    match info.vendor.as_str() {
        _ if !info.encodes(codec) => format!("{name}_software"),
        "nvidia" => format!("{name}_nvenc"),
        _ => format!("{name}_vaapi"),
    }
}

fn unique() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// For sockets: private to the user, gone after a restart.
fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join("geniusclip");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Which screen the user chose to share, for the next start.
fn token_path() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let dir = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/state")).join("geniusclip");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("screen-sharing")
}

fn saved_path(reply: Value) -> Result<PathBuf> {
    let path = reply.as_str().or_else(|| reply["path"].as_str()).ok_or_else(|| anyhow!("no file in the reply: {reply}"))?;
    Ok(path.into())
}

/// A screenshot: taken by the recorder, or from the replay's last frame when
/// the screen is shared through the portal (another capture would ask again).
fn shoot(run: Option<&Arc<Run>>, cfg: &EngineConfig, portal: bool, scratch: &Path, path: &Path) -> Result<()> {
    if let Some(run) = run.filter(|r| r.source == PORTAL && r.capturing.lock().is_some()) {
        let raw = Asked::new(run).file("save-replay", json!({ "seconds": 1, "restart-replay": false }), SAVE_TIMEOUT)?;
        let res = crate::media::last_frame_png(&raw, path);
        let _ = std::fs::remove_file(&raw);
        return res;
    }
    let info = gsr::info()?;
    let there: Sources = gsr::sources()?;
    let mut cfg = cfg.clone();
    if portal && there.portal {
        cfg.monitor = Some(PORTAL.into());
    }
    let (source, _) = gsr::source(&cfg, &info, &there);
    std::fs::create_dir_all(scratch)?;
    let tmp = scratch.join(format!("Shot_{}.png", unique()));
    let mut command = gsr::command();
    command.args(["-w", &source, "-cursor", if cfg.capture_cursor { "yes" } else { "no" }, "-o"]).arg(&tmp);
    if source == PORTAL {
        command.args(["-restore-portal-session", "yes", "-portal-session-token-filepath"]).arg(token_path());
    }
    let out = command.output().context("gpu-screen-recorder isn't installed")?;
    if !tmp.is_file() {
        bail!("{}: {}", gsr::exit_reason(out.status.code()), String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or_default());
    }
    // Into place in one step, across drives too.
    std::fs::rename(&tmp, path).or_else(|_| std::fs::copy(&tmp, path).and_then(|_| std::fs::remove_file(&tmp))).with_context(|| format!("write {}", path.display()))
}
