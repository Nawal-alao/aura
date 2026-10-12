//! Desktop notifications through Omarchy's own notification helper.
//!
//! The daemon runs in the background; when no TUI is attached to it, the only
//! way a mention surfaces is a desktop notification. `/usr/bin/omarchy-notification-send`
//! is Omarchy's front door (busctl → `org.freedesktop.Notifications`), which
//! carries the `omarchy-glyph` and `omarchy-exec-argv` hints the rest of the
//! desktop understands. Spawning it keeps the daemon's dependency tree small and
//! makes the click action (`aura open <room id>`) the same command the bar
//! widget uses, so a joined mention opens the very room.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::rooms::RoomFacts;

/// The bar bullet for "online", reused so the toast and the bar agree on the icon.
const GLYPH: &str = "\u{f0763}";

/// Tracks which mentions were already announced, so one burst of messages
/// produces one toast per room instead of one per publish.
#[derive(Debug, Default)]
pub struct Notifier {
    announced: Mutex<HashMap<String, u64>>,
    /// The first call only records the current counts.
    ///
    /// A daemon restart reseeds mentions from the status file; announcing those
    /// stale counts would toast every room that happened to be unread. The
    /// priming pass makes a restart quiet, and only movement after it counts.
    primed: AtomicBool,
}

impl Notifier {
    /// Announces a toast for every room whose mention count moved upward since
    /// it was last seen, and remembers the new count either way.
    ///
    /// Rooms the user muted and spaces are never announced, and nothing is
    /// announced while a TUI sits attached on the same machine (that is what
    /// `client_attached` suppresses). Returns the number of toasts sent.
    pub fn observe(&self, rooms: &[RoomFacts], attached: bool) -> usize {
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // The first call only records the current counts. A restart reseeds
        // mentions from the status file, and announcing those would toast every
        // room that happened to be unread.
        let primed = self.primed.swap(true, Ordering::Relaxed);

        let mut sent = 0;
        for room in rooms {
            if room.is_space || room.muted || room.mentions == 0 {
                continue;
            }
            let last = announced.get(&room.room_id).copied().unwrap_or(0);
            if room.mentions <= last {
                continue;
            }
            // Recorded under the same lock the drop below would not see: a fast
            // read or a TUI closing must not make the same batch toast twice.
            announced.insert(room.room_id.clone(), room.mentions);
            if !attached
                && primed
                && send(&room.display_name(), &room.room_id, room.preview.as_deref())
            {
                sent += 1;
            }
        }
        sent
    }
}

/// Fires one toast, detached so a slow D-Bus call never blocks the sync loop.
///
/// The helper argues everything as its own argv entry (`--exec aura open
/// <room id>`), so the room id and preview can never be re-parsed into options.
fn send(room_name: &str, room_id: &str, preview: Option<&str>) -> bool {
    let preview = preview.unwrap_or("a new mention");
    let child = std::process::Command::new("/usr/bin/omarchy-notification-send")
        .arg("--app-name")
        .arg("Aura")
        .arg("-g")
        .arg(GLYPH)
        .arg("--exec")
        .arg("aura")
        .arg("open")
        .arg(room_id)
        .arg(room_name)
        .arg(preview)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, "could not spawn omarchy-notification-send");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Notifier;
    use crate::rooms::RoomFacts;

    fn mention(room_id: &str, mentions: u64, muted: bool) -> RoomFacts {
        RoomFacts {
            room_id: room_id.into(),
            name: Some("Room".into()),
            heroes: vec![],
            left: false,
            muted,
            joined_members: 2,
            unread_messages: 0,
            unread_notifications: 0,
            mentions,
            last_activity: 0,
            preview: Some("hey".into()),
            is_space: false,
            parents: vec![],
        }
    }

    #[test]
    fn the_first_call_primes_without_sending() {
        // A restart must not toast every room that happens to be unread already.
        let notifier = Notifier::default();
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 3, false)], false),
            0,
            "the priming pass is silent"
        );
    }

    #[test]
    fn a_new_mention_toasts_but_not_twice() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, false)], false);

        let burst = vec![mention("!a:matrix.org", 1, false)];
        assert_eq!(notifier.observe(&burst, false), 1, "the first catch is a toast");
        assert_eq!(
            notifier.observe(&burst, false),
            0,
            "the same mention must not toast again"
        );

        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 2, false)], false),
            1,
            "a second, newer mention toasts again"
        );
    }

    #[test]
    fn an_attached_tui_is_quiet() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, false)], false);
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 2, false)], true),
            0,
            "a TUI on the machine already shows the mention"
        );
    }

    #[test]
    fn muted_rooms_stay_silent() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, true)], false);
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 5, true)], false),
            0,
            "muted means never announced"
        );
    }
}