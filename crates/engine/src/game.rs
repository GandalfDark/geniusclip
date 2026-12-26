//! Detects which application (game) is in the foreground, for naming and
//! sorting clips.

use serde::Serialize;

#[cfg(windows)]
#[path = "game_win.rs"]
mod sys;
#[cfg(target_os = "linux")]
#[path = "game_linux.rs"]
mod sys;
pub use sys::*;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    /// Display name used for folders and file names ("Counter-Strike 2").
    pub name: String,
    pub exe: String,
    /// True when the foreground is the desktop (the Windows shell).
    pub is_desktop: bool,
}

/// Overlays that cover the whole screen on top of games (never the game itself).
const OVERLAY_EXES: &[&str] = &[
    "nvidia overlay.exe",
    "nvidia share.exe",
    "nvidia app.exe",
    "radeonsoftware.exe",
    "amdrsserv.exe",
    "gameoverlayui.exe",
    "discord.exe",
    "rtss.exe",
    "gamebar.exe",
    "gamebarftserver.exe",
    "overwolf.exe",
    "medal.exe",
];

/// Game launchers and stores, with the name clips get while one is in front
/// and no game was lately (Steam's windows belong to "Steam Client
/// WebHelper"). They are in front between games, never the game itself.
const LAUNCHER_EXES: &[(&str, &str)] = &[
    ("steamwebhelper.exe", "Steam"),
    ("steam.exe", "Steam"),
    ("epicgameslauncher.exe", "Epic Games"),
    ("battle.net.exe", "Battle.net"),
    ("eadesktop.exe", "EA app"),
    ("origin.exe", "Origin"),
    ("galaxyclient.exe", "GOG Galaxy"),
    ("riotclientux.exe", "Riot Client"),
    ("riotclientservices.exe", "Riot Client"),
    ("upc.exe", "Ubisoft Connect"),
    ("ubisoftconnect.exe", "Ubisoft Connect"),
];

fn launcher_name(exe: &str) -> Option<&'static str> {
    let exe = exe.to_lowercase();
    LAUNCHER_EXES.iter().find(|(e, _)| *e == exe).map(|(_, name)| *name)
}

/// A game launcher or store (Steam, Epic Games, Battle.net...).
pub fn is_launcher(app: &AppInfo) -> bool {
    launcher_name(&app.exe).is_some()
}

/// Fullscreen apps that aren't games: browsers, video players, slideshows,
/// calls. "Only in games" doesn't wake capture for them.
const NOT_GAMES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "browser.exe",
    "opera.exe",
    "brave.exe",
    "vivaldi.exe",
    "arc.exe",
    "vlc.exe",
    "mpc-hc.exe",
    "mpc-hc64.exe",
    "mpc-be.exe",
    "mpc-be64.exe",
    "potplayer.exe",
    "potplayermini.exe",
    "potplayermini64.exe",
    "wmplayer.exe",
    "microsoft.media.player.exe",
    "video.ui.exe",
    "mpv.exe",
    "telegram.exe",
    "powerpnt.exe",
    "zoom.exe",
    "ms-teams.exe",
    "teams.exe",
    "obs64.exe",
];

/// Whether a fullscreen app counts as a game (not a browser or a player).
pub fn is_game(app: &AppInfo) -> bool {
    let exe = app.exe.to_lowercase();
    !app.is_desktop && !NOT_GAMES.contains(&exe.as_str()) && !OVERLAY_EXES.contains(&exe.as_str()) && !is_launcher(app)
}

/// Makes a string safe for use as a Windows file/folder name.
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if s.chars().count() > 60 {
        s = s.chars().take(60).collect();
    }
    s = s.trim_end_matches(['.', ' ']).to_string();
    // Device names are reserved with any extension too ("NUL.txt").
    let stem = s.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem[3..].chars().all(|c| c.is_ascii_digit() || "¹²³".contains(c)));
    if s.is_empty() || device {
        s = format!("_{s}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(exe: &str) -> AppInfo {
        AppInfo { name: exe.into(), exe: exe.into(), is_desktop: false }
    }

    #[test]
    fn launchers_are_not_games() {
        for exe in ["steamwebhelper.exe", "Steam.exe", "EpicGamesLauncher.exe", "Battle.net.exe"] {
            assert!(is_launcher(&app(exe)) && !is_game(&app(exe)), "{exe}");
        }
        assert_eq!(launcher_name("SteamWebHelper.exe"), Some("Steam"));
        assert!(is_game(&app("cs2.exe")) && !is_launcher(&app("cs2.exe")));
        assert!(!is_game(&app("chrome.exe")));
    }
}
