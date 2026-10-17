//! Composing and changing messages on the wire.
//!
//! Sending, reacting, editing, replying and redacting: the writes a client asks
//! for. Each resolves the room, builds the event the SDK expects and reports the
//! id it landed as, so the daemon can echo it back without waiting for sync.

use matrix_sdk::Client;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::room::reply::{EnforceThread, Reply};
use matrix_sdk::ruma::EventId;
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::Annotation;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, ReplyWithinThread, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
};

use crate::messages;

use super::lookup;

/// Sends a composed message.
///
/// `RoomMessageEventContent::text_plain` rather than a markdown helper on
/// purpose: the TUI already renders markdown and the user typed exactly these
/// bytes, so re-encoding would risk a round trip through a formatter that
/// disagrees with what is on screen. The SDK still encrypts and retries it,
/// which is the part that actually needs the daemon.
///
/// An empty or whitespace-only body is dropped without a round trip. Users hit
/// this by reflex on Enter in an empty composer, and some homeservers reject an
/// event with an empty body, so the alternative is a red status line for
/// something that was not a mistake.
pub(super) async fn send_message(
    client: &Client,
    room_id: &str,
    body: &str,
) -> anyhow::Result<Option<String>> {
    if !worth_sending(body) {
        tracing::debug!(room_id, "empty composer ignored");
        return Ok(None);
    }

    let Some(room) = lookup(client, room_id) else {
        // Unlike mark-read, this is a real failure: the user has text in hand
        // that will be silently lost if we pretend it went out.
        anyhow::bail!("cannot send to {room_id}: the room is not joined");
    };

    let sent = room.send(RoomMessageEventContent::text_plain(body)).await?;
    let event_id = sent.response.event_id.to_string();
    tracing::info!(room_id, length = body.chars().count(), "sent a message");
    Ok(Some(event_id))
}

/// Whether a composed body is worth a homeserver round trip.
///
/// Split out from [`send_message`] because it is the only part of the send path
/// that can be decided without a live `Client`, and it is the part with actual
/// edge cases.
pub(super) fn worth_sending(body: &str) -> bool {
    !body.trim().is_empty()
}

/// Sends an annotation on a message.
///
/// Not a row and not a `RoomMessageEventContent`: `m.reaction` is its own event
/// type whose whole payload is the target id and the emoji, and sending it as a
/// message would put a line reading "👍" in the conversation.
///
/// The command is validated here rather than by the server so the failure names
/// what was wrong. A homeserver that rejects a bad key answers with a bare M_
/// code the user cannot act on.
pub(super) async fn send_reaction(
    client: &Client,
    room_id: &str,
    target_event_id: &str,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let relates_to = annotation(target_event_id, key)?;

    let Some(room) = lookup(client, room_id) else {
        // Unlike mark-read, this is a real failure: the reader is looking at a
        // row and asked to react to it, and pretending it went out would make
        // the reaction vanish on the next sync.
        anyhow::bail!("cannot react in {room_id}: the room is not joined");
    };

    let sent = room.send(ReactionEventContent::new(relates_to)).await?;
    tracing::info!(room_id, key, "sent a reaction");
    Ok(Some(sent.response.event_id.to_string()))
}

/// Builds the annotation a reaction event carries.
///
/// Pure, so the rules can be tested without a live homeserver -- which is the
/// only way they have ever been checked.
pub(super) fn annotation(target_event_id: &str, key: &str) -> anyhow::Result<Annotation> {
    // An empty key is never what the user meant: it is Enter pressed in a
    // prompt that was left blank. The homeserver accepts it, and the row it
    // lands on then shows a count with no emoji behind it.
    if key.is_empty() {
        anyhow::bail!("a reaction needs a key");
    }

    // Our own renderer drops a key this long (see `REACTION_KEY_LIMIT`), so
    // sending one would put an annotation on the wire that this client, and
    // every client applying the same rule, then refuses to show.
    if key.chars().count() > messages::REACTION_KEY_LIMIT {
        anyhow::bail!(
            "a reaction key may be at most {} characters",
            messages::REACTION_KEY_LIMIT
        );
    }

    let target = EventId::parse(target_event_id)
        .map_err(|error| anyhow::anyhow!("{target_event_id} is not an event id: {error}"))?;
    Ok(Annotation::new(target, key.to_string()))
}

/// Removes one event, which is how a reaction is taken back.
///
/// The server is the one that decides whether the user may redact this
/// particular event, so there is no sender check here: asking is both correct
/// and the only thing that stays right when the room's history changes.
pub(super) async fn redact(client: &Client, room_id: &str, event_id: &str) -> anyhow::Result<()> {
    let target = EventId::parse(event_id)
        .map_err(|error| anyhow::anyhow!("{event_id} is not an event id: {error}"))?;

    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot redact in {room_id}: the room is not joined");
    };

    // No reason: the TUI has nowhere to put one yet, and a redaction with no
    // reason still removes the event for everyone.
    room.redact(&target, None, None).await?;
    tracing::info!(room_id, event_id, "redacted an event");
    Ok(())
}

/// Replaces the body of one of the user's own messages.
///
/// The SDK fetches the original event to prove authorship before building the
/// replacement, so an edit of a message that was never ours fails here with a
/// name the user can act on instead of a bare M_ rejection from the server.
pub(super) async fn send_edit(
    client: &Client,
    room_id: &str,
    event_id: &str,
    new_body: &str,
) -> anyhow::Result<Option<String>> {
    if !worth_sending(new_body) {
        tracing::debug!(room_id, event_id, "empty edit ignored");
        return Ok(None);
    }

    let target = EventId::parse(event_id)
        .map_err(|error| anyhow::anyhow!("{event_id} is not an event id: {error}"))?;

    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot edit in {room_id}: the room is not joined");
    };

    let content =
        EditedContent::RoomMessage(RoomMessageEventContentWithoutRelation::text_plain(new_body));
    let edit = room.make_edit_event(&target, content).await?;
    let sent = room.send(edit).await?;
    tracing::info!(room_id, event_id, "edited a message");
    Ok(Some(sent.response.event_id.to_string()))
}

/// Answers a message below it.
///
/// The SDK rebuilds the quoted fallback from the target it holds in its store,
/// so the TUI never has to carry "what the other person wrote" across the wire
/// -- it would be stale the moment the target is edited anyway. Without
/// `thread` the reply keeps whatever thread relation the target already has,
/// which is the least surprising shape for a flat chat client; with it the
/// answer is forced into a thread rooted at the target (the SDK starts one when
/// the target is not already threaded).
pub(super) async fn send_reply(
    client: &Client,
    room_id: &str,
    target_event_id: &str,
    body: &str,
    thread: bool,
) -> anyhow::Result<Option<String>> {
    if !worth_sending(body) {
        tracing::debug!(room_id, target_event_id, "empty reply ignored");
        return Ok(None);
    }

    let target = EventId::parse(target_event_id)
        .map_err(|error| anyhow::anyhow!("{target_event_id} is not an event id: {error}"))?;

    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot reply in {room_id}: the room is not joined");
    };

    let enforce_thread = if thread {
        EnforceThread::Threaded(ReplyWithinThread::Yes)
    } else {
        EnforceThread::MaybeThreaded
    };
    let reply = Reply {
        event_id: target.to_owned(),
        enforce_thread,
        add_mentions: AddMentions::Yes,
    };
    let event = room
        .make_reply_event(
            RoomMessageEventContentWithoutRelation::text_plain(body),
            reply,
        )
        .await?;
    let sent = room.send(event).await?;
    tracing::info!(room_id, target_event_id, thread, "sent a reply");
    Ok(Some(sent.response.event_id.to_string()))
}
