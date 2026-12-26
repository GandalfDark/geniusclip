//! Can clips and screenshots be saved where the settings say?
//!
//! Windows' Controlled folder access lets an app see Videos and Pictures but
//! refuses new files and folders in them, and reports that as "file not
//! found" (os error 2) for a folder that is right there. So a folder is
//! judged by creating a file in it, not by looking at it.

use crate::commands::code;
use crate::settings::Settings;
use crate::state::AppState;
use parking_lot::Mutex;
use serde::Serialize;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trouble {
    /// Windows' Controlled folder access (or a guard like it) keeps the app out.
    Protected,
    /// No permission to write there, or a read-only drive.
    ReadOnly,
    /// The drive or the path is gone.
    Missing,
}

impl Trouble {
    pub fn code(self) -> &'static str {
        match self {
            Trouble::Protected => code::FOLDER_PROTECTED,
            Trouble::ReadOnly => code::FOLDER_READ_ONLY,
            Trouble::Missing => code::FOLDER_UNAVAILABLE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderTrouble {
    /// The screenshots folder (else the clips one).
    pub screenshots: bool,
    pub path: PathBuf,
    pub trouble: Trouble,
}

/// Creates the folder when it isn't there yet, and a file in it (removed at
/// once). A full disk is no trouble here: `disk` warns about that.
pub fn check(dir: &Path) -> Result<(), Trouble> {
    static N: AtomicU32 = AtomicU32::new(0);
    let probe = dir.join(format!(".geniusclip-{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let created = std::fs::create_dir_all(dir).and_then(|_| std::fs::OpenOptions::new().write(true).create_new(true).open(&probe));
    match created {
        Ok(f) => {
            drop(f);
            if let Err(e) = std::fs::remove_file(&probe) {
                log::warn!("remove {}: {e}", probe.display());
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::StorageFull => Ok(()),
        Err(e) => {
            let trouble = judge(&e, dir.ancestors().any(|a| a.is_dir()), dir.is_dir(), controlled_folder_access());
            log::warn!("can't create files in {}: {e} ({trouble:?})", dir.display());
            Err(trouble)
        }
    }
}

/// `reachable`: some folder on the way to it exists; `exists`: it does itself.
fn judge(e: &Error, reachable: bool, exists: bool, guarded: bool) -> Trouble {
    match e.kind() {
        _ if !reachable => Trouble::Missing,
        ErrorKind::NotFound | ErrorKind::PermissionDenied if guarded => Trouble::Protected,
        // "Not found" from a folder that exists: only a guard answers so.
        ErrorKind::NotFound if exists && cfg!(windows) => Trouble::Protected,
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => Trouble::ReadOnly,
        _ => Trouble::Missing,
    }
}

/// Controlled folder access is on, by policy or in Windows Security.
#[cfg(windows)]
fn controlled_folder_access() -> bool {
    const KEY: &str = r"Microsoft\Windows Defender\Windows Defender Exploit Guard\Controlled Folder Access";
    let on = |root: &str| crate::report::reg_dword(&format!(r"SOFTWARE\{root}{KEY}"), "EnableControlledFolderAccess");
    // 1 blocks; 2 and 4 only write to the event log, 3 guards disk sectors.
    on(r"Policies\").or_else(|| on("")) == Some(1)
}

#[cfg(not(windows))]
fn controlled_folder_access() -> bool {
    false
}

/// A blocked folder is tried again this often at most: every try makes
/// Windows show its own "blocked" notification.
const RETRY: Duration = Duration::from_secs(5);

static KNOWN: Mutex<Vec<(PathBuf, Trouble, Instant)>> = Mutex::new(Vec::new());

fn check_cached(dir: &Path) -> Option<Trouble> {
    let mut known = KNOWN.lock();
    known.retain(|(_, _, at)| at.elapsed() < RETRY);
    if let Some((_, t, _)) = known.iter().find(|(p, _, _)| p == dir) {
        return Some(*t);
    }
    let t = check(dir).err()?;
    known.push((dir.to_path_buf(), t, Instant::now()));
    Some(t)
}

/// What keeps clips or screenshots from being saved, for the UI.
pub fn troubles(settings: &Settings) -> Vec<FolderTrouble> {
    // One folder for both: said once.
    let shots = (settings.screenshots_dir != settings.clips_dir).then_some((true, &settings.screenshots_dir));
    [Some((false, &settings.clips_dir)), shots]
        .into_iter()
        .flatten()
        .filter_map(|(screenshots, dir)| check_cached(dir).map(|trouble| FolderTrouble { screenshots, path: dir.clone(), trouble }))
        .collect()
}

/// After a failed save: the reason, when it is the folder.
pub fn trouble_of(app: &AppHandle, screenshots: bool) -> Option<Trouble> {
    let dir = {
        let st = app.state::<AppState>();
        let s = st.settings.read();
        if screenshots { s.screenshots_dir.clone() } else { s.clips_dir.clone() }
    };
    check_cached(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writable_folder_is_created_and_left_empty() {
        let dir = std::env::temp_dir().join(format!("geniusclip-test-folders-{}", std::process::id())).join("a").join("b");
        assert_eq!(check(&dir), Ok(()));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_file_in_the_way_is_no_folder() {
        let dir = std::env::temp_dir().join(format!("geniusclip-test-folders-file-{}", std::process::id()));
        std::fs::write(&dir, b"x").unwrap();
        assert!(check(&dir).is_err());
        assert!(check(&dir.join("clips")).is_err());
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn reasons() {
        let nf = Error::from(ErrorKind::NotFound);
        let denied = Error::from(ErrorKind::PermissionDenied);
        // Controlled folder access: "not found" in a folder that exists.
        assert_eq!(judge(&nf, true, true, true), Trouble::Protected);
        assert_eq!(judge(&denied, true, true, true), Trouble::Protected);
        assert_eq!(judge(&nf, true, true, false), if cfg!(windows) { Trouble::Protected } else { Trouble::Missing });
        assert_eq!(judge(&denied, true, true, false), Trouble::ReadOnly);
        // An unplugged drive, whatever Defender is set to.
        assert_eq!(judge(&nf, false, false, true), Trouble::Missing);
    }
}
