//! What pauses capture on Linux: the locked session, sleep, and (if the user
//! chose so) the battery. logind tells about the first two.

use super::{set, DISPLAY_OFF, LOCKED, ON_BATTERY};
use std::path::PathBuf;
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};

fn supplies() -> Vec<PathBuf> {
    std::fs::read_dir("/sys/class/power_supply").map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

fn read(p: &std::path::Path, name: &str) -> String {
    std::fs::read_to_string(p.join(name)).unwrap_or_default().trim().to_string()
}

/// A laptop's battery: a mouse's or a controller's has "Device" as scope.
pub fn has_battery() -> bool {
    supplies().iter().any(|p| read(p, "type") == "Battery" && read(p, "scope") != "Device")
}

fn on_battery_now() -> bool {
    has_battery() && !supplies().iter().any(|p| matches!(read(p, "type").as_str(), "Mains" | "USB") && read(p, "online") == "1")
}

const LOGIND: &str = "org.freedesktop.login1";

pub fn watch() {
    let start = |name: &str, f: fn()| {
        let _ = std::thread::Builder::new().name(name.into()).spawn(f);
    };
    if has_battery() {
        start("gc-battery", || loop {
            set(&ON_BATTERY, on_battery_now());
            std::thread::sleep(Duration::from_secs(10));
        });
    }
    start("gc-lock", || {
        if let Err(e) = watch_lock() {
            log::info!("no news about the screen lock: {e}");
        }
    });
    start("gc-sleep", || {
        if let Err(e) = watch_sleep() {
            log::info!("no news about sleep: {e}");
        }
    });
}

/// `LockedHint` of our session. Desktops set it when their lock screen shows.
fn watch_lock() -> zbus::Result<()> {
    let bus = Connection::system()?;
    let session = Proxy::new(&bus, LOGIND, "/org/freedesktop/login1/session/auto", "org.freedesktop.login1.Session")?;
    // Signals come from the session's real path, not from "auto".
    let id: String = session.get_property("Id")?;
    let manager = Proxy::new(&bus, LOGIND, "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    let path: zbus::zvariant::OwnedObjectPath = manager.call("GetSession", &(id,))?;
    let session = Proxy::new(&bus, LOGIND, path, "org.freedesktop.login1.Session")?;
    for change in session.receive_property_changed::<bool>("LockedHint") {
        set(&LOCKED, change.get()?);
    }
    Ok(())
}

/// Capture stops before sleep and starts anew after it: NVIDIA's encoder
/// doesn't survive it.
fn watch_sleep() -> zbus::Result<()> {
    let bus = Connection::system()?;
    let manager = Proxy::new(&bus, LOGIND, "/org/freedesktop/login1", "org.freedesktop.login1.Manager")?;
    for signal in manager.receive_signal("PrepareForSleep")? {
        set(&DISPLAY_OFF, signal.body().deserialize::<bool>()?);
    }
    Ok(())
}
