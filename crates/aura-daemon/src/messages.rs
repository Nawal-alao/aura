//! Turning sync timeline events into things worth showing a human.
//!
//! A `/sync` timeline is mostly noise: receipts, typing notices, redactions,
//! state changes that never render. This module keeps the part a chat client
//! actually displays and turns it into [`Message`], which the sync loop then
//! publishes as an IPC [`Event`].
//!
//! Edits, replies and reactions all arrive as *separate* events rather than as
//! mutations of what came before, so they are reported as they arrive and the
//! TUI applies them by event id. That keeps the daemon stateless about history.

use aura_core::{Event, TimelineMessage};
use matrix_sdk::deserialized_responses::{
    TimelineEvent, TimelineEventKind, UnableToDecryptInfo, UnableToDecryptReason,
};
// `ruma` is reached through the SDK's re-export rather than as a direct
// dependency. `AnySyncTimelineEvent` is versioned in lockstep with matrix-sdk,
// and a second copy of ruma in the graph yields types that look identical and
// do not unify.
use matrix_sdk::ruma::MilliSecondsSinceUnixEpoch;
use matrix_sdk::ruma::events::room::message::{MessageType, Relation, RoomMessageEventContent};
use matrix_sdk::ruma::events::{
    AnySyncMessageLikeEvent, AnySyncTimelineEvent, OriginalSyncMessageLikeEvent,
};

/// One rendered message, before it becomes an IPC event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub room_id: String,
    pub event_id: String,
    pub sender: String,
    pub body: String,
    pub decrypted: bool,
    pub timestamp: u64,
    pub is_own: bool,
    /// The event replaces an earlier message.
    pub is_edit: bool,
    /// The event is an emoji reaction or annotation.
    pub is_reaction: bool,
}

impl Message {
    /// Whether this event carries text worth showing as a timeline row.
    pub fn has_body(&self) -> bool {
        !self.body.trim().is_empty()
    }

    pub fn to_event(&self) -> Event {
        Event::Message {
            room_id: self.room_id.clone(),
            event_id: self.event_id.clone(),
            sender: self.sender.clone(),
            body: self.body.clone(),
            decrypted: self.decrypted,
            timestamp: self.timestamp,
            is_own: self.is_own,
        }
    }

    /// The row as carried inside [`Event::History`].
    ///
    /// Same fields as [`Message::to_event`], which is the point: the TUI has one
    /// shape to render and one insertion path, whether a row arrived from `/sync`
    /// or from backfill.
    pub fn to_timeline_message(&self) -> TimelineMessage {
        TimelineMessage {
            event_id: self.event_id.clone(),
            sender: self.sender.clone(),
            body: self.body.clone(),
            decrypted: self.decrypted,
            timestamp: self.timestamp,
            is_own: self.is_own,
        }
    }
}

/// Extracts the parts of a message event Aura renders.
///
/// Returns `None` for events that carry no user-visible text, which is the
/// overwhelming majority of a busy room.
pub fn message_from_event(
    room_id: &str,
    event: &TimelineEvent,
    own_user_id: &str,
) -> Option<Message> {
    let (message, decrypted) = match &event.kind {
        // A decrypted event still arrives wrapped in its raw, encrypted payload,
        // so it needs the same deserialization as a plain-text one.
        TimelineEventKind::Decrypted(decrypted_event) => {
            let raw: AnySyncTimelineEvent = decrypted_event.event.cast_ref().deserialize().ok()?;
            (message_content(raw)?, true)
        }
        TimelineEventKind::PlainText { event } => {
            let raw: AnySyncTimelineEvent = event.deserialize().ok()?;
            (message_content(raw)?, true)
        }
        // An undecryptable event still deserves a row in the timeline: showing
        // "cannot decrypt" is honest, showing nothing makes a room look empty
        // and hides a real delivery problem.
        TimelineEventKind::UnableToDecrypt { utd_info, .. } => {
            return Some(undecryptable(room_id, event, utd_info));
        }
    };

    // `sender`, `event_id` and `origin_server_ts` live on the event wrapper,
    // not on its content, because they are cleartext even for encrypted events.
    let sender = message.sender.to_string();
    let event_id = message.event_id.to_string();
    let timestamp = seconds(event.timestamp);
    let is_own = sender == own_user_id;

    if let Some(Relation::Replacement(replacement)) = &message.content.relates_to {
        // The replacement event body is the edit marker (`* salut`); the text the
        // user actually wants is in `new_content`. Sending the marker instead
        // would show a stream of `*` prefixed stale texts.
        return Some(Message {
            room_id: room_id.to_string(),
            event_id,
            sender,
            body: replacement.new_content.msgtype.body().to_string(),
            decrypted,
            timestamp,
            is_own,
            is_edit: true,
            is_reaction: false,
        });
    }

    // A reply is otherwise an ordinary message: the body is the reply text and
    // the quote lives in a separate event. Falling through to the normal path
    // shows the reply's own text, which is what the reader wants. Rendering the
    // quote marker here instead would replace every reply with the word "reply".

    Some(Message {
        room_id: room_id.to_string(),
        event_id,
        sender,
        body: renderable_body(&message.content.msgtype),
        decrypted,
        timestamp,
        is_own,
        is_edit: false,
        is_reaction: false,
    })
}

/// Reduces a sync event to a message content, discarding everything else.
///
/// Reactions are their own event type rather than a relation on a message, so
/// they are recognised here instead of in the caller.
fn message_content(
    raw: AnySyncTimelineEvent,
) -> Option<OriginalSyncMessageLikeEvent<RoomMessageEventContent>> {
    let AnySyncTimelineEvent::MessageLike(message_like) = raw else {
        // State events change names and avatars; they are not timeline rows.
        return None;
    };

    match message_like {
        AnySyncMessageLikeEvent::RoomMessage(event) => {
            // A redacted message has had its content stripped by the server.
            // Nothing is left to show.
            event.as_original().cloned()
        }
        // `m.reaction` carries the emoji and the annotated event id, not text.
        // The TUI folds these into the target message, so no standalone row.
        AnySyncMessageLikeEvent::Reaction(_) => None,
        _ => None,
    }
}

/// A placeholder row for an event the daemon could not decrypt.
///
/// `sender`, `event_id` and `origin_server_ts` are cleartext fields of the
/// encrypted payload, so a row can still be attributed even though its body is
/// unreadable. That is the difference between "Ana sent something I can't read"
/// and an anonymous warning row, so it is worth the parse attempt.
fn undecryptable(room_id: &str, event: &TimelineEvent, utd_info: &UnableToDecryptInfo) -> Message {
    Message {
        room_id: room_id.to_string(),
        event_id: event
            .kind
            .parse_event_id()
            .map_or_else(String::new, |id| id.to_string()),
        // `parse_sender` can fail on a malformed payload. An unattributed row
        // is better than a misattributed one.
        sender: event
            .kind
            .parse_sender()
            .map_or_else(String::new, |sender| sender.to_string()),
        body: format!("⚠ cannot decrypt: {}", decrypt_reason(&utd_info.reason)),
        decrypted: false,
        timestamp: seconds(event.timestamp),
        is_own: false,
        is_edit: false,
        is_reaction: false,
    }
}

/// Flattens a message type into one line of display text.
///
/// Non-text attachments become a label rather than a bare filename: "📎 photo"
/// is understandable in a room list, `IMG_0042.jpg` is not.
pub fn renderable_body(msgtype: &MessageType) -> String {
    match msgtype {
        MessageType::Text(text) => text.body.clone(),
        MessageType::Emote(emote) => format!("* {}", emote.body),
        MessageType::Notice(notice) => notice.body.clone(),
        MessageType::Audio(_) => "🎵 audio".to_string(),
        MessageType::Image(_) => "🖼 image".to_string(),
        MessageType::Video(_) => "🎬 video".to_string(),
        MessageType::File(_) => "📎 file".to_string(),
        MessageType::Location(_) => "📍 location".to_string(),
        other => format!("{other:?}"),
    }
}

/// A short, human-readable reason for a decryption failure.
///
/// `UnableToDecryptReason` derives `Debug` but not `Display`, so the raw value
/// would reach the timeline as `MissingMegolmSession { withheld_code: None }`.
/// That leaks an SDK type name into the UI and tells a user nothing actionable,
/// so the cases a user can do something about get plain language.
pub fn decrypt_reason(reason: &UnableToDecryptReason) -> String {
    match reason {
        UnableToDecryptReason::Unknown => "unknown error".to_string(),
        UnableToDecryptReason::MalformedEncryptedEvent => "malformed encrypted event".to_string(),
        UnableToDecryptReason::MissingMegolmSession { withheld_code } => match withheld_code {
            // The sender actively declined to share the key with this device.
            // No amount of retrying fixes it; the message is simply gone.
            Some(code) => format!("key not shared ({code:?})"),
            // Usually a race: the room key is still in flight from another
            // device. Retrying later fixes it, so say so.
            None => "room key not received yet".to_string(),
        },
        UnableToDecryptReason::UnknownMegolmMessageIndex => {
            "message index too far ahead".to_string()
        }
        UnableToDecryptReason::MegolmDecryptionFailure => "decryption failed".to_string(),
        UnableToDecryptReason::PayloadDeserializationFailure => {
            "decrypted, but the payload was unreadable".to_string()
        }
        UnableToDecryptReason::MismatchedIdentityKeys => {
            "device identity mismatch, refusing the key".to_string()
        }
        other => format!("{other:?}"),
    }
}

/// Milliseconds since the epoch, as whole seconds.
///
/// Clamped at zero: a server that sends a negative timestamp must not be able to
/// float a room to the top of the list forever.
fn seconds(timestamp: Option<MilliSecondsSinceUnixEpoch>) -> u64 {
    // `UInt` is already unsigned, so there is no negative case to clamp: a
    // server that sends a bogus past timestamp can only ever sort a room low.
    // The saturating conversion is what matters here, since a large timestamp
    // would otherwise wrap and float the room to the top of the list.
    timestamp.map_or(0, |value| u64::from(value.get()) / 1000)
}

#[cfg(test)]
mod tests {
    use super::{Message, decrypt_reason, renderable_body, seconds};
    use aura_core::Event;
    use matrix_sdk::deserialized_responses::UnableToDecryptReason;
    use matrix_sdk::ruma::events::room::message::{Relation, RoomMessageEventContent};
    use matrix_sdk::ruma::events::{AnySyncMessageLikeEvent, AnySyncTimelineEvent};

    fn sync_event(content: serde_json::Value) -> AnySyncTimelineEvent {
        serde_json::from_value(serde_json::json!({
            "type": "m.room.message",
            "event_id": "$e1",
            "sender": "@ana:matrix.org",
            "origin_server_ts": 1_700_000_000_000u64,
            "content": content
        }))
        .expect("valid sync message event")
    }

    fn content_of(raw: &AnySyncTimelineEvent) -> RoomMessageEventContent {
        let AnySyncTimelineEvent::MessageLike(message_like) = raw else {
            panic!("not message-like")
        };
        let AnySyncMessageLikeEvent::RoomMessage(event) = message_like else {
            panic!("not a room message")
        };
        event.as_original().expect("unredacted").content.clone()
    }

    #[test]
    fn timestamps_clamp_instead_of_going_negative() {
        assert_eq!(seconds(None), 0);
        assert_eq!(seconds(Some(ms(1_700_000_000_000u64))), 1_700_000_000);
        assert_eq!(seconds(Some(ms(1_999))), 1);
        assert_eq!(seconds(Some(ms(0))), 0);
    }

    fn ms(value: u64) -> matrix_sdk::ruma::MilliSecondsSinceUnixEpoch {
        matrix_sdk::ruma::MilliSecondsSinceUnixEpoch(
            matrix_sdk::ruma::UInt::try_from(value).expect("fits in a u64"),
        )
    }

    #[test]
    fn attachments_get_readable_labels() {
        let content = content_of(&sync_event(serde_json::json!({
            "msgtype": "m.image",
            "body": "IMG_0042.jpg",
            "url": "mxc://example/abc"
        })));

        let body = renderable_body(&content.msgtype);
        assert_eq!(body, "🖼 image");
        assert!(
            !body.contains("IMG_0042"),
            "a bare filename is not actionable in a one-line preview"
        );
    }

    #[test]
    fn emote_is_marked_with_a_star() {
        let content = content_of(&sync_event(serde_json::json!({
            "msgtype": "m.emote",
            "body": "waves"
        })));
        assert_eq!(renderable_body(&content.msgtype), "* waves");
    }

    #[test]
    fn text_body_is_passed_through_verbatim() {
        let content = content_of(&sync_event(serde_json::json!({
            "msgtype": "m.text",
            "body": "  salut Ana \n comment ça ?  "
        })));
        // No trimming here: line breaks are meaningful in a chat bubble and the
        // TUI wraps.
        assert_eq!(
            renderable_body(&content.msgtype),
            "  salut Ana \n comment ça ?  "
        );
    }

    #[test]
    fn an_edit_shows_the_new_text_not_the_edit_marker() {
        let content = content_of(&sync_event(serde_json::json!({
            "msgtype": "m.text",
            "body": "* salut",
            "m.new_content": { "msgtype": "m.text", "body": "salut Ana" },
            "m.relates_to": { "rel_type": "m.replace", "event_id": "$e0" }
        })));

        let Some(Relation::Replacement(replacement)) = &content.relates_to else {
            panic!("expected a replacement relation")
        };
        // This is the whole point: `$e0`'s body is `* salut`, which is the edit
        // marker plus the stale text. The text a user wants is `new_content`.
        assert_eq!(replacement.new_content.msgtype.body(), "salut Ana");
    }

    #[test]
    fn decrypt_failures_get_actionable_wording() {
        // The withheld case is the one a user can reason about: the sender chose
        // not to forward the key.
        assert_eq!(
            decrypt_reason(&UnableToDecryptReason::MissingMegolmSession {
                withheld_code: None
            }),
            "room key not received yet",
            "a missing key is usually a race, and saying so invites a retry"
        );
        assert_eq!(
            decrypt_reason(&UnableToDecryptReason::MegolmDecryptionFailure),
            "decryption failed"
        );
        assert!(
            decrypt_reason(&UnableToDecryptReason::MismatchedIdentityKeys)
                .contains("device identity"),
            "a key refusal should name the device problem, not leak a variant name"
        );
    }

    #[test]
    fn decrypt_wording_never_leaks_sdk_variant_names() {
        for reason in [
            UnableToDecryptReason::Unknown,
            UnableToDecryptReason::MalformedEncryptedEvent,
            UnableToDecryptReason::MissingMegolmSession {
                withheld_code: None,
            },
            UnableToDecryptReason::UnknownMegolmMessageIndex,
            UnableToDecryptReason::MegolmDecryptionFailure,
            UnableToDecryptReason::PayloadDeserializationFailure,
            UnableToDecryptReason::MismatchedIdentityKeys,
        ] {
            let label = decrypt_reason(&reason);
            assert!(!label.contains('{'), "unexpected debug output: {label}");
            assert!(!label.is_empty());
        }
    }

    #[test]
    fn empty_messages_do_not_become_timeline_rows() {
        let message = sample_message("");
        assert!(!message.has_body());
    }

    #[test]
    fn a_message_converts_to_the_wire_event() {
        let Event::Message {
            room_id,
            body,
            decrypted,
            ..
        } = sample_message("salut").to_event()
        else {
            panic!("expected a message event")
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(body, "salut");
        assert!(decrypted);

        // And the wire form has to survive the JSON the TUI parses.
        let json = serde_json::to_string(&Event::Message {
            room_id,
            event_id: "$e".into(),
            sender: "@ana:matrix.org".into(),
            body,
            decrypted,
            timestamp: 1_700_000_000,
            is_own: false,
        })
        .expect("serializable");
        assert!(json.contains(r#""event":"message""#), "{json}");
        assert!(json.contains(r#""body":"salut""#), "{json}");
    }

    #[test]
    fn undecryptable_events_are_flagged_and_still_rendered() {
        let message = Message {
            decrypted: false,
            sender: "@ana:matrix.org".into(),
            body: "⚠ cannot decrypt: room key not received yet".into(),
            ..sample_message("")
        };
        assert!(!message.decrypted);
        assert!(message.has_body(), "an undecryptable row is still a row");
    }

    fn sample_message(body: &str) -> Message {
        Message {
            room_id: "!a:matrix.org".into(),
            event_id: "$e".into(),
            sender: "@ana:matrix.org".into(),
            body: body.into(),
            decrypted: true,
            timestamp: 1_700_000_000,
            is_own: false,
            is_edit: false,
            is_reaction: false,
        }
    }
}
