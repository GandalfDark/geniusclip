//! `geniusclip save-clip` and the like: a second start hands its arguments
//! to the running app. For compositors without global shortcuts, where the
//! user binds these commands to keys, and for scripts.

use crate::actions;
use tauri::AppHandle;

/// What hotkeys and commands do: the action, and its label's locale key.
pub const ACTIONS: [(&str, &str); 5] =
    [("saveClip", "save_clip"), ("saveShort", "save_short"), ("screenshot", "screenshot"), ("toggleRecording", "record_toggle"), ("toggleReplay", "replay_toggle")];

const COMMANDS: [(&str, &str); 5] =
    [("save-clip", "saveClip"), ("save-short", "saveShort"), ("screenshot", "screenshot"), ("toggle-recording", "toggleRecording"), ("toggle-replay", "toggleReplay")];

pub fn run(app: &AppHandle, action: &str) {
    match action {
        "saveClip" => actions::save_clip(app),
        "saveShort" => actions::save_short_clip(app),
        "screenshot" => actions::screenshot(app),
        "toggleRecording" => actions::toggle_recording(app),
        "toggleReplay" => actions::toggle_replay(app),
        _ => {}
    }
}

/// The action a command line asks for (the program's name comes first).
fn asked(args: &[String]) -> Option<&'static str> {
    args.iter().skip(1).find_map(|a| COMMANDS.iter().find(|(c, _)| *c == a.trim_start_matches('-')).map(|(_, action)| *action))
}

/// A second start of the app: does what it asks; false when it asks nothing.
pub fn handle(app: &AppHandle, args: &[String]) -> bool {
    let Some(action) = asked(args) else { return false };
    let app = app.clone();
    std::thread::spawn(move || run(&app, action));
    true
}

/// This start is only a command: with no app running there is nothing to
/// save from, and no window should open. Also `--help` and `--version`.
/// (The running app gets the command before this is asked.)
pub fn is_command() -> bool {
    let args: Vec<String> = std::env::args().collect();
    asked(&args).is_some()
}

pub fn print_help() -> bool {
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "--version" | "-V" => println!("GeniusClip {}", env!("CARGO_PKG_VERSION")),
        "--help" | "-h" => {
            println!("GeniusClip {}: saves the last minutes of your screen\n", env!("CARGO_PKG_VERSION"));
            println!("Usage: geniusclip [command]\n\nWithout a command it starts, or shows its window. While it runs:");
            for (c, _) in COMMANDS {
                println!("  geniusclip {c}");
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let ask = |a: &[&str]| asked(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(ask(&["geniusclip", "save-clip"]), Some("saveClip"));
        assert_eq!(ask(&["geniusclip", "--toggle-replay"]), Some("toggleReplay"));
        assert_eq!(ask(&["save-clip"]), None);
        assert_eq!(ask(&["geniusclip", "--autostart"]), None);
        for (_, action) in COMMANDS {
            assert!(ACTIONS.iter().any(|(a, _)| *a == action));
        }
    }
}
