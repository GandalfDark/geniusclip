//! Sharing: clip files on the clipboard, as file managers put them there,
//! so Ctrl+V in Telegram or Discord attaches them.

use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::Duration;
use tauri::AppHandle;

pub fn copy_files(app: &AppHandle, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        bail!("nothing to copy");
    }
    let uris: Vec<String> = paths.iter().map(|p| gtk::glib::filename_to_uri(p, None).map(|u| u.to_string())).collect::<Result<_, _>>()?;
    let (tx, rx) = channel();
    let set = move || {
        let list = uris.iter().map(|u| format!("{u}\r\n")).collect::<String>();
        // What GNOME's and Cinnamon's file managers paste from.
        let gnome = format!("copy\n{}", uris.join("\n"));
        let targets = [gtk::TargetEntry::new("text/uri-list", gtk::TargetFlags::empty(), 0), gtk::TargetEntry::new("x-special/gnome-copied-files", gtk::TargetFlags::empty(), 1)];
        let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
        let ok = clipboard.set_with_data(&targets, move |_, data, info| {
            let text = if info == 0 { &list } else { &gnome };
            data.set(&data.target(), 8, text.as_bytes());
        });
        let _ = tx.send(ok);
    };
    // GTK belongs to the main thread, where this may be running already.
    if gtk::is_initialized_main_thread() {
        set();
    } else {
        app.run_on_main_thread(set)?;
    }
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(true) => Ok(()),
        _ => Err(anyhow!("the clipboard is unavailable")),
    }
}
