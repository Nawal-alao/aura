//! Turning the SDK's room view into the [`Status`] the TUI and the bar read.
//!
//! # Why this is not just a `map`
//!
//! Three decisions live here rather than in the sync loop, because each of them
//! is a product decision that is easy to get wrong and impossible to notice:
//!
//! * **Ordering.** Most-recent-first is what a chat client is for, but a mention
//!   two days old should still outrank a DM from four minutes ago.
//! * **Capping.** The status file is polled by a QML widget on every change.
//!   Publishing 400 rooms makes that file big and the badge unreadable.
//! * **Counts.** The server's `notification_count` is wrong for encrypted
//!   rooms, so the client-side computation wins where it disagrees.
//!
//! The SDK-facing extraction is kept in [`collect_facts`], which produces plain
//! [`RoomFacts`]. Everything below it is pure and unit-tested, because a
//! [`matrix_sdk::Room`] cannot be constructed without a homeserver.

use std::collections::{HashMap, HashSet};

use aura_core::{RoomCounts, RoomKind, RoomSummary, Status};
use matrix_sdk::Client;
use matrix_sdk::Room;
use matrix_sdk::deserialized_responses::SyncOrStrippedState;
use matrix_sdk::latest_events::LatestEventValue;
use matrix_sdk::notification_settings::RoomNotificationMode;
use matrix_sdk::room::ParentSpace;
use matrix_sdk::ruma::events::SyncStateEvent;
use matrix_sdk::ruma::events::space::child::SpaceChildEventContent;
use tokio_stream::StreamExt;

use crate::messages;

/// How many rooms the bar and the TUI ever see.
pub const MAX_ROOMS: usize = 60;

/// Longest preview kept in the status file, in characters.
///
/// The bar tooltip renders one line; a full message body would bloat the file
/// for no gain.
pub const PREVIEW_CHARS: usize = 120;

/// Everything the ordering and counting rules need, extracted from one room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomFacts {
    pub room_id: String,
    /// `m.room.name`, when the room has one.
    pub name: Option<String>,
    /// Display names of the other members, used to name a 1:1 conversation.
    pub heroes: Vec<String>,
    /// Left the account, or banned.
    pub left: bool,
    /// The user muted the room, which demotes it in the list.
    pub muted: bool,
    pub joined_members: u64,
    pub unread_messages: u64,
    pub unread_notifications: u64,
    pub mentions: u64,
    /// Unix seconds of the newest event we have seen.
    pub last_activity: u64,
    pub preview: Option<String>,
    /// The room is an `m.space` container: a heading in the sidebar, not a
    /// place people talk.
    pub is_space: bool,
    /// Parent spaces, best candidate first: the room's own verified
    /// [`m.space.parent`](https://spec.matrix.org/v1.8/client-server-api/#mspaceparent)
    /// edges first (see [`verified_parents`]), then a fallback filled from the
    /// spaces' `m.space.child` lists (see [`apply_child_edges`]).
    pub parents: Vec<String>,
}

impl RoomFacts {
    fn unread(&self) -> u64 {
        // `unread_messages` is the client-side count, which stays correct in
        // encrypted rooms; fall back to the server count if it is behind.
        self.unread_messages.max(self.unread_notifications)
    }

    fn kind(&self) -> RoomKind {
        if self.muted {
            RoomKind::LowPriority
        } else if self.joined_members <= 2 {
            RoomKind::Direct
        } else {
            RoomKind::Group
        }
    }

    /// `m.room.name` wins; otherwise the other members, otherwise the raw id.
    ///
    /// A room with no name and no heroes is normally a 1:1 with someone who has
    /// left, so falling back to the id beats an empty row the user cannot act on.
    fn display_name(&self) -> String {
        if let Some(name) = self.name.as_ref().filter(|name| !name.trim().is_empty()) {
            return name.clone();
        }
        match self.heroes.len() {
            0 => self.room_id.clone(),
            1 => self.heroes[0].clone(),
            2 => format!("{} and {}", self.heroes[0], self.heroes[1]),
            _ => format!("{} and {} others", self.heroes[0], self.heroes.len() - 1),
        }
    }

    fn to_summary(&self, depth: u8) -> RoomSummary {
        RoomSummary {
            room_id: self.room_id.clone(),
            name: self.display_name(),
            kind: self.kind(),
            counts: RoomCounts {
                unread: self.unread(),
                mentions: self.mentions,
                pending_echo: 0,
            },
            last_activity: self.last_activity,
            notification_count: self.unread_notifications,
            preview: self
                .preview
                .as_deref()
                .map(|body| truncate(body, PREVIEW_CHARS))
                .unwrap_or_default(),
            is_space: self.is_space,
            depth,
        }
    }
}

/// Sorts, filters, caps and nests rooms into the published list.
///
/// Left rooms are dropped entirely: a room the user has left should not reappear
/// in the room list, and the SDK keeps it around for a while.
///
/// The cap runs before the tree is built on purpose: which rooms make the list
/// is a relevance question (mentions, unread, recency) and must not change just
/// because a space happened to group them. Nesting then only arranges the
/// survivors, and a room whose parent was culled is promoted to top level
/// rather than left dangling under a heading that is not there.
pub fn summarise(facts: Vec<RoomFacts>) -> Vec<RoomSummary> {
    let mut kept: Vec<RoomFacts> = facts.into_iter().filter(|facts| !facts.left).collect();

    kept.sort_by(|a, b| {
        // Mute first, before mentions. A user who muted a room has already said
        // "don't interrupt me for this", and a loud muted room sitting above an
        // active DM makes the whole list untrustworthy. The room stays visible
        // and keeps its unread badge; it just stops competing for attention.
        demoted(&a.kind()).cmp(&demoted(&b.kind())).then_with(|| {
            b.mentions
                .cmp(&a.mentions)
                // A room with anything unread stays above the quiet ones even
                // if it has been quiet for a week.
                .then_with(|| b.unread().min(1).cmp(&a.unread().min(1)))
                .then_with(|| b.last_activity.cmp(&a.last_activity))
                .then_with(|| a.display_name().cmp(&b.display_name()))
        })
    });

    kept.truncate(MAX_ROOMS);
    nest(&kept)
}

/// The first verified parent of `facts` that survived the cap, if any.
///
/// A parent that was culled, never joined, or never verified leaves the room
/// parentless as far as the sidebar is concerned.
fn parent_of<'a>(facts: &'a RoomFacts, ids: &HashSet<&'a str>) -> Option<&'a str> {
    facts
        .parents
        .iter()
        .map(String::as_str)
        .find(|parent| ids.contains(parent))
}

/// Reorders the capped list into sidebar tree order and stamps each depth.
///
/// Each room sits directly under its first parent that survived the cap,
/// depth-first, so a space's children can never drift away from it in the
/// flat list. Parentless rooms -- and rooms whose parent was culled or never
/// joined -- keep the relevance order they already had.
fn nest(kept: &[RoomFacts]) -> Vec<RoomSummary> {
    let ids: HashSet<&str> = kept.iter().map(|facts| facts.room_id.as_str()).collect();

    // `kept` is already in relevance order, so the children of a space walk
    // in the same order the flat list would have shown them.
    let mut children: HashMap<&str, Vec<&RoomFacts>> = HashMap::new();
    for facts in kept {
        if let Some(parent) = parent_of(facts, &ids) {
            children.entry(parent).or_default().push(facts);
        }
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut ordered: Vec<(&RoomFacts, u8)> = Vec::with_capacity(kept.len());
    for facts in kept {
        if parent_of(facts, &ids).is_none() {
            walk(facts, 0, &children, &mut seen, &mut ordered);
        }
    }
    // Anything left has no root: only possible in a cycle (A claims B claims
    // A). Emitting it flat terminates instead of hanging the status publish,
    // and `seen` guarantees each room is emitted exactly once.
    for facts in kept {
        walk(facts, 0, &children, &mut seen, &mut ordered);
    }

    ordered
        .into_iter()
        .map(|(facts, depth)| facts.to_summary(depth))
        .collect()
}

/// Depth-first emit of one room and everything nested under it.
fn walk<'a>(
    facts: &'a RoomFacts,
    depth: u8,
    children: &HashMap<&'a str, Vec<&'a RoomFacts>>,
    seen: &mut HashSet<&'a str>,
    ordered: &mut Vec<(&'a RoomFacts, u8)>,
) {
    if !seen.insert(facts.room_id.as_str()) {
        return;
    }
    ordered.push((facts, depth));
    if let Some(kids) = children.get(facts.room_id.as_str()) {
        for kid in kids {
            walk(kid, depth.saturating_add(1), children, seen, ordered);
        }
    }
}

/// Whether a kind sorts after everything else.
fn demoted(kind: &RoomKind) -> bool {
    matches!(kind, RoomKind::LowPriority)
}

/// Builds the next status from freshly read room facts and the sync loop's
/// notion of whether it is still connected.
///
/// `connected` comes from the loop rather than being hard-coded `true`, because
/// the loop now survives a failed request and retries instead of dying: during a
/// backoff the publisher must be able to write an honest "offline" without a
/// separate disconnection path.
pub fn build_status(facts: Vec<RoomFacts>, previous: &Status, now: u64, connected: bool) -> Status {
    let mut status = Status {
        revision: previous.revision + 1,
        connected,
        client_attached: previous.client_attached,
        last_sync: now,
        rooms: summarise(facts),
        warnings: previous.warnings.clone(),
        // The account does not change under the loop's feet; keep the identity
        // that was published when the session was restored.
        user_id: previous.user_id.clone(),
        // The sync loop owns the phase (it knows whether the first sync landed,
        // whether the last one failed). `connected` is derived separately so the
        // bar badge can stay honest; the phase is free to say "syncing" while
        // `connected` is still false.
        phase: previous.phase,
        ..Status::default()
    };

    // A restored session only receives timelines for rooms the server has
    // something new to say about, so `latest_event` is empty for every quiet
    // room and its preview would go blank until somebody speaks. The last
    // published status already carries that knowledge: carry it forward for
    // rooms that are still in the list, while a fresh fact always wins.
    for room in &mut status.rooms {
        let Some(was) = previous
            .rooms
            .iter()
            .find(|old| old.room_id == room.room_id)
        else {
            continue;
        };
        if room.preview.is_empty() && !was.preview.is_empty() {
            room.preview.clone_from(&was.preview);
        }
        if room.last_activity == 0 {
            room.last_activity = was.last_activity;
        }
    }

    status.recompute_totals();
    status
}

/// Cuts `body` to `limit` characters on a char boundary.
pub fn truncate(body: &str, limit: usize) -> String {
    let mut out: String = body.chars().take(limit).collect();
    if body.chars().count() > limit {
        // An ellipsis is honest about the truncation; a hard cut looks like
        // data loss.
        out.push('…');
    }
    // One-line rendering: a newline in a preview would break the bar tooltip.
    out.replace(['\n', '\r'], " ")
}

/// Extracts the facts for one room from the SDK.
///
/// A [`matrix_sdk::Room`] cannot be built without a homeserver, which is why this
/// is the only part of the module that cannot be unit-tested directly; everything
/// downstream operates on the plain [`RoomFacts`] it returns.
///
/// `activity` supplies the last-activity stamp. The SDK does not put one on
/// [`matrix_sdk::Room`], and paginating every room on every start to find out
/// would be far more expensive than carrying the value across syncs.
pub async fn collect_facts(room: &Room, activity: &Activity) -> RoomFacts {
    let room_id = room.room_id().to_string();

    let heroes: Vec<String> = room
        .heroes()
        .await
        .iter()
        .filter_map(|hero| {
            // A hero with no display name is still worth naming by user id,
            // otherwise a 1:1 with someone who never set a name shows as empty.
            hero.display_name
                .clone()
                .or_else(|| Some(hero.user_id.to_string()))
        })
        .collect();

    // Member count decides `RoomKind::Direct`. Counting only the other members
    // matters: a 1:1 has two members including the user, and `Direct` is the
    // boundary case in [`RoomFacts::kind`].
    let joined_members = room
        .joined_user_ids()
        .await
        .map_or(0, |ids| ids.len() as u64);

    let remembered_activity = activity.get(&room_id);
    let latest = room.latest_event();
    let (preview, last_activity) = match &latest {
        LatestEventValue::Remote(timeline_event) => (
            messages::render_event(&room_id, timeline_event, room.own_user_id().as_str()).and_then(
                |rendered| match rendered {
                    // An edit as the newest event still says what the room is
                    // about, and it is more current than the text it replaced.
                    messages::Rendered::Row(message) if message.has_body() => Some(message.body),
                    messages::Rendered::Edit(edit) => Some(edit.body),
                    _ => None,
                },
            ),
            timeline_event
                .timestamp
                .map_or(0, |stamp| u64::from(stamp.get()) / 1000),
        ),
        // An invite or a local echo has no server timestamp worth trusting for
        // ordering, so the room keeps whatever activity it already had.
        _ => (None, remembered_activity),
    };

    RoomFacts {
        room_id,
        name: room.name(),
        heroes,
        left: false,
        muted: matches!(
            room.cached_user_defined_notification_mode(),
            Some(RoomNotificationMode::Mute)
        ),
        joined_members,
        unread_messages: room.num_unread_messages(),
        unread_notifications: room.num_unread_notifications(),
        mentions: room.num_unread_mentions(),
        // A room that has never synced has no activity. Keeping the remembered
        // value matters across restarts, where the latest event is empty until
        // the first sync completes.
        last_activity: last_activity.max(remembered_activity),
        preview,
        is_space: room.is_space(),
        parents: verified_parents(room).await,
    }
}

/// The spaces this room should sit under, best candidate first.
///
/// The SDK implements the spec's verification for us: a parent counts only
/// when it names this room as a child (`m.space.child`), or when the author of
/// the `m.space.parent` event had the power to write that child edge. A parent
/// that fails both checks is dropped -- a stray `m.space.parent` must not be
/// able to park someone else's room inside a space they control the look of.
///
/// Verified relationships rank above power-backed ones, and each tier sorts by
/// room id: the SDK returns parents "in no particular order", and a sidebar
/// that reshuffles between publishes would throw the user's selection around.
/// (The spec's canonical-parent tie-break is not exposed by the SDK;
/// alphabetical is at least stable.)
async fn verified_parents(room: &Room) -> Vec<String> {
    let stream = match room.parent_spaces().await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(
                %error,
                room_id = %room.room_id(),
                "could not read m.space.parent"
            );
            return Vec::new();
        }
    };
    tokio::pin!(stream);

    let mut verified = Vec::new();
    let mut power_backed = Vec::new();
    while let Some(result) = stream.next().await {
        match result {
            Ok(ParentSpace::Reciprocal(parent)) => {
                verified.push(parent.room_id().to_string());
            }
            Ok(ParentSpace::WithPowerlevel(parent)) => {
                power_backed.push(parent.room_id().to_string());
            }
            // Illegitimate: the parent does not list this room and the edge's
            // author could not have made it. Unverifiable: we are not in the
            // parent, so there is nothing to check against -- and a room we
            // are not in cannot appear in our sidebar anyway.
            Ok(ParentSpace::Illegitimate(_)) | Ok(ParentSpace::Unverifiable(_)) => {}
            Err(error) => {
                tracing::warn!(%error, room_id = %room.room_id(), "could not verify a parent space");
            }
        }
    }

    verified.sort();
    power_backed.sort();
    verified.extend(power_backed);
    verified
}

/// Every `m.space.child` edge in the account's rooms: child id -> space id.
///
/// [`verified_parents`] reads `m.space.parent`, the edge the *child* declares.
/// Plenty of accounts never write that event -- the space's own `m.space.child`
/// list is the only direction that exists (it is what `/hierarchy` serves), and
/// a sidebar built only from `m.space.parent` shows such an account a flat list
/// no matter how deeply its spaces nest.
///
/// When several spaces claim the same child the smallest space id wins: the
/// choice must not depend on iteration order, or the sidebar would reshuffle
/// between publishes.
pub async fn space_child_edges(client: &Client) -> HashMap<String, String> {
    let mut edges: HashMap<String, String> = HashMap::new();
    for room in client.rooms() {
        let space = room.room_id().to_string();
        let events = match room
            .get_state_events_static::<SpaceChildEventContent>()
            .await
        {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(%error, room_id = %room.room_id(), "could not read m.space.child");
                continue;
            }
        };
        for event in events {
            // A redacted edge is a withdrawn claim and must not nest anything;
            // a failed deserialization is somebody else's malformed state.
            let child = match event.deserialize() {
                Ok(SyncOrStrippedState::Sync(SyncStateEvent::Original(e))) => e.state_key,
                Ok(SyncOrStrippedState::Stripped(e)) => e.state_key,
                Ok(SyncOrStrippedState::Sync(SyncStateEvent::Redacted(_))) => continue,
                Err(_) => continue,
            };
            edges
                .entry(child.to_string())
                .and_modify(|current| {
                    if space.as_str() < current.as_str() {
                        *current = space.clone();
                    }
                })
                .or_insert_with(|| space.clone());
        }
    }
    edges
}

/// Appends the `m.space.child` fallback after each room's declared parents.
///
/// Order matters: [`verified_parents`] edges stay in front, so a reciprocal
/// relationship the room itself confirms always wins over a space's unilateral
/// listing. The fallback only helps when the declared parents are useless to
/// the sidebar (none declared, or none survived the cap), and [`parent_of`]
/// still drops edges pointing outside the published list.
pub fn apply_child_edges(facts: &mut [RoomFacts], edges: &HashMap<String, String>) {
    for facts in facts.iter_mut() {
        let Some(parent) = edges.get(&facts.room_id) else {
            continue;
        };
        if !facts.parents.iter().any(|declared| declared == parent) {
            facts.parents.push(parent.clone());
        }
    }
}

/// Tracks the last activity timestamp per room across syncs.
///
/// The SDK does not expose a "last message" timestamp on [`matrix_sdk::Room`],
/// and the server-side summary only carries counts. Rather than paginate every
/// room on every start, the value is accumulated from the sync timelines, which
/// carry `origin_server_ts` for free.
#[derive(Debug, Clone, Default)]
pub struct Activity {
    stamps: HashMap<String, u64>,
}

impl Activity {
    /// Records `stamp` as the newest known activity for `room_id`.
    pub fn observe(&mut self, room_id: &str, stamp: u64) {
        let entry = self.stamps.entry(room_id.to_string()).or_insert(0);
        *entry = (*entry).max(stamp);
    }

    pub fn get(&self, room_id: &str) -> u64 {
        self.stamps.get(room_id).copied().unwrap_or(0)
    }

    /// Forgets rooms that are no longer in the room list, so the map cannot grow
    /// without bound over a long-lived session.
    pub fn retain(&mut self, live: &std::collections::BTreeSet<String>) {
        self.stamps.retain(|room_id, _| live.contains(room_id));
    }

    /// How many rooms are being tracked.
    pub fn len(&self) -> usize {
        self.stamps.len()
    }

    /// Whether anything is tracked. Distinct from `len() == 0` only in intent:
    /// callers ask "is there anything to prune" rather than reaching for a number.
    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Activity, MAX_ROOMS, PREVIEW_CHARS, RoomFacts, apply_child_edges, build_status, nest,
        summarise, truncate,
    };
    use aura_core::{RoomCounts, RoomKind, RoomSummary, Status};
    use std::collections::HashMap;

    fn facts(room_id: &str, activity: u64) -> RoomFacts {
        RoomFacts {
            room_id: room_id.to_string(),
            name: None,
            heroes: vec!["Ana".to_string()],
            left: false,
            muted: false,
            joined_members: 2,
            unread_messages: 0,
            unread_notifications: 0,
            mentions: 0,
            last_activity: activity,
            preview: None,
            is_space: false,
            parents: Vec::new(),
        }
    }

    fn in_space(room_id: &str, parents: &[&str]) -> RoomFacts {
        let mut room = facts(room_id, 0);
        room.parents = parents.iter().map(|parent| parent.to_string()).collect();
        room
    }

    fn as_space(room_id: &str) -> RoomFacts {
        let mut room = facts(room_id, 0);
        room.is_space = true;
        room
    }

    /// What `nest` decided, as `(name, depth)` pairs: `facts()` names every
    /// room "Ana", so the ids carry the identity.
    fn tree(kept: &[RoomFacts]) -> Vec<(String, u8)> {
        nest(kept)
            .into_iter()
            .map(|room| (room.room_id, room.depth))
            .collect()
    }

    #[test]
    fn a_space_carries_its_children_and_grandchildren() {
        let kept = vec![
            as_space("!space:matrix.org"),
            in_space("!kid:matrix.org", &["!space:matrix.org"]),
            in_space("!grandkid:matrix.org", &["!kid:matrix.org"]),
            // Top level throughout: nothing claims it.
            facts("!loose:matrix.org", 0),
        ];

        assert_eq!(
            tree(&kept),
            [
                ("!space:matrix.org".to_string(), 0),
                ("!kid:matrix.org".to_string(), 1),
                ("!grandkid:matrix.org".to_string(), 2),
                ("!loose:matrix.org".to_string(), 0),
            ],
            "each room sits directly under its parent, roots in flat order"
        );
    }

    #[test]
    fn a_space_row_is_marked_as_one_on_the_wire() {
        let ordered = nest(&[as_space("!space:matrix.org")]);
        assert!(ordered[0].is_space, "the sidebar draws a folder from this");
        assert_eq!(ordered[0].depth, 0);
    }

    #[test]
    fn children_keep_the_flat_lists_order_under_their_space() {
        // Nesting is a re-arrangement, not a re-sort: whatever order the
        // relevance rules produced is the order the children appear in under
        // their space.
        let kept = vec![
            as_space("!space:matrix.org"),
            in_space("!first:matrix.org", &["!space:matrix.org"]),
            in_space("!second:matrix.org", &["!space:matrix.org"]),
        ];

        let nested = tree(&kept);
        let ids: Vec<&str> = nested.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "!space:matrix.org",
                "!first:matrix.org",
                "!second:matrix.org"
            ]
        );
    }

    #[test]
    fn a_room_whose_parent_missed_the_cap_stays_visible_at_top_level() {
        // The cap runs first: `!culled` is not in `kept`, so its child must
        // not dangle under a heading that never made the list.
        let kept = vec![in_space("!child:matrix.org", &["!culled:matrix.org"])];

        assert_eq!(
            tree(&kept),
            [("!child:matrix.org".to_string(), 0)],
            "promoted, not dropped and not stuck at a phantom depth"
        );
    }

    #[test]
    fn a_parent_cycle_emits_every_room_exactly_once() {
        // A claims B as its parent and B claims A: nothing is a root, and a
        // naive walk would spin forever inside the status publish.
        let kept = vec![
            in_space("!a:matrix.org", &["!b:matrix.org"]),
            in_space("!b:matrix.org", &["!a:matrix.org"]),
        ];

        let ordered = tree(&kept);
        assert_eq!(ordered.len(), 2, "both rooms survive, neither twice");
        assert_eq!(ordered[0], ("!a:matrix.org".to_string(), 0));
        assert_eq!(ordered[1], ("!b:matrix.org".to_string(), 1));
    }

    #[test]
    fn parentless_rooms_keep_the_relevance_order() {
        let kept = vec![
            facts("!busy:matrix.org", 900),
            facts("!quiet:matrix.org", 100),
            facts("!medium:matrix.org", 500),
        ];

        let nested = tree(&kept);
        let ids: Vec<&str> = nested.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "!busy:matrix.org",
                "!quiet:matrix.org",
                "!medium:matrix.org"
            ],
            "an account without spaces must render exactly as it did before"
        );
    }

    #[test]
    fn the_cap_decides_membership_and_nesting_only_arranges_the_survivors() {
        // Push the space below the cap with activity alone; its child, which
        // is active, must stay and fall back to top level.
        let mut space = as_space("!space:matrix.org");
        space.last_activity = 0;
        let mut child = in_space("!child:matrix.org", &["!space:matrix.org"]);
        child.last_activity = 999;

        let mut fillers = Vec::new();
        // One short of the cap: the cap then takes every filler plus the
        // active child, and drops only the space at the bottom.
        for index in 0..MAX_ROOMS - 1 {
            fillers.push(facts(&format!("!filler{index}:matrix.org"), 10_000));
        }
        fillers.push(child);
        fillers.push(space);

        let rooms = summarise(fillers);
        assert_eq!(rooms.len(), MAX_ROOMS);
        assert!(
            rooms.iter().all(|room| room.room_id != "!space:matrix.org"),
            "the space was culled by the cap"
        );
        let child = rooms
            .iter()
            .find(|room| room.room_id == "!child:matrix.org")
            .expect("the active child survived");
        assert_eq!(child.depth, 0, "and was promoted rather than orphaned");
    }

    #[test]
    fn a_spaces_own_child_list_nests_a_room_that_declares_nothing() {
        // The reverse edge: this account's spaces maintain m.space.child and
        // never write m.space.parent, which is exactly what the real store
        // held -- a flat list until the fallback existed.
        let mut all = vec![
            as_space("!space:matrix.org"),
            facts("!kid:matrix.org", 500),
            facts("!other:matrix.org", 400),
        ];
        let mut edges = HashMap::new();
        edges.insert(
            "!kid:matrix.org".to_string(),
            "!space:matrix.org".to_string(),
        );
        apply_child_edges(&mut all, &edges);

        assert_eq!(all[1].parents, ["!space:matrix.org"]);
        let rooms = summarise(all);
        let space = rooms
            .iter()
            .position(|room| room.room_id == "!space:matrix.org")
            .expect("the space is in the list");
        assert_eq!(
            rooms[space + 1].room_id,
            "!kid:matrix.org",
            "the child walks directly under its space"
        );
        assert_eq!(rooms[space + 1].depth, 1, "and one level down");
        assert_eq!(rooms[0].room_id, "!other:matrix.org");
    }

    #[test]
    fn a_declared_parent_ranks_in_front_of_a_space_that_also_claims_the_child() {
        // Both directions exist: the room's own verified parent wins, the
        // space's listing stays as the second choice.
        let mut all = vec![
            as_space("!space:matrix.org"),
            facts("!other:matrix.org", 600),
            in_space("!kid:matrix.org", &["!declared:matrix.org"]),
            facts("!declared:matrix.org", 800),
        ];
        let mut edges = HashMap::new();
        edges.insert(
            "!kid:matrix.org".to_string(),
            "!space:matrix.org".to_string(),
        );
        apply_child_edges(&mut all, &edges);

        let kid = all
            .iter()
            .find(|facts| facts.room_id == "!kid:matrix.org")
            .unwrap();
        assert_eq!(
            kid.parents,
            ["!declared:matrix.org", "!space:matrix.org"],
            "the reciprocal edge keeps the front of the queue"
        );

        let rooms = summarise(all);
        let kid = rooms
            .iter()
            .find(|room| room.room_id == "!kid:matrix.org")
            .unwrap();
        let declared = rooms
            .iter()
            .position(|room| room.room_id == "!declared:matrix.org")
            .unwrap();
        assert_eq!(kid.depth, 1, "nested under the declared parent");
        assert_eq!(
            rooms[declared + 1].room_id,
            "!kid:matrix.org",
            "and directly below it"
        );
    }

    #[test]
    fn an_edge_to_a_room_the_account_never_sees_still_nests_nothing() {
        // The fallback must not resurrect a parent the cap or the membership
        // list already rejected: `parent_of` filters, and this pins the
        // fallback down as a plain candidate, not a bypass.
        let mut all = vec![facts("!kid:matrix.org", 500)];
        let mut edges = HashMap::new();
        edges.insert(
            "!kid:matrix.org".to_string(),
            "!absent:matrix.org".to_string(),
        );
        apply_child_edges(&mut all, &edges);

        let rooms = summarise(all);
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].depth, 0, "no visible parent, no nesting");
    }

    #[test]
    fn sorts_mentions_first_then_unread_then_recency() {
        let mut quiet = facts("!quiet:matrix.org", 900);
        quiet.joined_members = 5;

        let mut recent = facts("!recent:matrix.org", 900);
        recent.unread_messages = 1;

        let mut old_mention = facts("!mention:matrix.org", 1);
        old_mention.mentions = 1;

        let rooms = summarise(vec![quiet, recent, old_mention]);
        let ids: Vec<&str> = rooms.iter().map(|room| room.room_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "!mention:matrix.org",
                "!recent:matrix.org",
                "!quiet:matrix.org"
            ],
            "a stale mention must outrank a fresh unread"
        );
    }

    #[test]
    fn caps_the_room_list() {
        let many: Vec<RoomFacts> = (0..MAX_ROOMS + 20)
            .map(|index| facts(&format!("!room{index}:matrix.org"), index as u64))
            .collect();
        let rooms = summarise(many);
        assert_eq!(rooms.len(), MAX_ROOMS);
        // The cap keeps the most recent, not an arbitrary prefix.
        assert!(
            rooms[0]
                .room_id
                .contains(&format!("room{}", MAX_ROOMS + 19))
        );
    }

    #[test]
    fn drops_left_rooms() {
        let mut left = facts("!gone:matrix.org", 10);
        left.left = true;
        let rooms = summarise(vec![left, facts("!here:matrix.org", 5)]);
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_id, "!here:matrix.org");
    }

    #[test]
    fn client_side_count_wins_for_encrypted_rooms() {
        // The server does not know what a highlight means inside an encrypted
        // room, so it undercounts. Taking the max keeps the badge honest.
        let mut room = facts("!a:matrix.org", 1);
        room.unread_messages = 7;
        room.unread_notifications = 2;
        let rooms = summarise(vec![room]);
        assert_eq!(rooms[0].counts.unread, 7);
        // The raw server number is still published for anything that needs it.
        assert_eq!(rooms[0].notification_count, 2);
    }

    #[test]
    fn names_a_room_from_its_name_then_heroes_then_id() {
        let mut named = facts("!a:matrix.org", 1);
        named.name = Some("  ".to_string());
        assert_eq!(summarise(vec![named.clone()])[0].name, "Ana");

        named.name = Some("Le Bureau".to_string());
        assert_eq!(summarise(vec![named.clone()])[0].name, "Le Bureau");

        let mut two = facts("!b:matrix.org", 1);
        two.heroes = vec!["Ana".into(), "Bo".into()];
        assert_eq!(summarise(vec![two.clone()])[0].name, "Ana and Bo");

        two.heroes = vec!["Ana".into(), "Bo".into(), "Cy".into(), "Di".into()];
        assert_eq!(summarise(vec![two.clone()])[0].name, "Ana and 3 others");

        two.heroes.clear();
        assert_eq!(summarise(vec![two])[0].name, "!b:matrix.org");
    }

    #[test]
    fn classifies_rooms_by_size_and_mute() {
        let mut direct = facts("!a:matrix.org", 1);
        assert_eq!(summarise(vec![direct.clone()])[0].kind, RoomKind::Direct);

        direct.joined_members = 3;
        assert_eq!(summarise(vec![direct.clone()])[0].kind, RoomKind::Group);

        direct.muted = true;
        assert_eq!(
            summarise(vec![direct])[0].kind,
            RoomKind::LowPriority,
            "muting must demote the room below everything else"
        );
    }

    #[test]
    fn muted_rooms_sink_but_stay_visible() {
        let mut loud = facts("!loud:matrix.org", 1);
        loud.unread_messages = 3;
        loud.joined_members = 5;

        // A quiet muted room sinks on recency alone, which proves nothing.
        let mut quiet = facts("!quiet:matrix.org", 100);
        quiet.muted = true;
        quiet.joined_members = 5;

        let rooms = summarise(vec![quiet, loud]);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[1].room_id, "!quiet:matrix.org");
    }

    #[test]
    fn muting_beats_a_mention() {
        // Otherwise a muted room that mentions you pins itself to the top of the
        // list, which is exactly what the user muted it to avoid.
        let mut muted = facts("!muted:matrix.org", 10);
        muted.muted = true;
        muted.mentions = 7;
        muted.unread_messages = 9;
        muted.joined_members = 5;

        let mut active = facts("!active:matrix.org", 20);
        active.unread_messages = 1;
        active.joined_members = 2;

        let rooms = summarise(vec![muted, active]);
        assert_eq!(rooms[0].room_id, "!active:matrix.org");
        assert_eq!(rooms[1].room_id, "!muted:matrix.org");

        // Sinking is not hiding: the unread state has to survive so the room is
        // still actionable when the user goes looking for it.
        assert_eq!(rooms[1].counts.mentions, 7);
        assert_eq!(rooms[1].counts.unread, 9);
    }

    #[test]
    fn previews_are_truncated_and_flattened() {
        let long = "x".repeat(PREVIEW_CHARS + 50);
        let cut = truncate(&long, PREVIEW_CHARS);
        assert!(
            cut.chars().count() <= PREVIEW_CHARS + 1,
            "ellipsis only adds one"
        );
        assert!(cut.ends_with('…'));

        let exact = "y".repeat(PREVIEW_CHARS);
        assert_eq!(
            truncate(&exact, PREVIEW_CHARS),
            exact,
            "no ellipsis at the limit"
        );

        assert_eq!(truncate("a\nb\r\nc", 10), "a b  c");
        // Never split a multi-byte character.
        let emoji = "🎉".repeat(10);
        let cut = truncate(&emoji, 3);
        assert!(cut.chars().all(|c| c == '🎉' || c == '…'));
    }

    #[test]
    fn status_bumps_its_revision_and_keeps_the_client_flag() {
        let previous = Status {
            revision: 7,
            client_attached: true,
            warnings: vec!["keys not uploaded".into()],
            ..Status::default()
        };

        let mut loud = facts("!a:matrix.org", 5);
        loud.unread_messages = 4;
        loud.mentions = 2;

        let status = build_status(vec![loud], &previous, 1_700_000_000, true);
        assert_eq!(status.revision, 8, "readers use this to detect staleness");
        assert!(status.connected);
        assert!(status.client_attached, "must survive a status rebuild");
        assert_eq!(status.totals.unread, 4);
        assert_eq!(status.badge_count(), 4);
        assert_eq!(status.last_sync, 1_700_000_000);
        assert_eq!(status.warnings, previous.warnings);
    }

    #[test]
    fn a_quiet_room_keeps_the_preview_it_was_last_seen_with() {
        // A restored session only receives timelines for rooms the server has
        // something new to say about: without carrying the last published
        // previews forward, every quiet room went blank until someone spoke.
        let previous = Status {
            revision: 3,
            rooms: vec![RoomSummary {
                room_id: "!quiet:matrix.org".into(),
                name: "Quiet".into(),
                kind: RoomKind::Direct,
                counts: RoomCounts::default(),
                last_activity: 1_600_000_000,
                notification_count: 0,
                preview: "the last thing said".into(),
                is_space: false,
                depth: 0,
            }],
            ..Status::default()
        };

        let mut loud = facts("!loud:matrix.org", 42);
        loud.preview = Some("fresh from sync".into());

        let status = build_status(
            vec![facts("!quiet:matrix.org", 0), loud],
            &previous,
            1_700_000_000,
            true,
        );

        let kept = status
            .rooms
            .iter()
            .find(|room| room.room_id == "!quiet:matrix.org")
            .expect("the quiet room is still joined");
        assert_eq!(kept.preview, "the last thing said");
        assert_eq!(
            kept.last_activity, 1_600_000_000,
            "ordering across restarts"
        );

        let fresh = status
            .rooms
            .iter()
            .find(|room| room.room_id == "!loud:matrix.org")
            .expect("the active room is in the list");
        assert_eq!(fresh.preview, "fresh from sync", "a live fact wins");
        assert_eq!(fresh.last_activity, 42);
    }

    #[test]
    fn activity_keeps_the_newest_stamp_and_forgets_dead_rooms() {
        let mut activity = Activity::default();
        assert_eq!(activity.len(), 0);

        activity.observe("!a:matrix.org", 100);
        activity.observe("!a:matrix.org", 50);
        assert_eq!(
            activity.get("!a:matrix.org"),
            100,
            "out-of-order must not regress"
        );

        activity.observe("!gone:matrix.org", 10);
        assert_eq!(activity.len(), 2);

        let live = std::collections::BTreeSet::from(["!a:matrix.org".to_string()]);
        activity.retain(&live);
        assert_eq!(activity.len(), 1);
        assert_eq!(activity.get("!gone:matrix.org"), 0);
    }

    #[test]
    fn ordering_is_deterministic_for_equal_rooms() {
        // Two rooms with identical counters must not swap places between
        // syncs, or the TUI selection jumps while the user is reading.
        let mut a = facts("!a:matrix.org", 10);
        a.name = Some("Zoe".into());
        let mut b = facts("!b:matrix.org", 10);
        b.name = Some("Ana".into());

        let first = summarise(vec![a.clone(), b.clone()]);
        let second = summarise(vec![b, a]);
        assert_eq!(first[0].room_id, second[0].room_id);
        assert_eq!(first[0].name, "Ana");
    }
}
