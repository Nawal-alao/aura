//! Room-level actions: read receipts, leaving and joining.
//!
//! The writes that change a room's membership or its unread state, as opposed
//! to what is said in it.

use std::collections::{HashMap, HashSet};

use matrix_sdk::Client;
use matrix_sdk::Room;
use matrix_sdk::room::Receipts;
use matrix_sdk::ruma::OwnedRoomId;
use matrix_sdk::ruma::OwnedServerName;
use matrix_sdk::ruma::RoomOrAliasId;
use matrix_sdk::ruma::UserId;
use matrix_sdk::ruma::api::client::room::Visibility;
use matrix_sdk::ruma::api::client::room::create_room::v3::{
    CreationContent, Request as CreateRoomRequest, RoomPreset,
};
use matrix_sdk::ruma::api::client::space::get_hierarchy;
use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
use matrix_sdk::ruma::events::space::parent::SpaceParentEventContent;
use matrix_sdk::ruma::room::{JoinRuleSummary, RoomType};
use matrix_sdk::ruma::serde::Raw;

use aura_core::state::{CreateRoom, RoomPreview, RoomVisibility, SpaceRoom};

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

/// Leaves a room, and forgets it when asked.
///
/// Tolerates a room the client no longer knows about: a leave the user asked
/// for twice, or after the room already dropped off, is already what they
/// wanted.
///
/// Forgetting is chained here rather than left as a separate command because
/// the room list drops a left room on the next publish -- by the time a
/// standalone forget could be sent, there would be nothing left on screen to
/// name it. `forget` only runs once the leave has been accepted, so a leave
/// that is refused does not erase a room the user is still in.
pub(super) async fn leave(client: &Client, room_id: &str, forget: bool) -> anyhow::Result<()> {
    let Some(room) = lookup(client, room_id) else {
        tracing::debug!(room_id, "leave for an unknown room ignored");
        return Ok(());
    };

    room.leave().await?;
    if forget {
        room.forget().await?;
    }
    Ok(())
}

/// Creates a room, or an `m.space` container, and files it under its parent.
///
/// Returns the new room's id, which is not something the reader typed and is
/// what the caller opens.
///
/// Everything is validated before the request goes out: a name is required (an
/// unnamed room is a raw id in the sidebar), every invitee must parse (inviting
/// three of four people silently is a surprise the dialog cannot undo), and an
/// alias is refused on a private room (it belongs to the public directory, and
/// sending it anyway creates a room whose alias never resolves).
pub(super) async fn create_room(client: &Client, request: &CreateRoom) -> anyhow::Result<String> {
    let name = request.name.trim();
    if name.is_empty() {
        anyhow::bail!("give the room a name -- an unnamed room shows as its raw id");
    }

    let mut invite = Vec::with_capacity(request.invitees.len());
    for invitee in &request.invitees {
        let invitee = invitee.trim();
        if invitee.is_empty() {
            continue;
        }
        let user = UserId::parse(invitee)
            .map_err(|error| anyhow::anyhow!("`{invitee}` is not a user id: {error}"))?;
        invite.push(user);
    }

    let alias = request
        .alias
        .as_deref()
        .map(str::trim)
        .map(|alias| {
            alias
                .trim_start_matches('#')
                .split(':')
                .next()
                .unwrap_or(alias)
        })
        .filter(|alias| !alias.is_empty());
    if alias.is_some() && request.visibility != RoomVisibility::Public {
        anyhow::bail!("a room alias needs a public room -- switch visibility to public first");
    }

    // `type: m.space` lives in `m.room.create`, which the createRoom endpoint
    // takes as raw content rather than as a typed field.
    let creation_content = if request.space {
        let mut content = CreationContent::new();
        content.room_type = Some(RoomType::Space);
        Some(Raw::new(&content)?)
    } else {
        None
    };

    let topic = request
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(ToString::to_string);

    let mut body = CreateRoomRequest::default();
    body.name = Some(name.to_string());
    body.topic = topic;
    body.visibility = match request.visibility {
        RoomVisibility::Public => Visibility::Public,
        RoomVisibility::Private => Visibility::Private,
    };
    // The preset sets the join rule and history visibility that go with the
    // chosen visibility; leaving it off would create a private room with
    // whatever the server's default join rule happens to be.
    body.preset = Some(match request.visibility {
        RoomVisibility::Public => RoomPreset::PublicChat,
        RoomVisibility::Private => RoomPreset::PrivateChat,
    });
    body.room_alias_name = alias.map(ToString::to_string);
    body.invite = invite;
    body.creation_content = creation_content;

    let room = client.create_room(body).await?;

    if let Some(parent) = request
        .parent
        .as_deref()
        .filter(|parent| !parent.is_empty())
    {
        link_to_space(client, parent, &room).await?;
    }

    Ok(room.room_id().to_string())
}

/// Lists `child` under `parent`, and lets the child confirm the edge.
///
/// Two writes, not one. The space's `m.space.child` is what `/hierarchy` and
/// most clients walk, and the child's `m.space.parent` is what makes the edge
/// *reciprocal* so [`crate::rooms`] trusts it. Writing only the child side
/// leaves the room out of the space everywhere a client reads the hierarchy;
/// writing only the parent side leaves the child's own parent list empty.
///
/// The routing server is the account's own homeserver, in both directions: the
/// child was just created there, so it is the one server that can always reach
/// it.
async fn link_to_space(client: &Client, parent: &str, child: &Room) -> anyhow::Result<()> {
    let parent = lookup(client, parent)
        .ok_or_else(|| anyhow::anyhow!("no such space to file the room under: {parent}"))?;

    let via: Vec<OwnedServerName> = client
        .user_id()
        .map(|user| vec![user.server_name().to_owned()])
        .unwrap_or_default();

    let child_id = child.room_id().to_owned();
    parent
        .send_state_event_for_key(&child_id, SpaceChildEventContent::new(via.clone()))
        .await?;

    let parent_id = parent.room_id().to_owned();
    let mut claim = SpaceParentEventContent::new(via);
    claim.canonical = true;
    child.send_state_event_for_key(&parent_id, claim).await?;

    Ok(())
}

/// Invites someone to a room the reader is already in.
///
/// The user id is validated here rather than trusted from the dialog: a
/// malformed invite is a refusal to report, not a request to send.
pub(super) async fn invite(client: &Client, room_id: &str, user_id: &str) -> anyhow::Result<()> {
    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("no such room to invite anyone to: {room_id}");
    };
    let user_id = user_id.trim();
    let user = UserId::parse(user_id)
        .map_err(|error| anyhow::anyhow!("`{user_id}` is not a user id: {error}"))?;

    room.invite_user_by_id(&user).await?;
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
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "not logged in, so there is no server to resolve {room_or_alias} on"
                )
            })?;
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

/// How many pages of a space hierarchy to follow before giving up.
///
/// The endpoint paginates, and a space can nest deep enough to answer with a
/// new token forever. Ten pages is far more than any space a reader opens by
/// hand and keeps a broken tree from hanging the fetch.
const MAX_HIERARCHY_PAGES: usize = 10;

/// Walks a space's hierarchy and returns the rooms the browser should show.
///
/// The endpoint answers in pages, so they are all followed here and the caller
/// gets one list: the browser draws a spinner until it arrives, and streaming
/// half a tree into a list a keypress may be walking is more machinery than the
/// wait justifies. The list is ordered depth-first, so a child sits directly
/// under its parent, and carries each room's resolved depth.
///
/// Rooms the reader is neither in nor able to join are dropped: the browser
/// exists to get somewhere, and a room reachable by neither is not a place.
/// Subspaces are kept regardless, because dropping one would detach the branch
/// below it. The requested space itself is left out; the browser names it in its
/// header, and its children are the top of the tree.
pub(super) async fn space_hierarchy(
    client: &Client,
    room_id: &str,
) -> anyhow::Result<Vec<SpaceRoom>> {
    let space_id = OwnedRoomId::try_from(room_id)
        .map_err(|error| anyhow::anyhow!("{room_id} is not a room id: {error}"))?;
    let root = space_id.to_string();

    let mut chunks = Vec::new();
    let mut from = None;
    for _ in 0..MAX_HIERARCHY_PAGES {
        let mut request = get_hierarchy::v1::Request::new(space_id.clone());
        request.from = from;
        let response = client.send(request).await?;
        chunks.extend(response.rooms);
        match response.next_batch {
            Some(token) => from = Some(token),
            None => break,
        }
    }

    // A chunk names its children in `children_state`, so a room's parent is
    // whichever chunk listed it. Built over every chunk, before filtering, so a
    // parent the reader cannot see does not orphan a child that is visible; the
    // child then reads as a root, which is honest -- reachable, but not through
    // anything on screen.
    let mut parent: HashMap<String, String> = HashMap::new();
    for chunk in &chunks {
        for child in &chunk.children_state {
            if let Ok(event) = child.deserialize() {
                parent
                    .entry(event.state_key.to_string())
                    .or_insert_with(|| chunk.summary.room_id.to_string());
            }
        }
    }

    let mut rooms = Vec::new();
    for chunk in &chunks {
        let summary = &chunk.summary;
        let id = summary.room_id.to_string();
        if id == *root {
            continue;
        }
        let joined = client.get_room(&summary.room_id).is_some();
        let joinable = matches!(
            summary.join_rule,
            JoinRuleSummary::Public
                | JoinRuleSummary::Restricted(_)
                | JoinRuleSummary::KnockRestricted(_)
        );
        let is_space = matches!(summary.room_type, Some(RoomType::Space));
        if !joined && !joinable && !is_space {
            continue;
        }
        rooms.push(SpaceRoom {
            name: summary
                .name
                .clone()
                .or_else(|| summary.canonical_alias.as_ref().map(ToString::to_string))
                .unwrap_or_else(|| id.clone()),
            topic: summary.topic.clone(),
            canonical_alias: summary.canonical_alias.as_ref().map(ToString::to_string),
            num_joined_members: i64::from(summary.num_joined_members).max(0) as u64,
            parent: parent.get(&id).cloned(),
            room_id: id,
            depth: 0,
            joined,
            is_space,
            join_rule: join_rule_name(&summary.join_rule).to_string(),
            world_readable: summary.world_readable,
        });
    }

    Ok(arrange_tree(rooms))
}

/// Describes a room the reader has not joined, for the space browser.
///
/// The endpoint is asked by id rather than alias: the browser already holds one
/// for every row, and an id needs no `via` servers to resolve. Message history is
/// deliberately not fetched -- the SDK offers none for a room the client has not
/// joined, and a preview that guessed at it would be worse than a metadata panel
/// that says what it is.
pub(super) async fn room_preview(client: &Client, room_id: &str) -> anyhow::Result<RoomPreview> {
    let id = <&RoomOrAliasId>::try_from(room_id)
        .map_err(|error| anyhow::anyhow!("{room_id} is not a room id: {error}"))?;
    let preview = client.get_room_preview(id, Vec::new()).await?;

    let canonical_alias = preview.canonical_alias.as_ref().map(ToString::to_string);
    let room_id = preview.room_id.to_string();
    Ok(RoomPreview {
        name: preview
            .name
            .clone()
            .or_else(|| canonical_alias.clone())
            .unwrap_or_else(|| room_id.clone()),
        topic: preview.topic.clone(),
        canonical_alias,
        num_joined_members: preview.num_joined_members,
        join_rule: preview
            .join_rule
            .as_ref()
            .map_or("unknown", join_rule_name)
            .to_string(),
        is_space: matches!(preview.room_type, Some(RoomType::Space)),
        world_readable: preview.is_world_readable.unwrap_or(false),
        room_id,
    })
}

/// The wire name for a join rule, as the browser prints it.
fn join_rule_name(rule: &JoinRuleSummary) -> &'static str {
    match rule {
        JoinRuleSummary::Public => "public",
        JoinRuleSummary::Invite => "invite",
        JoinRuleSummary::Knock => "knock",
        JoinRuleSummary::Restricted(_) => "restricted",
        JoinRuleSummary::KnockRestricted(_) => "knock restricted",
        JoinRuleSummary::Private => "private",
        // The enum is `non_exhaustive`: a rule this build does not know is
        // shown verbatim rather than treated as public.
        _ => "unknown",
    }
}

/// Orders a flat room list depth-first and writes each room's depth.
///
/// Sibling rooms sort by name so a subtree's order is stable between fetches;
/// a room whose parent is missing -- filtered out, or a cycle -- is treated as a
/// root, which keeps every room in the list exactly once.
fn arrange_tree(rooms: Vec<SpaceRoom>) -> Vec<SpaceRoom> {
    let present: HashSet<&str> = rooms.iter().map(|room| room.room_id.as_str()).collect();
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut roots: Vec<String> = Vec::new();
    for room in &rooms {
        match room.parent.as_deref() {
            Some(parent) if present.contains(parent) => {
                children
                    .entry(parent.to_string())
                    .or_default()
                    .push(room.room_id.clone());
            }
            _ => roots.push(room.room_id.clone()),
        }
    }

    let name_of = |id: &str| {
        rooms
            .iter()
            .find(|room| room.room_id == id)
            .map(|room| room.name.to_lowercase())
            .unwrap_or_default()
    };
    for siblings in children.values_mut() {
        siblings.sort_by_key(|id| name_of(id));
    }
    roots.sort_by_key(|id| name_of(id));

    let mut remaining: HashMap<String, SpaceRoom> = rooms
        .into_iter()
        .map(|room| (room.room_id.clone(), room))
        .collect();

    // A stack, not recursion: space trees are shallow in practice but there is
    // no depth the input cannot in principle reach, and a room list is the last
    // place to risk the stack.
    let mut ordered = Vec::with_capacity(remaining.len());
    let mut stack: Vec<(String, u8)> = roots.into_iter().rev().map(|id| (id, 0)).collect();
    while let Some((id, depth)) = stack.pop() {
        let Some(mut room) = remaining.remove(&id) else {
            continue;
        };
        room.depth = depth;
        // Reversed so the first sibling is popped, and drawn, first.
        for child in children.remove(&id).unwrap_or_default().into_iter().rev() {
            stack.push((child, depth.saturating_add(1)));
        }
        ordered.push(room);
    }

    // Anything left hung off a cycle and was never reached from a root. It has
    // to appear; showing it flat is better than dropping a room on a technicality.
    let mut orphaned: Vec<SpaceRoom> = remaining.into_values().collect();
    orphaned.sort_by_key(|room| room.name.to_lowercase());
    ordered.extend(orphaned);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(id: &str, name: &str, parent: Option<&str>) -> SpaceRoom {
        SpaceRoom {
            room_id: id.to_string(),
            name: name.to_string(),
            parent: parent.map(str::to_string),
            ..SpaceRoom::default()
        }
    }

    /// The walk is depth-first and sits each child directly under its parent,
    /// while siblings come out in name order so two fetches of the same space
    /// draw the same list.
    #[test]
    fn a_branch_is_ordered_depth_first_with_sorted_siblings() {
        let ordered = arrange_tree(vec![
            room("!b", "Bravo", None),
            room("!a", "Alpha", None),
            room("!a2", "Zulu", Some("!a")),
            room("!a1", "Mike", Some("!a")),
        ]);
        let ids: Vec<_> = ordered.iter().map(|room| room.room_id.as_str()).collect();
        assert_eq!(ids, ["!a", "!a1", "!a2", "!b"]);
        let depths: Vec<_> = ordered.iter().map(|room| room.depth).collect();
        assert_eq!(depths, [0, 1, 1, 0]);
    }

    /// A child whose parent was filtered out is not lost with it: it becomes a
    /// root of its own rather than vanishing from the browser.
    #[test]
    fn a_room_with_a_missing_parent_keeps_its_place_as_a_root() {
        let ordered = arrange_tree(vec![room("!a", "Alpha", Some("!gone"))]);
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].room_id, "!a");
        assert_eq!(ordered[0].depth, 0);
    }

    /// A parent cycle has no root to start from, so both rooms would be skipped
    /// by the walk. They are kept, one each, rather than dropped.
    #[test]
    fn a_cycle_still_yields_every_room_once() {
        let ordered = arrange_tree(vec![
            room("!a", "Alpha", Some("!b")),
            room("!b", "Bravo", Some("!a")),
        ]);
        let mut ids: Vec<_> = ordered.iter().map(|room| room.room_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["!a", "!b"]);
    }

    /// The wire names the browser prints: joining rules this build understands
    /// are spelled out, and an unknown one is not mistaken for public.
    #[test]
    fn join_rules_are_named_for_the_reader() {
        assert_eq!(join_rule_name(&JoinRuleSummary::Public), "public");
        assert_eq!(join_rule_name(&JoinRuleSummary::Invite), "invite");
        assert_eq!(join_rule_name(&JoinRuleSummary::Knock), "knock");
        assert_eq!(join_rule_name(&JoinRuleSummary::Private), "private");
    }
}
