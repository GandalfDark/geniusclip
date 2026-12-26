mod actions;
mod autoclip;
#[cfg(windows)]
mod fps;
#[cfg(windows)]
mod perf;
mod brand;
mod commands;
mod disk;
#[cfg(windows)]
mod dpi;
mod folders;
#[cfg_attr(target_os = "linux", path = "linux/hotkeys.rs")]
mod hotkeys;
mod i18n;
mod library;
#[cfg(windows)]
mod menu;
mod monitors;
mod overlay;
mod power;
mod recordings;
mod report;
mod settings;
#[cfg_attr(target_os = "linux", path = "linux/share.rs")]
mod share;
mod sound;
mod state;
#[cfg(windows)]
mod stats;
mod tray;
mod updates;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::{fps, menu, perf, stats};

use geniusclip_engine::{Engine, EngineEvent};
use library::Library;
use overlay::Toast;
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use settings::Settings;
use state::AppState;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tauri::window::Color;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};

const MAIN: &str = "main";

pub fn show_main(app: &AppHandle) {
    show_main_at(app, None);
}

/// Shows the main window on a page ("gallery", "settings").
pub fn show_main_at(app: &AppHandle, route: Option<&str>) {
    if let Some(w) = app.get_webview_window(MAIN) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        if let Some(r) = route {
            let _ = app.emit_to(MAIN, "app://navigate", format!("/{r}"));
        }
        return;
    }
    // Created on demand (and destroyed on close) so the WebView costs no
    // memory while the app sits in the tray. The page shows the window once
    // it has rendered, avoiding a white flash.
    let res = WebviewWindowBuilder::new(app, MAIN, WebviewUrl::App(route.unwrap_or("index.html").into()))
        .title("GeniusClip")
        .inner_size(1200.0, 780.0)
        .min_inner_size(980.0, 640.0)
        .decorations(false)
        // HTML5 drag-and-drop (dragging clips out to Telegram) needs the
        // webview's own file-drop handler off.
        .disable_drag_drop_handler()
        .center()
        .visible(false)
        .background_color(Color(20, 20, 22, 255))
        .build();
    match res {
        Ok(w) => {
            // Created on one monitor, shown on another: keep the page sharp.
            #[cfg(windows)]
            dpi::watch(&w);
            brand::apply(app);
            // Never keep playing the microphone back once the window is gone.
            let h = app.clone();
            w.on_window_event(move |e| {
                if matches!(e, tauri::WindowEvent::Destroyed) {
                    commands::stop_mic_test(&h);
                    // Closed while a hotkey field was listening. Asked here,
                    // after the window's own requests; registered off the
                    // UI thread (it waits for the hotkey thread).
                    if hotkeys::is_suspended() {
                        let generation = hotkeys::request_suspended(&h, false);
                        let h = h.clone();
                        std::thread::spawn(move || hotkeys::apply_suspended(&h, generation));
                    }
                }
            });
        }
        Err(e) => log::error!("cannot create main window: {e}"),
    }
    // It wants status updates.
    wake_ticker();
}

/// The once-a-second loop in `run` sleeps on this while it has nothing to do.
static TICK: Condvar = Condvar::new();
static TICK_LOCK: Mutex<()> = Mutex::new(());

/// Something `ticking` depends on changed (replay switch, pause state, main
/// window): the loop re-checks whether to run.
pub fn wake_ticker() {
    let _guard = TICK_LOCK.lock();
    TICK.notify_all();
}

/// The loop is needed while the main window shows status or there is a
/// replay buffer whose game to track; otherwise it doesn't wake the CPU.
fn ticking(app: &AppHandle) -> bool {
    app.get_webview_window(MAIN).is_some() || actions::tracking_foreground(app)
}

fn tick_loop(app: AppHandle) {
    let mut guard = TICK_LOCK.lock();
    loop {
        // Checked under the lock `wake_ticker` notifies under: no lost wake-ups.
        if !ticking(&app) {
            TICK.wait(&mut guard);
            continue;
        }
        TICK.wait_for(&mut guard, Duration::from_secs(1));
        MutexGuard::unlocked(&mut guard, || {
            actions::track_foreground(&app);
            if app.get_webview_window(MAIN).is_some() {
                let status = app.state::<AppState>().engine.status();
                let _ = app.emit_to(MAIN, "engine://status", &status);
            }
        });
    }
}

/// The async runtime behind commands and plugins. Tauri's default starts a
/// worker per CPU thread (24 on a big CPU), each with its own stack and
/// wake-ups, for a handful of short commands; blocking work runs on the
/// separate `spawn_blocking` pool, which this keeps.
static RUNTIME: OnceLock<tauri::async_runtime::TokioRuntime> = OnceLock::new();

fn init_async_runtime() {
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4);
    match tokio::runtime::Builder::new_multi_thread().worker_threads(workers).thread_name("gc-async").enable_all().build() {
        Ok(rt) => {
            let rt = RUNTIME.get_or_init(|| rt);
            tauri::async_runtime::set(rt.handle().clone());
        }
        // Tauri then creates its default runtime on first use.
        Err(e) => eprintln!("async runtime: {e}"),
    }
}

/// Finds which codecs the GPU can encode (a few small encoders opened
/// once, a little after start), for the codec choice in settings.
fn spawn_codec_check(app: AppHandle) {
    let _ = std::thread::Builder::new().name("gc-codecs".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(8));
        let monitor = app.state::<AppState>().settings.read().engine.monitor.clone();
        match geniusclip_engine::supported_codecs(monitor.as_deref()) {
            Ok(codecs) => {
                *app.state::<AppState>().codecs.lock() = Some(codecs.clone());
                let _ = app.emit("codecs://supported", &codecs);
            }
            Err(e) => log::warn!("codec check: {e:#}"),
        }
    });
}

pub fn emit_settings(app: &AppHandle) {
    let s = app.state::<AppState>().settings.read().clone();
    let _ = app.emit("settings://changed", &s);
}

#[cfg(target_os = "linux")]
pub fn sync_autostart(_app: &AppHandle, on: bool) {
    if cfg!(debug_assertions) {
        return;
    }
    if let Err(e) = linux::autostart(on) {
        log::warn!("autostart: {e}");
    }
}

#[cfg(windows)]
pub fn sync_autostart(app: &AppHandle, on: bool) {
    // Dev builds must not register the debug binary for autostart.
    if cfg!(debug_assertions) {
        return;
    }
    use tauri_plugin_autostart::ManagerExt;
    let al = app.autolaunch();
    let res = if on { al.enable() } else { al.disable() };
    if let Err(e) = res {
        log::warn!("autostart: {e}");
    } else if on {
        quote_autostart();
    }
}

/// The autostart plugin writes the Run entry without quotes: with a space
/// in the install path ("D:\My Games\…"), Windows would try "D:\My.exe"
/// first at logon. Rewritten quoted.
#[cfg(windows)]
fn quote_autostart() {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    let Ok(exe) = std::env::current_exe() else { return };
    let command = format!("\"{}\" --autostart", exe.display());
    let data: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            &HSTRING::from("GeniusClip"),
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    };
    if res.is_err() {
        log::warn!("autostart entry: {res:?}");
    }
}

/// Lets the webviews load files from the media folders (asset protocol).
///
/// Folders that are no longer configured stay allowed until the app restarts:
/// tauri's asset scope (2.11) can only add allowed or forbidden paths, never
/// remove one, and a forbidden path wins over any later allow, so forbidding
/// an old folder would break playback if the user picked it (or a folder
/// containing it) again.
pub fn allow_media_dirs(app: &AppHandle) {
    let st = app.state::<AppState>();
    let s = st.settings.read();
    let scope = app.asset_protocol_scope();
    for d in [&s.clips_dir, &s.screenshots_dir] {
        let _ = scope.allow_directory(d, true);
    }
    let _ = scope.allow_directory(st.library.thumbs_dir(), true);
}

/// `library://changed` payload, sent to every window when a library file is
/// added, changed or removed, so lists can be patched without a rescan:
///
/// `{ path: string, entry: MediaEntry | null, removed: boolean }`
///
/// - saved, trimmed or renamed-to: `entry` is the file's new listing (upsert
///   it by `path`), `removed` is false;
/// - deleted or renamed-from: `entry` is null, `removed` is true;
/// - `entry` null and `removed` false: the file could not be read; rescan.
///
/// A rename sends two events: the old path removed, then the new entry.
#[derive(Clone, serde::Serialize)]
struct LibraryChange<'a> {
    path: &'a Path,
    entry: Option<&'a library::Entry>,
    removed: bool,
}

pub fn emit_library_changed(app: &AppHandle, path: &Path, entry: Option<&library::Entry>, removed: bool) {
    let _ = app.emit("library://changed", LibraryChange { path, entry, removed });
}

fn media_saved(app: &AppHandle, path: &Path, kind: library::Kind, seconds: f64) {
    let st = app.state::<AppState>();
    let entry = st.library.add(path);
    let game = entry.as_ref().map(|e| e.game.clone()).unwrap_or_default();
    let seconds = entry.as_ref().map(|e| e.duration).filter(|d| *d > 0.0).unwrap_or(seconds);
    let toast = match kind {
        library::Kind::Clip => "clip",
        library::Kind::Recording => "recording",
        library::Kind::Screenshot => "screenshot",
    };
    overlay::toast(app, Toast { kind: toast.into(), game, seconds, ..Default::default() });
    emit_library_changed(app, path, entry.as_ref(), false);
    tray::refresh(app);
    actions::after_save(app, kind);
}

fn on_engine_event(app: &AppHandle, e: EngineEvent) {
    if app.try_state::<AppState>().is_none() {
        return;
    }
    match &e {
        EngineEvent::ClipSaved { path, seconds } => media_saved(app, path, library::Kind::Clip, *seconds),
        EngineEvent::RecordingSaved { path } => media_saved(app, path, library::Kind::Recording, 0.0),
        EngineEvent::ScreenshotSaved { path } => media_saved(app, path, library::Kind::Screenshot, 0.0),
        EngineEvent::RecordingStarted { .. } => overlay::toast(app, Toast::simple("recording-start")),
        EngineEvent::ClipFailed { error } => actions::save_failed(app, library::Kind::Clip, error),
        EngineEvent::RecordingFailed { error } => actions::save_failed(app, library::Kind::Recording, error),
        EngineEvent::ScreenshotFailed { error } => actions::save_failed(app, library::Kind::Screenshot, error),
        EngineEvent::Error { message } => log::warn!("engine: {message}"),
        EngineEvent::Status(_) => {}
    }
    let _ = app.emit("engine://event", &e);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    if linux::cli::print_help() {
        return;
    }
    // Before anything touches the async runtime (it can only be set once).
    init_async_runtime();
    let builder = tauri::Builder::default()
        // Must be the first plugin: a second launch just focuses the running
        // app (on Linux it can also carry a command for it).
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            #[cfg(target_os = "linux")]
            if linux::cli::handle(app, &args) {
                return;
            }
            let _ = args;
            show_main(app)
        }));
    // On Linux packages do these: updates, and the autostart entry differs.
    #[cfg(windows)]
    let builder = builder
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--autostart"])))
        .plugin(tauri_plugin_updater::Builder::new().build());
    builder
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                .max_file_size(2_000_000)
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepOne)
                .build(),
        )
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_drag::init())
        .setup(|app| {
            // A command for an app that isn't running (it would have got it).
            #[cfg(target_os = "linux")]
            if linux::cli::is_command() {
                eprintln!("GeniusClip isn't running");
                std::process::exit(1);
            }
            let handle = app.handle().clone();
            let settings = Settings::load(&handle);
            // Off the UI thread: a sleeping or network drive takes seconds.
            // What it finds goes to the log now and to Home when it opens.
            let s = settings.clone();
            std::thread::spawn(move || folders::troubles(&s));
            let library = Library::new(&app.path().app_data_dir()?, &app.path().app_cache_dir()?);

            let h = handle.clone();
            let engine = Engine::new(move |e| on_engine_event(&h, e));
            app.manage(AppState {
                engine,
                settings: RwLock::new(settings.clone()),
                library,
                last_game: Mutex::new(None),
                hotkey_errors: Mutex::new(Vec::new()),
                update: Mutex::new(None),
                codecs: Mutex::new(None),
            });
            log::info!("GeniusClip {} (FFmpeg {})", app.package_info().version, geniusclip_engine::ffmpeg_version());

            allow_media_dirs(&handle);
            #[cfg(target_os = "linux")]
            linux::media::start(&handle);
            overlay::create(&handle)?;
            tray::create(&handle)?;
            hotkeys::register_all(&handle);
            power::start(&handle);
            sync_autostart(&handle, settings.autostart);

            // Start capture off the UI thread.
            let h = handle.clone();
            std::thread::spawn(move || {
                actions::configure_engine(&h);
                // "Only in games" with no game in front: capture doesn't start at all.
                power::sync(&h);
                if h.state::<AppState>().settings.read().replay_enabled {
                    if let Err(e) = actions::apply_replay(&h) {
                        log::error!("replay start: {e:#}");
                    }
                }
                tray::refresh(&h);
            });

            // Once a second: remember the focused game, push status to the
            // UI. Parked while there is neither (see `ticking`).
            let h = handle.clone();
            if let Err(e) = std::thread::Builder::new().name("gc-tick".into()).spawn(move || tick_loop(h)) {
                log::error!("status thread: {e}");
            }

            // Started with Windows: stay in the tray. Unless this start comes
            // from an update the user installed, which relaunches with the
            // original arguments, `--autostart` included.
            let after_update = updates::take_show_after_update(&handle);
            if after_update || !std::env::args().any(|a| a == "--autostart") {
                show_main(&handle);
            }
            updates::spawn_periodic(handle.clone());
            recordings::spawn(handle.clone());
            spawn_codec_check(handle.clone());
            autoclip::start(&handle);
            perf::start(&handle);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::get_status,
            commands::estimate,
            commands::update_settings,
            commands::set_replay_enabled,
            commands::save_clip,
            commands::take_screenshot,
            commands::toggle_recording,
            commands::hotkey_errors,
            commands::list_media,
            commands::thumbnail,
            commands::delete_media,
            commands::rename_media,
            commands::trim_media,
            commands::clip_audio,
            commands::media_info,
            commands::log_playback_error,
            commands::autoclip_status,
            commands::perf_access,
            commands::set_perf_overlay,
            commands::start_overhead_check,
            commands::media_codec,
            commands::clip_tracks,
            commands::open_codec_store,
            commands::folder_troubles,
            commands::open_folder_protection,
            commands::grant_perf_access,
            commands::open_path,
            commands::reveal_path,
            commands::open_media_dir,
            commands::check_update,
            commands::install_update,
            commands::close_main,
            commands::preview_toast,
            commands::copy_media,
            commands::mic_test,
            commands::menu_close,
            commands::menu_screenshot,
            commands::menu_ready,
            commands::system_stats,
            commands::open_in_app,
            commands::take_pending_open,
            commands::quit_app,
            commands::set_hotkeys_suspended,
            commands::set_favorite,
            commands::disk_space,
            commands::dismiss_whats_new,
            commands::make_report,
        ])
        .build(tauri::generate_context!())
        .expect("error while building GeniusClip")
        .run(|app, event| match event {
            // Closing the last window keeps the app alive in the tray.
            RunEvent::ExitRequested { api, code: None, .. } => api.prevent_exit(),
            RunEvent::Exit => {
                // A real-time session would outlive the app.
                fps::stop();
                if let Some(st) = app.try_state::<AppState>() {
                    st.engine.shutdown();
                }
            }
            _ => {}
        });
}
