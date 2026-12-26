//! Runs the Linux engine through a replay, clips, a recording and a
//! screenshot, and prints what comes out. It records the screen and the
//! sound devices for about 20 seconds:
//!
//!   cargo run -p geniusclip-engine --example linux_test -- [folder]

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use geniusclip_engine::*;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let dir = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "target/linux-test".into()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let (tx, rx) = crossbeam_channel::unbounded();
    let engine = Engine::new(move |e| {
        if !matches!(e, EngineEvent::Status(_)) {
            let _ = tx.send(e);
        }
    });
    let next = |what: &str| {
        let t = Instant::now();
        let e = rx.recv_timeout(Duration::from_secs(60));
        println!("{what}: {e:?} after {:.2} s", t.elapsed().as_secs_f32());
    };
    println!("monitors: {:?}", list_monitors()?);
    println!("codecs: {:?}", supported_codecs(None)?);
    println!("outputs: {:?}\ninputs: {:?}", list_audio_devices(false)?, list_audio_devices(true)?);
    engine.set_scratch(dir.join(".scratch"));
    let cfg = EngineConfig { voice_separate: true, noise_suppression: false, ..Default::default() };
    engine.configure(cfg.clone(), 60)?;
    engine.set_replay_enabled(true)?;
    let t = Instant::now();
    while !engine.status().running && t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("capturing after {:.1} s: {:?}", t.elapsed().as_secs_f32(), engine.status());
    std::thread::sleep(Duration::from_secs(6));

    println!("save: {:?}", engine.save_replay(dir.join("all.mp4"), None, "test".into(), true)?);
    next("whole replay");
    println!("again at once: {:?}", engine.save_replay(dir.join("none.mp4"), None, "test".into(), true)?);
    std::thread::sleep(Duration::from_secs(3));
    engine.start_recording(dir.join("rec.mp4"), "test".into())?;
    next("recording");
    // Processed: half the game's volume, noise suppression on the microphone.
    engine.configure(EngineConfig { system_volume: 0.5, noise_suppression: true, noise_strength: 60, ..cfg.clone() }, 60)?;
    println!("save: {:?}", engine.save_replay(dir.join("rest.mp4"), None, "test".into(), true)?);
    next("the rest");
    engine.save_replay(dir.join("short.mp4"), Some(2), "test".into(), false)?;
    next("last 2 s");
    engine.screenshot(dir.join("shot.png"))?;
    next("screenshot");
    std::thread::sleep(Duration::from_secs(2));
    println!("status: {:?}", engine.status());
    engine.stop_recording()?;
    next("recording");
    // Without a replay a recording has a process of its own.
    engine.set_replay_enabled(false)?;
    engine.start_recording(dir.join("alone.mp4"), "test".into())?;
    next("recording alone");
    std::thread::sleep(Duration::from_secs(4));
    engine.stop_recording()?;
    next("recording alone");
    // A microphone that isn't there must not stop the capture; two saves at
    // once both come out; turning the replay off doesn't lose them.
    engine.configure(EngineConfig { mic_device: Some("unplugged".into()), ..cfg.clone() }, 60)?;
    engine.set_replay_enabled(true)?;
    let t = Instant::now();
    while !engine.status().running && t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("without the microphone picked: capturing {}", engine.status().running);
    std::thread::sleep(Duration::from_secs(5));
    engine.save_replay(dir.join("twice-1.mp4"), None, "test".into(), false)?;
    engine.save_replay(dir.join("twice-2.mp4"), Some(2), "test".into(), false)?;
    let t = Instant::now();
    engine.set_replay_enabled(false)?;
    println!("replay off in {:.2} s", t.elapsed().as_secs_f32());
    next("first of two, then replay off");
    next("second of two");

    let peaks = std::sync::Arc::new(std::sync::Mutex::new((0f32, 0f32, 0)));
    let p = peaks.clone();
    engine.start_mic_monitor(move |e| match e {
        MonitorEvent::Level { before, after } => {
            let mut p = p.lock().unwrap();
            *p = (p.0.max(before), after, p.2 + 1);
        }
        MonitorEvent::Stopped { error } => println!("microphone check ended: {error:?}"),
    })?;
    std::thread::sleep(Duration::from_secs(3));
    engine.stop_mic_monitor();
    println!("microphone check: peak before, last after, events: {:?}", peaks.lock().unwrap());
    let t = Instant::now();
    engine.shutdown();
    println!("shut down in {:.2} s; left in scratch: {:?}", t.elapsed().as_secs_f32(), std::fs::read_dir(dir.join(".scratch"))?.flatten().map(|e| e.file_name()).collect::<Vec<_>>());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("Linux only");
}
