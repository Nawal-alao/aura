//! Room-level actions: read receipts, leaving and joining.
//!
//! The writes that change a room's membership or its unread state, as opposed
//! to what is said in it.

use matrix_sdk::Client;
use matrix_sdk::room::Receipts;
use matrix_sdk::ruma::RoomOrAliasId;
use matrix_sdk::ruma::OwnedServerName;

use crate::sync::Shared;

use super::lookup;

/// Marks a room read, tolerating a room the client no longer knows about.
pub(super) async fn mark_read(client: &Client, room_id: &str) -> anyhow::Result<()> {
    let Some(room) = lookup(client, room_id) else {
        // The room was left or the id is stale. A no-op is correct: the user's
        // intent was "I have read this", which is already true.
        tracing::debug!(room_id, "mark read for an unknown room ignored");
        return Ok(());
    };

    // A receipt has to point at a real event, so there is nothing to send for a
    // room whose latest event the client has never seen.
    let Some(event_id) = room.latest_event().event_id() else {
        tracing::debug!(room_id, "no known event to mark read");
        return Ok(());
    };

    // All three together, not just the receipt: the fully-read marker drives some
    // clients' badge and the private receipt stops the homeserver re-notifying
    // this device. Sending one alone leaves the unread state inconsistent
    // depending on which client the user happens to open next.
    room.send_multiple_receipts(
        Receipts::new()
            .fully_read_marker(event_id.clone())
            .public_read_receipt(event_id.clone())
            .private_read_receipt(event_id),
    )
    .await?;

    Ok(())
}

/// Sends a read receipt for the room a visible client is reading.
///
/// Returns whether a receipt went out, so the sync loop can wake the publisher.
/// Called on every sync response: the room the user has on screen is read by
/// definition, and a new message must not count as unread just because the user
/// was already looking at that conversation.
///
/// The unread check skips the round trip for a room with nothing new, and the
/// claim skips it while the SDK still reports the room unread after the receipt
/// was sent -- the receipt only takes effect once the server echoes it back.
pub(crate) async fn mark_focused_read(client: &Client, shared: &Shared) -> bool {
    let Some(room_id) = shared.focus_read_target() else {
        return false;
    };
    let Some(room) = lookup(client, &room_id) else {
        return false;
    };

    if room.num_unread_messages() == 0 && room.num_unread_notifications() == 0 {
        return false;
    }

    // A receipt has to point at a real event, and a room the client has never
    // seen cannot be marked read without inventing one.
    let Some(event_id) = room.latest_event().event_id() else {
        return false;
    };
    if !shared.claim_read_receipt(&room_id, event_id.as_str()) {
        return false;
    }

    match mark_read(client, &room_id).await {
        Ok(()) => {
            tracing::debug!(room_id, "marked the focused room read");
            true
        }
        Err(error) => {
            tracing::debug!(%error, room_id, "could not mark the focused room read");
            false
        }
    }
}

/// Leaves a room, tolerating one the client no longer knows about.
pub(super) async fn leave(client: &Client, room_id: &str) -> anyhow::Result<()> {
    let Some(room) = lookup(client, room_id) else {
        tracing::debug!(room_id, "leave for an unknown room ignored");
        return Ok(());
    };

    room.leave().await?;
    Ok(())
}

/// Joins a room the reader named by alias or id, and says which room that was.
///
/// Returns the joined room's id: the caller needs it to open the room and to
/// report it, and it is not something the reader typed. An alias is resolved
/// through the servers in `via`, because an alias only means something to the
/// server that owns it -- asking the homeserver alone gets `M_NOT_FOUND` for an
/// address that plainly exists.
///
/// Deliberately reports its refusals rather than swallowing them: a room the
/// reader asked for and did not get is the one thing they must hear about.
pub(super) async fn join(
    client: &Client,
    room_or_alias: &str,
    via: &[String],
) -> anyhow::Result<String> {
    let room_or_alias = room_or_alias.trim();
    if room_or_alias.is_empty() {
        anyhow::bail!("give me a room alias like #general:example.com");
    }
    // An address with no server in it is an alias on the account's own
    // homeserver, which is the only server that could resolve it.
    let address = if room_or_alias.contains(':') {
        room_or_alias.to_string()
    } else {
        let server = client
            .user_id()
            .map(|user| user.server_name().to_string())
            .ok_or_else(|| anyhow::anyhow!("not logged in, so there is no server to resolve {room_or_alias} on"))?;
        format!("{room_or_alias}:{server}")
    };

    let via: Vec<OwnedServerName> = via
        .iter()
        .map(|server| OwnedServerName::try_from(server.as_str()))
        .collect::<Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("{via:?} is not a server name: {error}"))?;

    let target = <&RoomOrAliasId>::try_from(address.as_str())
        .map_err(|error| anyhow::anyhow!("{address} is not a room alias or id: {error}"))?;
    let room = client.join_room_by_id_or_alias(target, &via).await?;
    let joined = room.room_id().to_string();
    tracing::info!(room_id = %joined, alias = room_or_alias, "joined a room");
    Ok(joined)
}
