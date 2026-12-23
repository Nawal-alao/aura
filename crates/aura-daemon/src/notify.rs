//! Desktop notifications through Omarchy's own notification helper.
//!
//! The daemon runs in the background; when no TUI is attached to it, the only
//! way a mention surfaces is a desktop notification. `omarchy-notification-send`
//! is Omarchy's front door (busctl → `org.freedesktop.Notifications`), which
//! carries the `omarchy-glyph` and `omarchy-exec-argv` hints the rest of the
//! desktop understands. It is resolved through `PATH`, not a fixed absolute
//! path, so a user-installed or relocated copy is used. Spawning it keeps the
//! daemon's dependency tree small and makes the click action
//! (`aura open <room id>`) the same command the bar widget uses, so a joined
//! mention opens the very room.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::rooms::RoomFacts;

/// The bar bullet for "online", reused so the toast and the bar agree on the icon.
const GLYPH: &str = "\u{f0763}";

/// Omarchy's notification front door, resolved through `PATH`. It carries the
/// `omarchy-glyph` and `omarchy-exec-argv` hints the rest of the desktop
/// understands and routes the click to `aura open <room id>`.
const OMARCHY_NOTIFICATION_SEND: &str = "omarchy-notification-send";

/// The flat fallback when Omarchy's helper is not installed.
const NOTIFY_SEND: &str = "notify-send";

/// What `observe` needs to decide on and shape a toast.
///
/// `attached` and `focused` are the live state of the TUI; `in_active_room` and
/// `timeout_ms` come from the configuration and are constant for the daemon's
/// life.
#[derive(Debug, Clone, Copy)]
pub struct Settings<'a> {
    /// Whether a TUI is attached to this daemon.
    pub attached: bool,
    /// The room a visible TUI is reading, if any.
    pub focused: Option<&'a str>,
    /// `notify_in_active_room`: let the room on screen keep its own toast.
    pub in_active_room: bool,
    /// `notify_timeout_ms`: how long the toast stays, in milliseconds. `0` means
    /// never expire and `-1` the server's own default.
    pub timeout_ms: i64,
}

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
    /// Rooms the user muted and spaces are never announced. An attached TUI
    /// silences the whole thing, unless `notify_in_active_room` is set and the
    /// mention is for the room that TUI is reading: that setting is the reader
    /// asking to hear about the room in front of them anyway. Returns the number
    /// of toasts sent.
    pub fn observe(&self, rooms: &[RoomFacts], settings: Settings<'_>) -> usize {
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
            let active = settings.focused == Some(room.room_id.as_str());
            let suppressed = settings.attached && !(settings.in_active_room && active);
            if !suppressed
                && primed
                && send(
                    &room.display_name(),
                    &room.room_id,
                    room.preview.as_deref(),
                    settings.timeout_ms,
                )
            {
                sent += 1;
            }
        }
        sent
    }
}

/// Fires one toast, detached so a slow D-Bus call never blocks the sync loop.
///
/// Omarchy's helper is tried first, for its glyph and click action; when it is
/// not installed the flat `notify-send` is used instead, so a mention still
/// surfaces on a machine without Omarchy. The room id and preview are always
/// separate argv entries, never re-parsed into options.
fn send(room_name: &str, room_id: &str, preview: Option<&str>, timeout_ms: i64) -> bool {
    let preview = preview.unwrap_or("a new mention");
    spawn_omarchy(room_name, room_id, preview, timeout_ms)
        || spawn_notify_send(room_name, preview, timeout_ms)
}

/// The Aura logo image, used for notifications when available.
/// Falls back to the default glyph when the file is not present.

/// Gets the absolute path to the Aura logo, or `None` if not found.
fn aura_logo_path() -> Option<std::path::PathBuf> {
    // Common install locations.
    for candidate in [
        "/usr/share/omarchy/bin/aura.png",
        "/usr/share/pixmaps/aura.png",
    ] {
        let p = std::path::PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    // Repo assets (works when running from a source checkout).
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = manifest.parent().and_then(|p| p.parent()) {
        let p = root.join("assets/aura.png");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Spawns Omarchy's helper, or reports that it is not there to spawn.
fn spawn_omarchy(room_name: &str, room_id: &str, preview: &str, timeout_ms: i64) -> bool {
    // Defense in depth: the id comes from the server, but it is handed to
    // another program as argv, so a value that is not a Matrix room id -- a
    // control character, a space, something that does not look like `!local:host`
    // -- is dropped rather than passed on. The caller then falls back to the
    // flat notifier, which never sees the id.
    if !valid_room_id(room_id) {
        tracing::warn!(
            room_id,
            "not a valid room id; not passing it to the notifier"
        );
        return false;
    }
    // Prefer the Aura logo when building the omarchy-notification-send command.
    let logo = aura_logo_path();
    let mut command = std::process::Command::new(OMARCHY_NOTIFICATION_SEND);
    command
        .arg("--app-name")
        .arg("Aura");
    // Use the logo image if available, otherwise fall back to the default glyph
    if let Some(path) = logo {
        command.arg("-i").arg(path);
    } else {
        command.arg("-g").arg(GLYPH);
    }
    command
        .arg("-t")
        .arg(timeout_ms.to_string())
        .arg("--exec")
        .arg("aura")
        .arg("open")
        .arg(room_id)
        .arg(room_name)
        .arg(preview);
    run(command, OMARCHY_NOTIFICATION_SEND)
}

/// True when `room_id` is shaped like a Matrix room id: a leading `!`, a local
/// part, a `:`, and a domain, with no whitespace or control characters anywhere.
///
/// Deliberately stricter than "contains a colon": the value is passed to another
/// program, and a `--`-leading or newline-bearing string in that slot is exactly
/// what the helper's own argv parsing is written to avoid.
fn valid_room_id(room_id: &str) -> bool {
    if !room_id.starts_with('!') {
        return false;
    }
    if room_id.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    match room_id.split_once(':') {
        Some((local, domain)) => local.len() > 1 && !domain.is_empty() && !domain.contains(':'),
        None => false,
    }
}

/// Spawns `notify-send` for a machine without Omarchy's helper.
fn spawn_notify_send(room_name: &str, preview: &str, timeout_ms: i64) -> bool {
    let mut command = std::process::Command::new(NOTIFY_SEND);
    command
        .arg("--app-name")
        .arg("Aura");
    // Use the Aura logo if available, otherwise no custom icon
    if let Some(path) = aura_logo_path() {
        command.arg("-i").arg(path);
    }
    command
        .arg("-t")
        .arg(timeout_ms.to_string())
        .arg(room_name)
        .arg(preview);
    run(command, NOTIFY_SEND)
}

/// Runs a prepared command detached, logging the program that failed.
fn run(mut command: std::process::Command, program: &str) -> bool {
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, program, "could not spawn the notification helper");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Notifier, Settings, valid_room_id};
    use crate::rooms::RoomFacts;

    /// The common case: no TUI attached, so nothing is suppressed.
    fn detached() -> Settings<'static> {
        Settings {
            attached: false,
            focused: None,
            in_active_room: false,
            timeout_ms: 5_000,
        }
    }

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
            topic: None,
            encrypted: false,
            join_rule: None,
            is_space: false,
            unjoined: false,
            parents: vec![],
            unjoined_parents: vec![],
        }
    }

    #[test]
    fn the_first_call_primes_without_sending() {
        // A restart must not toast every room that happens to be unread already.
        let notifier = Notifier::default();
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 3, false)], detached()),
            0,
            "the priming pass is silent"
        );
    }

    #[test]
    fn a_new_mention_toasts_but_not_twice() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, false)], detached());

        let burst = vec![mention("!a:matrix.org", 1, false)];
        assert_eq!(
            notifier.observe(&burst, detached()),
            1,
            "the first catch is a toast"
        );
        assert_eq!(
            notifier.observe(&burst, detached()),
            0,
            "the same mention must not toast again"
        );

        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 2, false)], detached()),
            1,
            "a second, newer mention toasts again"
        );
    }

    #[test]
    fn an_attached_tui_is_quiet() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, false)], detached());
        let attached = Settings {
            attached: true,
            ..detached()
        };
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 2, false)], attached),
            0,
            "a TUI on the machine already shows the mention"
        );
    }

    /// With `notify_in_active_room` on, the room on screen still toasts while
    /// every other room stays silent -- the reader asked to hear about the one
    /// in front of them.
    #[test]
    fn notify_in_active_room_keeps_only_the_focused_room_loud() {
        let notifier = Notifier::default();
        let focus = Settings {
            attached: true,
            focused: Some("!a:matrix.org"),
            in_active_room: true,
            ..detached()
        };
        notifier.observe(&[mention("!a:matrix.org", 0, false)], focus);

        let burst = vec![
            mention("!a:matrix.org", 1, false),
            mention("!b:matrix.org", 1, false),
        ];
        assert_eq!(
            notifier.observe(&burst, focus),
            1,
            "only the focused room rings"
        );
    }

    #[test]
    fn muted_rooms_stay_silent() {
        let notifier = Notifier::default();
        notifier.observe(&[mention("!a:matrix.org", 0, true)], detached());
        assert_eq!(
            notifier.observe(&[mention("!a:matrix.org", 5, true)], detached()),
            0,
            "muted means never announced"
        );
    }

    #[test]
    fn a_room_id_with_a_control_character_or_space_is_rejected() {
        assert!(valid_room_id("!abc:matrix.org"));
        assert!(valid_room_id("!room:example.com"));
        assert!(!valid_room_id("abc:matrix.org"), "needs the leading bang");
        assert!(!valid_room_id("!abc"), "needs a domain");
        assert!(!valid_room_id("!abc:"), "needs a non-empty domain");
        assert!(!valid_room_id("!:matrix.org"), "needs a local part");
        assert!(!valid_room_id("!a:b:c"), "one colon only");
        assert!(!valid_room_id("!a b:matrix.org"), "no spaces");
        assert!(!valid_room_id("!a\nb:matrix.org"), "no control characters");
    }
}
