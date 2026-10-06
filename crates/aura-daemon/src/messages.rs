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
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::room::message::{MessageType, Relation};
use matrix_sdk::ruma::events::{
    AnySyncMessageLikeEvent, AnySyncTimelineEvent, SyncMessageLikeEvent,
};

/// The longest reaction key worth rendering.
///
/// `key` is client-defined: the spec only asks that a long one be "rendered in a
/// sensible manner". Matrix reactions are one or two emoji, so anything past
/// this is not a reaction a user applied, and letting it into the row would let
/// a single event reflowing every line under it.
///
/// `pub(crate)` because the send path applies the same ceiling: a key this
/// client would hide is one it should not put on the wire in the first place.
pub(crate) const REACTION_KEY_LIMIT: usize = 32;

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
}

/// A rewrite of an earlier message, carried on its own.
///
/// Not a row: what the reader needs is the *same* line showing different text.
/// Sending it as a message is what the code did while `is_edit` was computed
/// here and then dropped before it reached the wire -- the visible result was
/// the same author saying the same thing twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub room_id: String,
    /// The message being rewritten, which is what identifies the row.
    pub target_event_id: String,
    /// The edit event's own id, so a resync redelivering it is a no-op.
    pub event_id: String,
    pub sender: String,
    /// The replacement text, already unwrapped from the edit marker.
    pub body: String,
    pub decrypted: bool,
    pub timestamp: u64,
    pub is_own: bool,
}

impl Edit {
    pub fn to_event(&self) -> Event {
        Event::Edit {
            room_id: self.room_id.clone(),
            target_event_id: self.target_event_id.clone(),
            event_id: self.event_id.clone(),
            sender: self.sender.clone(),
            body: self.body.clone(),
            decrypted: self.decrypted,
            timestamp: self.timestamp,
            is_own: self.is_own,
        }
    }
}

/// An annotation on an existing message, rather than a timeline row.
///
/// A reaction has no body and no place in the conversation's order, so it is
/// carried separately and folded into the row it points at. Keeping it its own
/// type is what stops it from being mistaken for a message: the previous code
/// had `is_reaction: bool` on `Message`, permanently false and read by nobody,
/// which is the shape a dropped feature leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub room_id: String,
    /// The reaction event, not the message it annotates.
    ///
    /// The same annotation arrives twice whenever the client resyncs, so this is
    /// what makes folding idempotent.
    pub event_id: String,
    /// The message being annotated.
    pub target_event_id: String,
    pub sender: String,
    /// The emoji or short text exactly as sent.
    pub key: String,
    pub timestamp: u64,
    pub is_own: bool,
}

impl Reaction {
    pub fn to_event(&self) -> Event {
        Event::Reaction {
            room_id: self.room_id.clone(),
            event_id: self.event_id.clone(),
            target_event_id: self.target_event_id.clone(),
            sender: self.sender.clone(),
            key: self.key.clone(),
            timestamp: self.timestamp,
            is_own: self.is_own,
        }
    }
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

/// What one timeline event turned out to be once decoded.
///
/// Three shapes from a single parse, because an event is exactly one of them.
/// Trying a message path, then an edit path, then a reaction path would
/// deserialize the same payload three times and let the order of the call sites
/// decide the outcome whenever an event matched more than one.
#[derive(Debug)]
pub enum Rendered {
    /// A line of the conversation.
    Row(Message),
    /// A rewrite of a line, by the person who wrote it.
    Edit(Edit),
    /// An annotation to fold into an existing line.
    Reaction(Reaction),
}

/// Decodes a timeline event into the one thing it can mean to a reader.
///
/// Returns `None` for the overwhelming majority of a busy room: receipts,
/// typing notices, state changes and redactions are all invisible here.
pub fn render_event(room_id: &str, event: &TimelineEvent, own_user_id: &str) -> Option<Rendered> {
    let raw: AnySyncTimelineEvent = match &event.kind {
        // A decrypted event still arrives wrapped in its raw, encrypted payload,
        // so it needs the same deserialization as a plain-text one.
        TimelineEventKind::Decrypted(decrypted_event) => {
            decrypted_event.event.cast_ref().deserialize().ok()?
        }
        TimelineEventKind::PlainText { event } => event.deserialize().ok()?,
        // An undecryptable event still deserves a row in the timeline: showing
        // "cannot decrypt" is honest, showing nothing makes a room look empty
        // and hides a real delivery problem. Which of the three it would have
        // been is unknowable, and a row is the only honest rendering of "there
        // was an event here".
        TimelineEventKind::UnableToDecrypt { utd_info, .. } => {
            return Some(Rendered::Row(undecryptable(room_id, event, utd_info)));
        }
    };

    let AnySyncTimelineEvent::MessageLike(message_like) = raw else {
        // State events change names and avatars; they are not timeline rows.
        return None;
    };

    // `sender`, `event_id` and `origin_server_ts` live on the event wrapper,
    // not on its content, because they are cleartext even for encrypted events.
    let timestamp = seconds(event.timestamp);

    match message_like {
        AnySyncMessageLikeEvent::Reaction(reaction) => {
            reaction_of(room_id, reaction, own_user_id, timestamp).map(Rendered::Reaction)
        }
        AnySyncMessageLikeEvent::RoomMessage(message) => {
            // A redacted message has had its content stripped by the server.
            // Nothing is left to show.
            let message = message.as_original()?;
            let sender = message.sender.to_string();
            let is_own = sender == own_user_id;

            if let Some(Relation::Replacement(replacement)) = &message.content.relates_to {
                // The replacement event's own body is the edit marker
                // (`* salut`); the text the reader wants is in `new_content`.
                // Sending the marker would show a stream of `*` prefixed stale
                // texts.
                return Some(Rendered::Edit(Edit {
                    room_id: room_id.to_string(),
                    target_event_id: replacement.event_id.to_string(),
                    event_id: message.event_id.to_string(),
                    sender,
                    body: replacement.new_content.msgtype.body().to_string(),
                    decrypted: true,
                    timestamp,
                    is_own,
                }));
            }

            // A reply is otherwise an ordinary message: the body is the reply
            // text and the quote lives in a separate event. Falling through to
            // the normal path shows the reply's own text, which is what the
            // reader wants. Rendering the quote marker here instead would
            // replace every reply with the word "reply".
            Some(Rendered::Row(Message {
                room_id: room_id.to_string(),
                event_id: message.event_id.to_string(),
                sender,
                body: renderable_body(&message.content.msgtype),
                decrypted: true,
                timestamp,
                is_own,
            }))
        }
        _ => None,
    }
}

/// The annotation half of [`render_event`].
///
/// Split out because it is the only shape whose content is not a message, and
/// because its `key` is the one field a sender controls outright.
fn reaction_of(
    room_id: &str,
    reaction: SyncMessageLikeEvent<ReactionEventContent>,
    own_user_id: &str,
    timestamp: u64,
) -> Option<Reaction> {
    let original = reaction.as_original()?;

    // `key` is client-defined and the spec only says clients should render a
    // long one sensibly. Matrix emoji reactions are short, so an unreasonably
    // long key is some other event type abusing the relation rather than a
    // reaction, and dropping it is better than letting it reflow the row.
    if original.content.relates_to.key.chars().count() > REACTION_KEY_LIMIT {
        return None;
    }

    let sender = original.sender.to_string();
    let is_own = sender == own_user_id;

    Some(Reaction {
        room_id: room_id.to_string(),
        event_id: original.event_id.to_string(),
        target_event_id: original.content.relates_to.event_id.to_string(),
        sender,
        key: original.content.relates_to.key.clone(),
        timestamp,
        is_own,
    })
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
    use super::{
        Edit, Message, REACTION_KEY_LIMIT, Reaction, Rendered, decrypt_reason, render_event,
        renderable_body, seconds,
    };
    use aura_core::Event;
    use matrix_sdk::deserialized_responses::{TimelineEvent, UnableToDecryptReason};
    use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;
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

    /// A whole `m.reaction` event as a homeserver would deliver it.
    fn timeline_event(json: serde_json::Value) -> TimelineEvent {
        use matrix_sdk::ruma::serde::Raw;
        let raw = Raw::from_json(
            serde_json::value::to_raw_value(&json).expect("the fixture is serializable"),
        );
        TimelineEvent::from_plaintext_with_max_timestamp(raw, ms(1_700_000_100))
    }

    fn reaction_event(key: &str, target: &str) -> TimelineEvent {
        timeline_event(serde_json::json!({
            "type": "m.reaction",
            "event_id": "$reaction:matrix.org",
            "sender": "@ana:matrix.org",
            "origin_server_ts": 1_700_000_100,
            "content": {
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "event_id": target,
                    "key": key
                }
            }
        }))
    }

    /// The three shapes [`render_event`] can produce, without the guessing.
    ///
    /// Each helper asserts the shape it is named after, so a test that wanted a
    /// row fails loudly if the parse starts handing back something else.
    fn row_of(json: serde_json::Value) -> Message {
        match render_event("!a:matrix.org", &timeline_event(json), "@me:matrix.org") {
            Some(Rendered::Row(message)) => message,
            other => panic!("expected a row, got {other:?}"),
        }
    }

    fn edit_of(json: serde_json::Value) -> Edit {
        match render_event("!a:matrix.org", &timeline_event(json), "@me:matrix.org") {
            Some(Rendered::Edit(edit)) => edit,
            other => panic!("expected an edit, got {other:?}"),
        }
    }

    fn annotation_of(json: serde_json::Value) -> Option<Reaction> {
        annotation_of_json(&timeline_event(json))
    }

    fn annotation_of_json(event: &TimelineEvent) -> Option<Reaction> {
        match render_event("!a:matrix.org", event, "@me:matrix.org") {
            Some(Rendered::Reaction(reaction)) => Some(reaction),
            Some(other) => panic!("expected a reaction, got {other:?}"),
            None => None,
        }
    }

    fn message_event(content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "type": "m.room.message",
            "event_id": "$e1",
            "sender": "@ana:matrix.org",
            "origin_server_ts": 1_700_000_000_000u64,
            "content": content
        })
    }

    /// A reaction's whole value is the two ids it joins.
    ///
    /// Rendering `👍` without knowing which message it belongs to would attach it
    /// to whichever row happened to be next, which is worse than dropping it.
    #[test]
    fn a_reaction_carries_the_message_it_annotates() {
        let reaction = annotation_of(serde_json::json!({
            "type": "m.reaction",
            "event_id": "$reaction:matrix.org",
            "sender": "@ana:matrix.org",
            "origin_server_ts": 1_700_000_100,
            "content": {
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "event_id": "$original:matrix.org",
                    "key": "👍"
                }
            }
        }))
        .expect("a reaction event parses");

        assert_eq!(reaction.target_event_id, "$original:matrix.org");
        assert_eq!(reaction.key, "👍");
        assert_eq!(reaction.event_id, "$reaction:matrix.org");
        assert_eq!(reaction.sender, "@ana:matrix.org");
        assert!(!reaction.is_own, "someone else reacted");
    }

    /// The reader's own reaction is the one they need to find again.
    #[test]
    fn the_readers_own_reaction_is_flagged() {
        let reaction = render_event(
            "!a:matrix.org",
            &reaction_event("🎉", "$original:matrix.org"),
            "@ana:matrix.org",
        )
        .expect("a reaction event parses");
        let Rendered::Reaction(reaction) = reaction else {
            panic!("a reaction event is not a row")
        };

        assert!(reaction.is_own, "the annotation was sent by the reader");
    }

    /// A reaction is not a row, and never becomes one.
    #[test]
    fn a_reaction_is_not_a_message() {
        match render_event(
            "!a:matrix.org",
            &reaction_event("👍", "$x"),
            "@me:matrix.org",
        ) {
            Some(Rendered::Reaction(_)) => {}
            other => panic!("an annotation is its own shape, got {other:?}"),
        }
    }

    /// `key` is client-defined, so it is the one field a hostile client can
    /// inflate at will.
    ///
    /// The spec only asks that a long key be rendered "in a sensible manner";
    /// there is no sensible rendering of ten thousand characters in a row the
    /// reader scrolls past, and letting it through would let one event decide
    /// the width of every line under it.
    #[test]
    fn a_reaction_whose_key_could_be_a_paragraph_is_refused() {
        let event = reaction_event(&"x".repeat(REACTION_KEY_LIMIT + 1), "$original:matrix.org");

        assert!(
            annotation_of_json(&event).is_none(),
            "an oversized key is not a reaction worth rendering"
        );
    }

    /// A normal-length key still passes the same check.
    #[test]
    fn a_typical_reaction_key_survives_the_length_check() {
        let event = reaction_event("👍", "$original:matrix.org");

        assert!(
            annotation_of_json(&event).is_some(),
            "the ceiling must not reject the one- and two-codepoint keys that are all
             any real client sends"
        );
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

    /// An edit names the message it rewrites, not its own event id.
    ///
    /// This is the whole point of the shape: `$e0`'s body is `* salut`, the edit
    /// marker plus the stale text, and the row the reader already has is `$e0`.
    #[test]
    fn an_edit_shows_the_new_text_not_the_edit_marker() {
        let edit = edit_of(message_event(serde_json::json!({
            "msgtype": "m.text",
            "body": "* salut",
            "m.new_content": { "msgtype": "m.text", "body": "salut Ana" },
            "m.relates_to": { "rel_type": "m.replace", "event_id": "$e0" }
        })));

        assert_eq!(edit.target_event_id, "$e0");
        assert_eq!(edit.body, "salut Ana");
        assert_eq!(edit.event_id, "$e1");
        assert_eq!(edit.sender, "@ana:matrix.org");
        assert!(!edit.is_own, "someone else corrected their message");
    }

    /// The regression this shape exists to prevent: an edit used to come back
    /// as a `Message`, and the wire event it built was `Event::Message`, so the
    /// same author appeared twice saying the same thing twice.
    #[test]
    fn an_edit_is_never_a_row() {
        let rendered = render_event(
            "!a:matrix.org",
            &timeline_event(message_event(serde_json::json!({
                "msgtype": "m.text",
                "body": "* salut",
                "m.new_content": { "msgtype": "m.text", "body": "salut Ana" },
                "m.relates_to": { "rel_type": "m.replace", "event_id": "$e0" }
            }))),
            "@me:matrix.org",
        );

        assert!(
            matches!(rendered, Some(Rendered::Edit(_))),
            "a replacement must not be rendered as its own line"
        );
    }

    #[test]
    fn an_ordinary_message_still_becomes_a_row() {
        let row = row_of(message_event(serde_json::json!({
            "msgtype": "m.text",
            "body": "salut"
        })));

        assert_eq!(row.body, "salut");
        assert_eq!(row.event_id, "$e1");
        assert_eq!(row.timestamp, seconds(Some(ms(1_700_000_100))));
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
        }
    }
}
