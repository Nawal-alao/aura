//! State shared between the daemon, the TUI, and the bar widget.
//!
//! This module is the contract that lets three processes agree on one view of
//! the world without any of them owning another's data:
//!
//! * the **daemon** writes [`Status`] (the bar polls `status.json`)
//! * the **TUI** reads [`Snapshot`] over the socket and reports focus back
//! * both sides speak [`Command`] / [`Event`]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Per-room counters the bar badge needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomCounts {
    /// Events since the user's last read receipt.
    pub unread: u64,
    /// Subset of `unread` that mention the user directly.
    pub mentions: u64,
    /// Messages the user sent and has not seen acked. Purely informational.
    pub pending_echo: u64,
}

impl RoomCounts {
    pub fn is_quiet(&self) -> bool {
        self.unread == 0 && self.mentions == 0 && self.pending_echo == 0
    }
}

/// Room ordering and display state, published so the bar can render a summary
/// without holding a Matrix session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room_id: String,
    /// Display name, or the room id when the room has no name.
    pub name: String,
    /// `direct` for 1:1, `group` for rooms, `lowpriority` for anything muted.
    pub kind: RoomKind,
    #[serde(default)]
    pub counts: RoomCounts,
    /// Unix seconds of the most recent activity.
    pub last_activity: u64,
    #[serde(default)]
    pub notification_count: u64,
    /// Text for the bar tooltip, pre-truncated so the widget stays cheap.
    #[serde(default)]
    pub preview: String,
    /// Whether the room is an `m.space` container rather than a place where
    /// people talk.
    ///
    /// Deliberately a field and not a [`RoomKind`]: the kind answers "how much
    /// should this room interrupt me", and a space answers it with the same
    /// rules as any other room. What differs is what the sidebar draws.
    #[serde(default)]
    pub is_space: bool,
    /// Nesting level in the sidebar tree: `0` is top level, `1` sits directly
    /// under a space, and so on.
    ///
    /// The daemon publishes the resolved number -- it is the one that knows
    /// which parents survived the room cap -- and the TUI only draws what it
    /// says, so the tree has exactly one implementation. `#[serde(default)]`
    /// keeps a status written by an older daemon reading as a flat list
    /// instead of failing to parse.
    #[serde(default)]
    pub depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomKind {
    Direct,
    Group,
    LowPriority,
}

/// Where the daemon is, told by the daemon itself.
///
/// The TUI used to guess: a blank room list with "connecting…" was ambiguous
/// between "the socket is coming up" and "the account is mid-first-sync and will
/// take a while". The phase is the daemon's own word, so the header, the bar
/// widget, `aura doctor` and `aura status` all describe the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// The daemon is starting: no session restored, no sync attempted yet.
    #[default]
    Connecting,
    /// The session is restored and the first full sync is still in flight.
    Syncing,
    /// A sync loop is flowing; the daemon has received at least one response.
    Live,
    /// The last sync stopped; `warnings` carries the reason it stopped.
    Error,
}

/// The daemon's published state. Written to `status.json` and polled by the bar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Bumped on every write so a reader can detect a truncated or stale file.
    #[serde(default)]
    pub revision: u64,
    /// Whether a session is logged in at all.
    #[serde(default)]
    pub connected: bool,
    /// The logged-in Matrix ID, `@user:server`, when the daemon knows it.
    #[serde(default)]
    pub user_id: String,
    /// What the sync loop is doing right now.
    #[serde(default)]
    pub phase: Phase,
    /// True while a TUI is attached and focused, which suppresses toasts.
    #[serde(default)]
    pub client_attached: bool,
    /// Unix seconds; 0 when unknown.
    #[serde(default)]
    pub last_sync: u64,
    /// Sum over every room.
    #[serde(default)]
    pub totals: RoomCounts,
    /// Most active rooms first, capped by the daemon.
    #[serde(default)]
    pub rooms: Vec<RoomSummary>,
    /// Non-fatal problems worth showing in `aura doctor`.
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl Status {
    /// Rebuilds totals from `rooms`. Called after every sync so the badge can
    /// never disagree with the room list.
    pub fn recompute_totals(&mut self) {
        self.totals = self
            .rooms
            .iter()
            .fold(RoomCounts::default(), |mut acc, room| {
                acc.unread += room.counts.unread;
                acc.mentions += room.counts.mentions;
                acc.pending_echo += room.counts.pending_echo;
                acc
            });
    }

    /// What the bar badge shows: mentions outrank plain unreads.
    pub fn badge_count(&self) -> u64 {
        self.totals.mentions.max(self.totals.unread)
    }
}

/// Everything the TUI renders. Served over the socket on request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// Defaulted so a snapshot with a missing or partial `status` still parses.
    /// The bar widget and the TUI both read this over a socket they did not
    /// write, and a bare `{"event":"snapshot"}` is exactly what a bare resync
    /// produces -- failing to parse would leave the client showing nothing.
    #[serde(default)]
    pub status: Status,
    /// Room the user last had open, so a reconnecting TUI can restore it.
    #[serde(default)]
    pub active_room: Option<String>,
    /// Monotonic counter so the TUI can drop out-of-order updates.
    #[serde(default)]
    pub revision: u64,
}

/// Commands sent to the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Command {
    /// Ask for a full snapshot.
    Snapshot,
    /// Report that a TUI is attached and which room is on screen. Used to
    /// suppress notifications for the room the user is already reading.
    Focus(FocusUpdate),
    /// Open a room, usually because the bar badge or a toast was clicked.
    Open { room_id: String },
    /// Mark a room read from the TUI.
    MarkRead { room_id: String },
    /// Send a message the user composed in the TUI.
    ///
    /// `body` is plain text: the TUI owns its own markdown pass and the daemon
    /// has no business second-guessing what should end up as `formatted_body`.
    /// Deliberately not trusted to be well-formed -- an empty body is dropped by
    /// the daemon rather than sent as an empty room message, which some servers
    /// reject and no user ever means.
    Send { room_id: String, body: String },
    /// Hide rooms from the room list without leaving them.
    Leave { room_id: String },
    /// Trigger a login / re-authentication flow.
    Relogin,
    /// Forget the saved session and stop syncing.
    Logout,
    /// Log in with provided credentials.
    Login {
        user: String,
        password: String,
        /// Another homeserver than the configured one, for `aura login
        /// --homeserver`; `None` keeps the daemon's configuration.
        #[serde(default)]
        homeserver: Option<String>,
    },
    /// Ask the daemon to restart the sync loop.
    Resync,
    /// Load recent history for a room the TUI just opened.
    ///
    /// Sent on room switch rather than once at startup: the daemon cannot know
    /// which room the user will read first, and backfilling every room of a
    /// hundred-room account on attach is a lot of traffic nobody asked for.
    History { room_id: String },
    /// Annotate a message with an emoji.
    ///
    /// `key` is what the reader sees and what gets grouped in the row, so it is
    /// validated by the daemon rather than trusted: an empty or absurdly long
    /// one is refused before it reaches the homeserver.
    React {
        room_id: String,
        /// The message being annotated, not the room's latest event.
        target_event_id: String,
        key: String,
    },
    /// Remove one event the user sent, which is how a reaction is taken back.
    ///
    /// Redaction is irreversible and the server will refuse to redact someone
    /// else's event, so the command names one event rather than a room: a
    /// broad "undo" would be both wrong and unimplementable.
    Redact { room_id: String, event_id: String },
    /// Replace the body of one of the user's own messages.
    ///
    /// An edit is not a new send: the wire form is a replacement event whose
    /// target, not its text, is what other clients use to rewrite the row.
    /// Authoring is checked in the daemon because only the session knows who
    /// the sender really is.
    Edit {
        room_id: String,
        event_id: String,
        new_body: String,
    },
    /// Answer a message below it.
    ///
    /// A reply in Matrix is a normal message quoting its target; the daemon
    /// builds the fallback from the target it fetches, so the TUI only has to
    /// pass the message it is answering and what the user typed.
    Reply {
        room_id: String,
        target_event_id: String,
        body: String,
    },
    /// Start device verification with another user.
    StartVerification { user_id: String },
    /// Accept an incoming verification request.
    AcceptVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Cancel an ongoing verification.
    CancelVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Confirm the SAS emoji match during verification.
    ConfirmVerification {
        user_id: String,
        transaction_id: String,
    },
}

/// The quoted half of a reply, carried on the row that answers it.
///
/// A reply names its target with `m.in_reply_to`; clients without reply
/// support instead prefix the body with a `> <@author> quote` fallback. The
/// daemon keeps both halves: `in_reply_to` lets the TUI resolve the quote
/// against rows it already holds (which is the only way a reply sent by this
/// client has a quote at all, since modern `make_reply_to` adds no fallback),
/// and `author`/`body` cover a target that never arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyQuote {
    /// The event being answered.
    pub in_reply_to: String,
    /// Sender of the quoted message, parsed out of the fallback when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// First line of the quoted message, same provenance as `author`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// One row of a timeline, as carried inside [`Event::History`].
///
/// A struct rather than inline fields because a batch needs a type to hold, and
/// reusing [`Event::Message`]'s shape means the TUI has exactly one code path for
/// "a row arrived", whether it came from `/sync` or from backfill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineMessage {
    pub event_id: String,
    pub sender: String,
    /// Rendered plain text; the TUI applies its own markdown pass.
    pub body: String,
    /// False when E2EE decryption failed. Clients render a placeholder rather
    /// than the ciphertext.
    #[serde(default)]
    pub decrypted: bool,
    pub timestamp: u64,
    #[serde(default)]
    pub is_own: bool,
    /// Present when this row answers an earlier message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ReplyQuote>,
}

/// The TUI's focus report. `visible` is false when the TUI is backgrounded,
/// which is what makes toasts appear again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusUpdate {
    pub room_id: Option<String>,
    /// False when the TUI is not the frontmost window.
    pub visible: bool,
}

/// Events pushed from the daemon to attached clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    /// A new timeline message arrived.
    Message {
        room_id: String,
        event_id: String,
        sender: String,
        /// Rendered plain text; the TUI applies its own markdown pass.
        body: String,
        /// False when E2EE decryption failed. Clients should render a
        /// placeholder rather than the ciphertext.
        #[serde(default)]
        decrypted: bool,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
        /// Optional Matrix content URI for images/files (mxc://...)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mxc_uri: Option<String>,
        /// Optional image width in pixels
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_width: Option<u32>,
        /// Optional image height in pixels
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_height: Option<u32>,
        /// Optional file size in bytes
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
        /// Optional file name
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_name: Option<String>,
        /// Optional thread root event ID (for messages in a thread)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_root: Option<String>,
        /// Present when this row answers an earlier message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<ReplyQuote>,
    },
    /// An existing message was rewritten by its author.
    ///
    /// Separate from [`Event::Message`] because it is not new activity: it must
    /// replace a row that is already on screen rather than add one. Sending it
    /// as a message would show the same author saying the same thing twice,
    /// which is what the code did while `is_edit` was computed in the daemon and
    /// then dropped before it reached the wire.
    Edit {
        room_id: String,
        /// The message being rewritten, not the edit event itself.
        target_event_id: String,
        /// The edit event's own id, so a resync redelivering it is a no-op.
        event_id: String,
        sender: String,
        /// The replacement text, already unwrapped from the edit marker.
        body: String,
        #[serde(default)]
        decrypted: bool,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
    },
    /// Counters changed.
    Status(Box<Status>),
    /// The daemon was asked to open a room, usually because the bar widget was
    /// clicked. Broadcast rather than answered so every attached TUI lands on the
    /// same room: two clients disagreeing about which room is open is worse than
    /// a redundant room switch.
    OpenRoom { room_id: String },
    /// Sent to a client the moment it attaches, and in reply to
    /// [`Command::Snapshot`]. Carries the full state rather than a delta so a
    /// client never has to reconstruct it from the events it happened to miss.
    Snapshot(Box<Snapshot>),
    /// The sync loop stopped, and why.
    SyncError { message: String },
    /// A room key request needs a decision from the user.
    KeyRequest {
        #[serde(default)]
        requester: String,
        #[serde(default)]
        room_id: Option<String>,
    },
    /// Cross-signing verification is required.
    VerificationNeeded { user_id: String },
    /// Nothing further to send; the client should ask for a snapshot.
    Heartbeat,
    /// Someone annotated an existing message.
    ///
    /// Not a timeline row: a reaction has no body and no place in the
    /// conversation's order, only on the message it points at. Clients fold it
    /// into the row whose `event_id` matches `target_event_id`, which is why the
    /// target travels with it -- a client that attached after the annotation was
    /// sent has no row yet, and keeps the reaction queued until the backfill
    /// brings one rather than inventing a row of its own.
    Reaction {
        room_id: String,
        /// The reaction event itself, so the same annotation arriving twice
        /// (a resync after a restart) does not become two thumbs.
        event_id: String,
        /// The message being annotated.
        target_event_id: String,
        sender: String,
        /// The emoji or short text, exactly as sent.
        key: String,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
    },
    /// A verification flow has started with another device.
    VerificationStarted {
        transaction_id: String,
        other_user_id: String,
        other_device_id: String,
    },
    /// The SAS emoji to compare with the other party.
    VerificationEmoji {
        transaction_id: String,
        emoji: Vec<String>,
    },
    /// Verification completed successfully.
    VerificationDone { transaction_id: String },
    /// Verification was cancelled or failed.
    VerificationCancelled {
        transaction_id: String,
        reason: String,
    },
    /// Recent history for one room, oldest first, in reply to
    /// [`Command::History`].
    ///
    /// A batch rather than a run of [`Event::Message`]: history is not "new
    /// activity", so it must not arrive interleaved with live messages, and a
    /// hundred one-line events would make the TUI re-sort on every arrival. One
    /// frame, one insertion, and a client that reconnects mid-reply either gets
    /// the whole room or none of it.
    History {
        room_id: String,
        messages: Vec<TimelineMessage>,
    },
}

/// Key used to suppress self-notifications without leaking ids into the log.
pub type RoomKey = String;

/// Counts grouped by room, as the daemon tracks them.
pub type CountsByRoom = BTreeMap<RoomKey, RoomCounts>;

#[cfg(test)]
mod tests {
    use super::{Event, RoomCounts, RoomKind, RoomSummary, Snapshot, Status};

    fn room(id: &str, unread: u64, mentions: u64) -> RoomSummary {
        RoomSummary {
            room_id: id.to_string(),
            name: id.to_string(),
            kind: RoomKind::Direct,
            counts: RoomCounts {
                unread,
                mentions,
                pending_echo: 0,
            },
            last_activity: 0,
            notification_count: 0,
            preview: String::new(),
            is_space: false,
            depth: 0,
        }
    }

    #[test]
    fn totals_sum_across_rooms() {
        let mut status = Status {
            connected: true,
            rooms: vec![room("!a", 3, 1), room("!b", 4, 0)],
            ..Status::default()
        };
        status.recompute_totals();
        assert_eq!(status.totals.unread, 7);
        assert_eq!(status.totals.mentions, 1);
    }

    #[test]
    fn badge_prefers_mentions() {
        let mut status = Status {
            rooms: vec![room("!a", 2, 5)],
            ..Status::default()
        };
        status.recompute_totals();
        // A mention is what the user must not miss, so it wins the badge even
        // though it is a subset of unreads.
        assert_eq!(status.badge_count(), 5);
    }

    #[test]
    fn quiet_when_nothing_pending() {
        assert!(RoomCounts::default().is_quiet());
        assert!(
            !RoomCounts {
                unread: 1,
                ..Default::default()
            }
            .is_quiet()
        );
    }

    #[test]
    fn status_round_trips_through_json() {
        // The bar widget parses exactly this shape, so the wire form matters.
        let mut status = Status {
            connected: true,
            client_attached: true,
            last_sync: 1_700_000_000,
            rooms: vec![room("!a:matrix.org", 2, 1)],
            warnings: vec!["keys not uploaded".to_string()],
            ..Status::default()
        };
        status.recompute_totals();

        let json = serde_json::to_string(&status).unwrap();
        let parsed: Status = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, status);
    }

    #[test]
    fn partial_status_json_still_parses() {
        // A hand-written or older status file must not break the bar widget.
        let parsed: Status = serde_json::from_str(r##"{"connected":true,"revision":3}"##).unwrap();
        assert!(parsed.connected);
        assert_eq!(parsed.revision, 3);
        assert!(parsed.rooms.is_empty());
        assert_eq!(parsed.badge_count(), 0);
    }

    #[test]
    fn a_room_written_before_spaces_existed_still_parses() {
        // The daemon grew `is_space` and `depth` after the first release: a
        // status file on disk, or a socket from a daemon that predates the
        // upgrade, has neither. The fields have defaults so that reads as
        // "a flat list of plain rooms" rather than a parse error.
        let parsed: RoomSummary = serde_json::from_str(
            r##"{"room_id":"!a:matrix.org","name":"Ana","kind":"direct","last_activity":1}"##,
        )
        .unwrap();
        assert!(!parsed.is_space);
        assert_eq!(parsed.depth, 0);
        assert_eq!(parsed.counts, RoomCounts::default());
    }

    #[test]
    fn commands_and_events_are_tagged() {
        let command = serde_json::to_string(&super::Command::MarkRead {
            room_id: "!a:matrix.org".to_string(),
        })
        .unwrap();
        assert_eq!(
            command,
            r##"{"cmd":"mark-read","room_id":"!a:matrix.org"}"##
        );

        let event: Event =
            serde_json::from_str(r##"{"event":"sync-error","message":"boom"}"##).unwrap();
        assert!(matches!(event, Event::SyncError { .. }));
    }

    #[test]
    fn a_composed_message_survives_the_wire() {
        // The composer is the only place a user types arbitrary text, so quotes,
        // newlines and unicode all have to survive. This is exactly what the TUI
        // writes and the daemon parses.
        let line = serde_json::to_string(&super::Command::Send {
            room_id: "!a:matrix.org".to_string(),
            body: "salut \"ça va\" ?\nligne 2 \u{1f600}".to_string(),
        })
        .unwrap();
        assert!(
            line.starts_with(r#"{"cmd":"send","room_id":"!a:matrix.org","body":"#),
            "{line}"
        );

        let parsed: super::Command = serde_json::from_str(&line).expect("round trip");
        let super::Command::Send { room_id, body } = parsed else {
            panic!("expected a send command, got {parsed:?}")
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(body, "salut \"ça va\" ?\nligne 2 \u{1f600}");
    }

    #[test]
    fn an_open_room_request_reaches_every_client() {
        // Clicking a room in the bar is broadcast, not replied to: two TUIs
        // disagreeing about which room is open is worse than a redundant switch.
        let json = serde_json::to_string(&Event::OpenRoom {
            room_id: "!a:matrix.org".to_string(),
        })
        .unwrap();
        assert_eq!(json, r##"{"event":"open-room","room_id":"!a:matrix.org"}"##);

        let Event::OpenRoom { room_id } = serde_json::from_str(&json).unwrap() else {
            panic!("expected an open-room event")
        };
        assert_eq!(room_id, "!a:matrix.org");
    }

    #[test]
    fn snapshot_carries_active_room_and_revision() {
        // A TUI that reconnects mid-session uses this to restore the room the
        // user was reading; without it, reopening the TUI loses their place.
        let json = serde_json::to_string(&Event::Snapshot(Box::new(Snapshot {
            status: Status {
                connected: true,
                ..Status::default()
            },
            active_room: Some("!a:matrix.org".to_string()),
            revision: 9,
        })))
        .unwrap();

        assert!(json.contains(r#""event":"snapshot""#), "{json}");

        let Event::Snapshot(snapshot) = serde_json::from_str(&json).unwrap() else {
            panic!("expected a snapshot event")
        };
        assert_eq!(snapshot.active_room.as_deref(), Some("!a:matrix.org"));
        assert_eq!(snapshot.revision, 9);
        assert!(snapshot.status.connected);
    }

    #[test]
    fn an_absent_active_room_is_not_an_error() {
        // A TUI attaching before any room has been opened must parse cleanly
        // rather than treat the missing field as malformed.
        let Event::Snapshot(snapshot) = serde_json::from_str(r##"{"event":"snapshot"}"##).unwrap()
        else {
            panic!("expected a snapshot event")
        };
        assert_eq!(snapshot.active_room, None);
    }

    #[test]
    fn undecryptable_message_is_marked_not_silent() {
        let event: Event = serde_json::from_str(
            r##"{"event":"message","room_id":"!a","event_id":"$e","sender":"@b",
                "body":"","decrypted":false,"timestamp":1}"##,
        )
        .unwrap();
        match event {
            Event::Message { decrypted, .. } => assert!(!decrypted),
            other => panic!("unexpected {other:?}"),
        }
    }
}
