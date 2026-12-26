//! The parts of the app that exist only on Linux, and stand-ins for the
//! Windows-only ones (what draws over games: the in-game menu and stats).

pub mod cli;
pub mod media;

/// The in-game menu needs a window over the game, which Wayland doesn't
/// allow: the main window takes its place.
pub mod menu {
    use tauri::AppHandle;

    pub fn hold(_app: &AppHandle, _on: bool) {}

    pub fn is_open() -> bool {
        false
    }

    pub fn ready() {}

    pub fn hide(_app: &AppHandle, _restore_focus: bool) {}
}

/// In-game stats: MangoHud does this on Linux.
pub mod perf {
    use tauri::AppHandle;

    pub fn start(_app: &AppHandle) {}

    pub fn sync() {}

    pub fn set_enabled(_app: &AppHandle, _on: bool) {}

    pub fn start_check() {}
}

pub mod fps {
    use serde::Serialize;

    #[derive(Serialize, Clone, Copy, PartialEq, Debug)]
    #[serde(rename_all = "camelCase")]
    pub enum Access {
        Granted,
    }

    pub fn stop() {}

    pub fn access() -> Access {
        Access::Granted
    }

    pub fn grant() -> anyhow::Result<bool> {
        Ok(true)
    }
}

pub mod stats {
    use serde::Serialize;

    #[derive(Serialize, Default, Clone)]
    #[serde(rename_all = "camelCase")]
    pub struct Stats {
        pub cpu: f32,
    }

    #[derive(Clone, Copy)]
    pub enum User {
        Menu,
    }

    pub fn release(_who: User) {}

    pub fn snapshot(_who: User) -> Stats {
        Stats::default()
    }
}

/// Started with the session: an entry in the user's autostart folder. It
/// names the command, not the file behind it: on NixOS that one moves with
/// every update.
pub fn autostart(on: bool) -> std::io::Result<()> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    let dir = std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).unwrap_or_else(|| home.join(".config")).join("autostart");
    let file = dir.join("com.geniusclip.app.desktop");
    if !on {
        return match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        file,
        "[Desktop Entry]\nType=Application\nName=GeniusClip\nExec=geniusclip --autostart\nIcon=com.geniusclip.app\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
    )
}
