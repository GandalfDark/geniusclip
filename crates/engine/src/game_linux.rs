//! Which game is running, from the processes.
//!
//! Wayland tells no app which window is in front, so "the game in front" is
//! the game that runs: the one Steam started (its launch wrapper carries the
//! app id on the command line), else a Windows game under Wine or Proton
//! (Lutris, Heroic, Bottles), else Minecraft.

use super::{is_game, is_launcher, launcher_name, AppInfo};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Wine's own processes, and helpers that come with games.
const HELPERS: &[&str] = &[
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "rpcss.exe",
    "explorer.exe",
    "tabtip.exe",
    "conhost.exe",
    "wineboot.exe",
    "start.exe",
    "cmd.exe",
    "rundll32.exe",
    "wineserver.exe",
    "winemenubuilder.exe",
    "iexplore.exe",
    "crashpad_handler.exe",
    "unitycrashhandler64.exe",
    "unitycrashhandler32.exe",
    "crashreportclient.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "steamerrorreporter.exe",
    "steamerrorreporter64.exe",
    "gameoverlayui.exe",
    "xalia.exe",
];

/// What a process says about a game.
#[derive(Clone, Debug, PartialEq)]
enum Found {
    /// Steam's launch wrapper of the app.
    Steam { id: u64, exe: String },
    /// A Windows program: its file name.
    Wine { exe: String },
    Minecraft,
}

/// Judges a process by its command line (arguments split at the NULs).
fn judge(args: &[&str]) -> Option<Found> {
    let first = args.first()?;
    // .../reaper SteamLaunch AppId=570 -- /path/to/dota.sh ...
    if args.get(1) == Some(&"SteamLaunch") {
        let id = args.iter().find_map(|a| a.strip_prefix("AppId="))?.parse().ok()?;
        let command = args.iter().rev().find(|a| a.to_lowercase().ends_with(".exe")).or_else(|| args.iter().skip_while(|a| **a != "--").nth(1));
        return Some(Found::Steam { id, exe: command.map(|c| file_name(c).to_string()).unwrap_or_default() });
    }
    // Wine shows a program by its Windows path: "Z:\games\Game.exe".
    if first.to_lowercase().ends_with(".exe") {
        let exe = file_name(first);
        if HELPERS.contains(&exe.to_lowercase().as_str()) {
            return None;
        }
        return Some(Found::Wine { exe: exe.to_string() });
    }
    // Prism Launcher and MultiMC start it through a class of their own.
    const MINECRAFT: &[&str] = &["net.minecraft.", "net.fabricmc.loader", "cpw.mods", "org.prismlauncher.EntryPoint", "org.multimc.EntryPoint", "-Dminecraft.launcher"];
    if file_name(first) == "java" && args.iter().any(|a| MINECRAFT.iter().any(|m| a.contains(m))) {
        return Some(Found::Minecraft);
    }
    None
}

/// The last part of a Unix or Windows path.
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// "Hades" from "Hades.exe"; "Game-Win64-Shipping.exe" loses its build suffix.
fn name_from_exe(exe: &str) -> String {
    let stem = Path::new(exe).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut name = stem.as_str();
    for suffix in ["-Win64-Shipping", "-Win32-Shipping", "-WinGDK-Shipping", "_x64", "_x86", "-x64"] {
        name = name.strip_suffix(suffix).unwrap_or(name);
    }
    name.to_string()
}

struct Process {
    /// Tells a reused pid from the process looked at before.
    started: u64,
    found: Option<Found>,
}

#[derive(Default)]
struct Cache {
    processes: HashMap<u32, Process>,
    names: HashMap<u64, Option<String>>,
    running: Option<(AppInfo, u32)>,
    at: Option<Instant>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Asked every second while the replay runs: a look at the process list this
/// often is plenty. Only new processes are read.
const LOOK_EVERY: Duration = Duration::from_secs(3);

/// The process's start time (field 22 of /proc/pid/stat) and resident pages
/// (field 24). The name in parentheses can hold anything: fields count from
/// the last one.
fn stat(pid: u32) -> Option<(u64, u64)> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    let mut f = rest.split(' ');
    let started = f.nth(19)?.parse().ok()?;
    let rss = f.nth(1)?.parse().unwrap_or(0);
    Some((started, rss))
}

fn look(cache: &mut Cache) {
    let Ok(dir) = std::fs::read_dir("/proc") else { return };
    let me = unsafe { libc::getuid() };
    let mut seen = Vec::new();
    let mut best: Option<(u8, u64, u32, Found)> = None;
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        use std::os::unix::fs::MetadataExt;
        if e.metadata().map_or(true, |m| m.uid() != me) {
            continue;
        }
        let Some((started, rss)) = stat(pid) else { continue };
        seen.push(pid);
        let known = cache.processes.get(&pid).filter(|p| p.started == started);
        let found = match known {
            Some(p) => p.found.clone(),
            None => {
                let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let text = String::from_utf8_lossy(&raw);
                let args: Vec<&str> = text.split('\0').filter(|a| !a.is_empty()).collect();
                let found = judge(&args);
                // A process that is just being replaced (exec) still has its
                // parent's command line: read again next time.
                if !args.is_empty() {
                    cache.processes.insert(pid, Process { started, found: found.clone() });
                }
                found
            }
        };
        let Some(found) = found else { continue };
        // Steam's wrapper is certain. Of several Wine programs the biggest
        // is the game rather than its launcher.
        let rank = match &found {
            Found::Steam { .. } => 2,
            Found::Minecraft => 1,
            Found::Wine { .. } => 0,
        };
        let weight = if rank == 2 { started } else { rss };
        if best.as_ref().is_none_or(|(r, w, ..)| (rank, weight) > (*r, *w)) {
            best = Some((rank, weight, pid, found));
        }
    }
    cache.processes.retain(|pid, _| seen.contains(pid));
    cache.running = best.and_then(|(_, _, pid, found)| {
        let (name, exe) = match found {
            Found::Steam { id, exe } => {
                let name = cache.names.entry(id).or_insert_with(|| steam_name(id)).clone();
                (name.unwrap_or_else(|| name_from_exe(&exe)), exe)
            }
            Found::Wine { exe } => (launcher_name(&exe).map(String::from).unwrap_or_else(|| name_from_exe(&exe)), exe),
            Found::Minecraft => ("Minecraft".into(), "java".into()),
        };
        (!name.is_empty()).then(|| (AppInfo { name, exe, is_desktop: false }, pid))
    });
}

fn running() -> Option<(AppInfo, u32)> {
    let mut guard = CACHE.lock();
    let cache = guard.get_or_insert_with(Cache::default);
    if cache.at.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
        look(cache);
        cache.at = Some(Instant::now());
    }
    cache.running.clone()
}

/// Steam's own folders: the usual one, the old link, and Flatpak's.
pub fn steam_roots() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/share"));
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in [data.join("Steam"), home.join(".steam/root"), home.join(".steam/steam"), home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")] {
        if let Ok(dir) = dir.canonicalize() {
            if dir.join("steamapps").is_dir() && !roots.contains(&dir) {
                roots.push(dir);
            }
        }
    }
    roots
}

/// The value of `"key"   "value"` lines in Valve's text format.
fn vdf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |l| {
        let mut parts = l.split('"');
        let (k, v) = (parts.nth(1)?, parts.nth(1)?);
        k.eq_ignore_ascii_case(key).then_some(v)
    })
}

/// The folders Steam keeps games in (each has a "steamapps").
pub fn steam_libraries() -> Vec<PathBuf> {
    let mut all = steam_roots();
    for root in all.clone() {
        let Ok(text) = std::fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) else { continue };
        for path in vdf_values(&text, "path").map(PathBuf::from) {
            if !all.contains(&path) {
                all.push(path);
            }
        }
    }
    all
}

/// The app's name from its manifest; None for a game added to Steam by hand.
fn steam_name(id: u64) -> Option<String> {
    steam_libraries().iter().find_map(|lib| {
        let text = std::fs::read_to_string(lib.join(format!("steamapps/appmanifest_{id}.acf"))).ok()?;
        let name = vdf_values(&text, "name").next().map(clean_name);
        name
    })
}

/// "Tom Clancy's Rainbow Six® Siege" without the trademark signs.
fn clean_name(name: &str) -> String {
    name.chars().filter(|c| !"®™©".contains(*c)).collect::<String>().trim().to_string()
}

fn desktop() -> AppInfo {
    AppInfo { name: "Desktop".into(), exe: String::new(), is_desktop: true }
}

/// The running game, else the desktop.
pub fn foreground_app() -> Option<AppInfo> {
    Some(running().map_or_else(desktop, |(app, _)| app))
}

/// The running game. (Where its window is, Wayland doesn't say; the screen
/// asked about is not looked at.)
pub fn fullscreen_app(_x: i32, _y: i32, _w: u32, _h: u32) -> Option<AppInfo> {
    running().map(|(app, _)| app).filter(|a| is_game(a) && !is_launcher(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes() {
        let steam = ["/home/a/.local/share/Steam/ubuntu12_32/reaper", "SteamLaunch", "AppId=570", "--", "/games/dota.sh", "-novid"];
        assert_eq!(judge(&steam), Some(Found::Steam { id: 570, exe: "dota.sh".into() }));
        let proton = ["reaper", "SteamLaunch", "AppId=1422450", "--", "/x/_v2-entry-point", "--verb=waitforexitandrun", "--", "/x/proton", "waitforexitandrun", "/games/Deadlock/game/bin/win64/deadlock.exe"];
        assert_eq!(judge(&proton), Some(Found::Steam { id: 1422450, exe: "deadlock.exe".into() }));
        assert_eq!(judge(&["Z:\\games\\Hades\\Hades.exe", "/x"]), Some(Found::Wine { exe: "Hades.exe".into() }));
        assert_eq!(judge(&["C:\\windows\\system32\\services.exe"]), None);
        assert_eq!(judge(&["/usr/bin/java", "-Xmx4G", "net.minecraft.client.main.Main"]), Some(Found::Minecraft));
        assert_eq!(judge(&["/usr/lib/jvm/bin/java", "-cp", "/x.jar", "org.prismlauncher.EntryPoint"]), Some(Found::Minecraft));
        assert_eq!(judge(&["/usr/bin/java", "-jar", "server-tool.jar"]), None);
        assert_eq!(judge(&["/usr/bin/firefox"]), None);
        assert_eq!(judge(&[]), None);
    }

    #[test]
    fn names() {
        assert_eq!(name_from_exe("Hades.exe"), "Hades");
        assert_eq!(name_from_exe("BookGame-Win64-Shipping.exe"), "BookGame");
        assert_eq!(clean_name("Rainbow Six® Siege™"), "Rainbow Six Siege");
        let acf = "\"AppState\"\n{\n\t\"appid\"\t\t\"570\"\n\t\"name\"\t\t\"Dota 2\"\n}\n";
        assert_eq!(vdf_values(acf, "name").next(), Some("Dota 2"));
    }

    #[test]
    fn own_process_is_read() {
        let (started, rss) = stat(std::process::id()).unwrap();
        assert!(started > 0 && rss > 0);
    }
}
