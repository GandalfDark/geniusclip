//! "Clip saved" as a notification of the desktop: Wayland lets no app put a
//! window of its own over a game.

use crate::overlay::Shown;
use notify_rust::{Hint, Notification, Timeout, Urgency};
use parking_lot::Mutex;

/// The last one's id: a newer one takes its place, like the toast on Windows.
static LAST: Mutex<u32> = Mutex::new(0);

pub fn create() {}

pub fn show(s: Shown) {
    // Off the caller's thread: a desktop without a notification service lets
    // the call wait.
    let _ = std::thread::Builder::new().name("gc-toast".into()).spawn(move || {
        let mut last = LAST.lock();
        let mut n = Notification::new();
        n.appname("GeniusClip")
            .summary(&s.title)
            .body(&s.sub)
            .icon("com.geniusclip.app")
            .hint(Hint::DesktopEntry("com.geniusclip.app".into()))
            // Not kept in the list of missed notifications.
            .hint(Hint::Transient(true))
            .urgency(if s.error { Urgency::Critical } else { Urgency::Normal })
            .timeout(Timeout::Milliseconds(3000));
        if *last != 0 {
            n.id(*last);
        }
        match n.show() {
            Ok(h) => *last = h.id(),
            Err(e) => log::info!("notification: {e}"),
        }
    });
}
