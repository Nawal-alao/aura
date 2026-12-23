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
use matrix_sdk::ruma::{OwnedUserId, UserId};
use tokio_stream::StreamExt;

use crate::messages;

/// How many rooms the bar and the TUI ever see.
pub const MAX_ROOMS: usize = 60;

/// Longest preview kept in the status file, in characters.
///
/// The bar tooltip renders one line; a full message body would bloat the file
/// for no gain.
pub const PREVIEW_CHARS: usize = 120;

/// Longest room topic kept in the summary, in characters.
///
/// The info pane wraps, but the status file is polled by the bar; a topic that
/// runs to thousands of characters has no business in a per-sync publish.
pub const TOPIC_CHARS: usize = 280;

/// How many other members a room with no name is named after.
///
/// The same shape the SDK's own heroes list produces: one name reads as a
/// person, two as a pair, more as "one and N others". Bounded so a room with
/// four hundred members does not produce a sidebar row nobody can read.
const HERO_LIMIT: usize = 3;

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
    /// `m.room.topic`, when the room has one.
    pub topic: Option<String>,
    /// Whether the room is encrypted, for the info pane.
    pub encrypted: bool,
    /// Who may join, already reduced to a short label.
    pub join_rule: Option<String>,
    /// The room is an `m.space` container: a heading in the sidebar, not a
    /// place people talk.
    pub is_space: bool,
    /// The room is a synthetic parent row the reader has not joined.
    pub unjoined: bool,
    /// Parent spaces, best candidate first: the room's own verified
    /// [`m.space.parent`](https://spec.matrix.org/v1.8/client-server-api/#mspaceparent)
    /// edges first (see [`verified_parents`]), then a fallback filled from the
    /// spaces' `m.space.child` lists (see [`apply_child_edges`]).
    pub parents: Vec<String>,
    /// Parent ids declared by this room for which the reader is not a member,
    /// so the SDK cannot verify the other side of the relationship.
    pub unjoined_parents: Vec<String>,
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

    /// `m.room.name` wins; otherwise the other members, otherwise a readable
    /// placeholder rather than an internal room id.
    ///
    /// A room with no name and no heroes is normally a 1:1 with someone who has
    /// left, so a readable placeholder beats exposing an internal id.
    pub(crate) fn display_name(&self) -> String {
        if let Some(name) = self.name.as_ref().filter(|name| !name.trim().is_empty()) {
            return name.clone();
        }
        match self.heroes.len() {
            0 if self.is_space => "espace sans nom".to_string(),
            0 => "salon sans nom".to_string(),
            1 => self.heroes[0].clone(),
            2 => format!("{} and {}", self.heroes[0], self.heroes[1]),
            _ => format!("{} and {} others", self.heroes[0], self.heroes.len() - 1),
        }
    }

    /// Name used only to preserve the existing relevance-order tie-breaker
    /// before `MAX_ROOMS` is applied. Display placeholders must not change
    /// which rooms survive that cap.
    fn relevance_name(&self) -> String {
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

    fn to_summary(&self, node: Node, names: &HashMap<&str, String>) -> RoomSummary {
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
            topic: self
                .topic
                .as_deref()
                .map(|body| truncate(body, TOPIC_CHARS))
                .unwrap_or_default(),
            members: self.joined_members,
            encrypted: self.encrypted,
            join_rule: self.join_rule.clone().unwrap_or_default(),
            is_space: self.is_space,
            unjoined: self.unjoined,
            // Only parents that survived the cap have a name in `names`; a
            // parent the sidebar never drew is dropped here too, so the info
            // pane cannot name a space the room list does not show.
            spaces: self
                .parents
                .iter()
                .filter_map(|parent| names.get(parent.as_str()).cloned())
                .collect(),
            depth: node.depth,
            is_last: node.is_last,
            continuing_rails: node.continuing_rails,
            opens_block: node.opens_block,
        }
    }
}

/// Sorts, filters, caps and nests rooms into the published list.
///
/// Left rooms are dropped entirely: a room the user has left should not reappear
/// in the room list, and the SDK keeps it around for a while.
///
/// The cap starts with the existing relevance order (mentions, unread, recency).
/// A space needed by a selected child is retained as structural context; if
/// that would exceed the cap, the least-relevant unprotected room is displaced.
/// A room whose parent is unavailable is promoted to the root rather than left
/// dangling under a heading that is not there.
pub fn summarise(facts: Vec<RoomFacts>) -> Vec<RoomSummary> {
    let facts: Vec<RoomFacts> = facts.into_iter().filter(|facts| !facts.left).collect();
    let by_id: HashMap<&str, usize> = facts
        .iter()
        .enumerate()
        .map(|(index, fact)| (fact.room_id.as_str(), index))
        .collect();
    let mut candidates: Vec<usize> = facts
        .iter()
        .enumerate()
        .filter_map(|(index, fact)| (!fact.unjoined).then_some(index))
        .collect();
    candidates.sort_by(|left, right| {
        let a = &facts[*left];
        let b = &facts[*right];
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
                .then_with(|| a.relevance_name().cmp(&b.relevance_name()))
        })
    });

    let mut selected: Vec<usize> = Vec::with_capacity(MAX_ROOMS);
    let mut selected_ids = HashSet::with_capacity(MAX_ROOMS);
    let mut selected_candidates = HashSet::with_capacity(MAX_ROOMS);
    let mut required_parent_ids = HashSet::new();
    for candidate in candidates {
        let candidate_id = facts[candidate].room_id.clone();
        if selected_candidates.contains(&candidate_id) {
            continue;
        }

        let ancestors = parent_chain(candidate, &facts, &by_id);
        if selected_ids.contains(&candidate_id) {
            selected_candidates.insert(candidate_id);
            required_parent_ids.extend(ancestors.iter().map(|index| facts[*index].room_id.clone()));
            continue;
        }

        let ancestor_ids: HashSet<&str> = ancestors
            .iter()
            .map(|index| facts[*index].room_id.as_str())
            .collect();
        let mut missing: Vec<usize> = ancestors
            .iter()
            .copied()
            .filter(|index| !selected_ids.contains(&facts[*index].room_id))
            .collect();

        while !missing.is_empty() && selected.len() + missing.len() + 1 > MAX_ROOMS {
            let Some(evict) = selected.iter().rposition(|index| {
                let room_id = facts[*index].room_id.as_str();
                selected_candidates.contains(room_id)
                    && !required_parent_ids.contains(room_id)
                    && !ancestor_ids.contains(room_id)
            }) else {
                break;
            };
            let evicted_id = facts[selected.remove(evict)].room_id.clone();
            selected_ids.remove(&evicted_id);
            selected_candidates.remove(&evicted_id);

            required_parent_ids.clear();
            for room_id in &selected_candidates {
                if let Some(index) = by_id.get(room_id.as_str()) {
                    required_parent_ids.extend(
                        parent_chain(*index, &facts, &by_id)
                            .into_iter()
                            .map(|parent| facts[parent].room_id.clone()),
                    );
                }
            }
            selected.retain(|index| {
                selected_candidates.contains(&facts[*index].room_id)
                    || required_parent_ids.contains(&facts[*index].room_id)
            });
            selected_ids = selected
                .iter()
                .map(|index| facts[*index].room_id.clone())
                .collect();
            missing = ancestors
                .iter()
                .copied()
                .filter(|index| !selected_ids.contains(&facts[*index].room_id))
                .collect();
        }

        if selected.len() + missing.len() + 1 > MAX_ROOMS {
            continue;
        }
        for parent in missing.into_iter().rev() {
            selected_ids.insert(facts[parent].room_id.clone());
            selected.push(parent);
        }
        selected_ids.insert(candidate_id.clone());
        selected_candidates.insert(candidate_id);
        required_parent_ids.extend(ancestors.iter().map(|index| facts[*index].room_id.clone()));
        selected.push(candidate);
    }

    nest(
        &selected
            .into_iter()
            .map(|index| facts[index].clone())
            .collect::<Vec<_>>(),
    )
}

fn parent_chain(index: usize, facts: &[RoomFacts], by_id: &HashMap<&str, usize>) -> Vec<usize> {
    let mut chain = Vec::new();
    let mut visited = HashSet::from([facts[index].room_id.as_str()]);
    let mut current = index;
    while let Some(parent) = facts[current]
        .parents
        .iter()
        .find_map(|parent| by_id.get(parent.as_str()).copied())
    {
        let parent_fact = &facts[parent];
        if !parent_fact.is_space || !visited.insert(parent_fact.room_id.as_str()) {
            break;
        }
        chain.push(parent);
        current = parent;
    }
    chain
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

/// A row that opens nothing: the neutral shape everything else builds on.
impl Node {
    fn root(opens_block: bool) -> Self {
        Self {
            depth: 0,
            is_last: true,
            continuing_rails: 0,
            opens_block,
        }
    }
}

/// One row of the published tree, with everything the sidebar needs to draw it.
#[derive(Debug, Clone, Copy)]
struct Node {
    depth: u8,
    is_last: bool,
    /// Bit `i` set: the ancestor at level `i` still has rows after this one.
    continuing_rails: u8,
    opens_block: bool,
}

/// Reorders the capped list into sidebar tree order and stamps each depth.
///
/// Spaces are emitted before parentless rooms; roots and each child group are
/// alphabetic, with direct rooms before nested spaces. Parentless non-space
/// rooms retain the relevance order chosen before the cap.
fn nest(kept: &[RoomFacts]) -> Vec<RoomSummary> {
    let ids: HashSet<&str> = kept.iter().map(|facts| facts.room_id.as_str()).collect();

    let mut children: HashMap<&str, Vec<&RoomFacts>> = HashMap::new();
    for facts in kept {
        if let Some(parent) = parent_of(facts, &ids) {
            children.entry(parent).or_default().push(facts);
        }
    }
    for kids in children.values_mut() {
        kids.sort_by(|a, b| {
            a.is_space
                .cmp(&b.is_space)
                .then_with(|| compare_display_names(a, b))
        });
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut ordered: Vec<(&RoomFacts, Node)> = Vec::with_capacity(kept.len());
    let mut first_space_heading = true;
    let mut first_room_heading = true;

    let roots = |facts: &RoomFacts| parent_of(facts, &ids).is_none();
    let mut space_roots: Vec<&RoomFacts> = kept
        .iter()
        .filter(|facts| roots(facts) && facts.is_space)
        .collect();
    space_roots.sort_by(|a, b| compare_display_names(a, b));
    for facts in space_roots {
        let opens_block = std::mem::take(&mut first_space_heading);
        walk(
            facts,
            Node::root(opens_block),
            &children,
            &mut seen,
            &mut ordered,
        );
    }
    for facts in kept.iter().filter(|facts| roots(facts) && !facts.is_space) {
        let opens_block = std::mem::take(&mut first_room_heading);
        walk(
            facts,
            Node::root(opens_block),
            &children,
            &mut seen,
            &mut ordered,
        );
    }
    // Anything left has no root: only possible in a cycle (A claims B claims
    // A). Emitting it flat terminates instead of hanging the status publish,
    // and `seen` guarantees each room is emitted exactly once.
    for facts in kept {
        let opens_block = if facts.is_space {
            std::mem::take(&mut first_space_heading)
        } else {
            std::mem::take(&mut first_room_heading)
        };
        walk(
            facts,
            Node::root(opens_block),
            &children,
            &mut seen,
            &mut ordered,
        );
    }

    // Every kept room's display name, so a summary can name the spaces it is
    // filed under. Built once here because `display_name` picks between the
    // name, the heroes and the id, and the TUI must not repeat that choice.
    let names: HashMap<&str, String> = kept
        .iter()
        .map(|facts| (facts.room_id.as_str(), facts.display_name()))
        .collect();

    ordered
        .into_iter()
        .map(|(facts, node)| facts.to_summary(node, &names))
        .collect()
}

fn compare_display_names(a: &RoomFacts, b: &RoomFacts) -> std::cmp::Ordering {
    let a_name = a.display_name();
    let b_name = b.display_name();
    a_name
        .to_lowercase()
        .cmp(&b_name.to_lowercase())
        .then_with(|| a_name.cmp(&b_name))
        .then_with(|| a.room_id.cmp(&b.room_id))
}

/// Depth-first emit of one room and everything nested under it.
#[allow(clippy::too_many_arguments)]
fn walk<'a>(
    facts: &'a RoomFacts,
    node: Node,
    children: &HashMap<&'a str, Vec<&'a RoomFacts>>,
    seen: &mut HashSet<&'a str>,
    ordered: &mut Vec<(&'a RoomFacts, Node)>,
) {
    if !seen.insert(facts.room_id.as_str()) {
        return;
    }
    ordered.push((facts, node));
    let Some(kids) = children.get(facts.room_id.as_str()) else {
        return;
    };
    let last_index = kids.len().saturating_sub(1);
    for (index, kid) in kids.iter().enumerate() {
        walk(
            kid,
            Node {
                depth: node.depth.saturating_add(1),
                is_last: index == last_index,
                // The rail below me stays drawn unless I am the last child: a
                // deeper row then knows whether its own branch continues.
                continuing_rails: if index == last_index {
                    node.continuing_rails
                } else {
                    node.continuing_rails | (1 << node.depth.min(7))
                },
                // Only a root names a section. `..node` would carry the parent's
                // flag down, and every room in a space would get its own
                // heading.
                opens_block: false,
            },
            children,
            seen,
            ordered,
        );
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
        // The first-sync step and the cache flag are written straight onto the
        // published status by `set_step`/`set_cached`. Rebuilding from scratch
        // would reset both to their defaults: the step would read "connecting"
        // for a first sync already well past it, and a launch that did restore
        // rooms from the store would be reported as a cold first sync.
        step: previous.step,
        cached: previous.cached,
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

/// Clears the unread counters of one room and recomputes the totals.
///
/// The room the user is reading is read by definition: its messages are on
/// screen. The read receipt the sync loop sends is what makes the server and the
/// user's other clients agree, but the SDK keeps reporting the room unread until
/// that receipt comes back in a later response. Zeroing it here is what clears
/// the bar badge at once, and the next fact refresh carries the true count again
/// once the user looks elsewhere.
pub fn clear_room_counts(status: &mut Status, room_id: &str) {
    let Some(room) = status.rooms.iter_mut().find(|room| room.room_id == room_id) else {
        return;
    };
    room.counts = RoomCounts::default();
    room.notification_count = 0;
    status.recompute_totals();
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
/// The names an unnamed room is labelled with: its heroes, or its members.
///
/// The SDK's heroes are empty before a sync has loaded a room's members, and the
/// incremental publisher only re-reads a room when something marks it dirty -- so
/// an empty list read once stays empty for the whole session, and the sidebar
/// shows a raw `!id:server` nobody can act on. The joined members are always
/// present, so they are the fallback that makes the row say something.
///
/// The reader is excluded: naming a room after yourself is what `m.room.name`
/// already does for you, and "you and you" says nothing.
fn label_heroes(heroes: Vec<String>, members: &[OwnedUserId], own: &UserId) -> Vec<String> {
    if !heroes.is_empty() {
        return heroes;
    }
    members
        .iter()
        .filter(|member| *member != own)
        .take(HERO_LIMIT)
        .map(|member| member.to_string())
        .collect()
}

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
    let joined = room.joined_user_ids().await.unwrap_or_default();
    let joined_members = joined.len() as u64;

    // A room with no name and no heroes yet shows its raw id, which is what the
    // SDK does before a sync has loaded the members -- and the incremental
    // publisher then never re-reads it, so the id sticks for the whole session.
    // The joined members are always there: naming a room after the people in it
    // (minus the reader) is honest and is what every other client does.
    let heroes = label_heroes(heroes, &joined, room.own_user_id());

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

    let (parents, unjoined_parents) = verified_parents(room).await;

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
        topic: room.topic(),
        encrypted: room.encryption_state().is_encrypted(),
        join_rule: join_rule_label(room),
        is_space: room.is_space(),
        unjoined: false,
        parents,
        unjoined_parents,
    }
}

/// A short, human label for a room's join rule.
///
/// Resolved once here rather than in the TUI so the contract carries a plain
/// string: the pane has no access to `ruma`'s `JoinRule`, and re-deriving the
/// label per frame would duplicate this match in a layer that cannot test it.
/// `None` when the room publishes no join rule at all, which the pane renders
/// as an absent row rather than as "unknown".
fn join_rule_label(room: &Room) -> Option<String> {
    use matrix_sdk::ruma::events::room::join_rules::JoinRule;
    let label = match room.join_rule()? {
        JoinRule::Public => "public",
        JoinRule::Invite => "invite",
        JoinRule::Knock => "knock",
        JoinRule::Restricted(_) => "restricted",
        JoinRule::KnockRestricted(_) => "knock restricted",
        JoinRule::Private => "private",
        _ => "custom",
    };
    Some(label.to_string())
}

/// The spaces this room should sit under, separated by whether the SDK could
/// verify membership and the other side of the relationship.
///
/// An `Unverifiable` parent is retained as metadata-only. An `Illegitimate`
/// relationship is still rejected, so a stray event cannot silently refile a
/// room under a space its sender cannot control.
///
/// Verified relationships rank above power-backed ones, and each tier sorts by
/// room id: the SDK returns parents "in no particular order", and a sidebar
/// that reshuffles between publishes would throw the user's selection around.
/// (The spec's canonical-parent tie-break is not exposed by the SDK;
/// alphabetical is at least stable.)
async fn verified_parents(room: &Room) -> (Vec<String>, Vec<String>) {
    let stream = match room.parent_spaces().await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(
                %error,
                room_id = %room.room_id(),
                "could not read m.space.parent"
            );
            return (Vec::new(), Vec::new());
        }
    };
    tokio::pin!(stream);

    let mut verified = Vec::new();
    let mut power_backed = Vec::new();
    let mut unverified = Vec::new();
    while let Some(result) = stream.next().await {
        match result {
            Ok(ParentSpace::Reciprocal(parent)) => {
                verified.push(parent.room_id().to_string());
            }
            Ok(ParentSpace::WithPowerlevel(parent)) => {
                power_backed.push(parent.room_id().to_string());
            }
            Ok(ParentSpace::Unverifiable(parent)) => {
                unverified.push(parent.to_string());
            }
            Ok(ParentSpace::Illegitimate(_)) => {}
            Err(error) => {
                tracing::warn!(%error, room_id = %room.room_id(), "could not verify a parent space");
            }
        }
    }

    verified.sort();
    power_backed.sort();
    verified.extend(power_backed);
    unverified.sort();
    (verified, unverified)
}

/// Resolves an unjoined parent's display name through the homeserver summary.
///
/// A room id is not a useful fallback label here: if the server does not reveal
/// a name or canonical alias, the child stays in the root Rooms section.
pub async fn unjoined_parent_name(
    client: &Client,
    room_id: &str,
) -> anyhow::Result<Option<String>> {
    use matrix_sdk::ruma::RoomOrAliasId;

    let target = <&RoomOrAliasId>::try_from(room_id)
        .map_err(|error| anyhow::anyhow!("{room_id} is not a room id: {error}"))?;
    let summary = client.get_room_preview(target, Vec::new()).await?;
    Ok(summary
        .name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| summary.canonical_alias.as_ref().map(ToString::to_string))
        .filter(|name| !name.trim().is_empty()))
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

/// Adds a synthetic row only when an unjoined parent's server metadata exposed
/// a readable name. Otherwise the child remains in the Rooms section.
pub fn add_unjoined_parent_spaces(
    facts: &mut Vec<RoomFacts>,
    parent_names: &HashMap<String, Option<String>>,
) {
    let known: HashMap<String, bool> = facts
        .iter()
        .map(|fact| (fact.room_id.clone(), fact.is_space))
        .collect();
    let mut synthetic = HashMap::new();

    for child in facts.iter_mut().filter(|fact| !fact.unjoined) {
        for parent_id in &child.unjoined_parents {
            match known.get(parent_id) {
                Some(true) => {
                    if !child.parents.contains(parent_id) {
                        child.parents.push(parent_id.clone());
                    }
                    continue;
                }
                Some(false) => continue,
                None => {}
            }

            let Some(Some(name)) = parent_names.get(parent_id) else {
                continue;
            };
            if !child.parents.contains(parent_id) {
                child.parents.push(parent_id.clone());
            }
            synthetic
                .entry(parent_id.clone())
                .or_insert_with(|| RoomFacts {
                    room_id: parent_id.clone(),
                    name: Some(name.clone()),
                    heroes: Vec::new(),
                    left: false,
                    muted: false,
                    joined_members: 0,
                    unread_messages: 0,
                    unread_notifications: 0,
                    mentions: 0,
                    last_activity: 0,
                    preview: None,
                    topic: None,
                    encrypted: false,
                    join_rule: None,
                    is_space: true,
                    unjoined: true,
                    parents: Vec::new(),
                    unjoined_parents: Vec::new(),
                });
        }
    }

    facts.extend(synthetic.into_values());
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
        Activity, MAX_ROOMS, PREVIEW_CHARS, RoomFacts, add_unjoined_parent_spaces,
        apply_child_edges, build_status, clear_room_counts, label_heroes, nest, summarise,
        truncate,
    };
    use aura_core::{Phase, RoomCounts, RoomKind, RoomSummary, Status, SyncStep};
    use matrix_sdk::ruma::OwnedUserId;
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
            topic: None,
            encrypted: false,
            join_rule: None,
            is_space: false,
            unjoined: false,
            parents: Vec::new(),
            unjoined_parents: Vec::new(),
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
    fn a_child_summary_names_the_space_it_sits_under() {
        let mut space = as_space("!space:matrix.org");
        space.name = Some("Atelier".to_string());
        let child = in_space("!kid:matrix.org", &["!space:matrix.org"]);

        let rooms = summarise(vec![space, child]);
        let kid = rooms
            .iter()
            .find(|room| room.room_id == "!kid:matrix.org")
            .expect("the child survived");
        assert_eq!(
            kid.spaces,
            ["Atelier"],
            "the info pane names its parent, not the raw room id"
        );
    }

    #[test]
    fn a_parent_culled_by_the_cap_is_not_named() {
        // The room cap only left a child behind; its parent is not in the
        // published list, so the summary must not name a space the sidebar
        // never drew.
        let rooms = summarise(vec![in_space("!kid:matrix.org", &["!space:matrix.org"])]);
        assert!(rooms[0].spaces.is_empty());
    }

    /// A tree drawn without knowing which branch is the last has to indent every
    /// child identically, which reads as a list of bullets rather than as
    /// branches: `╰─` where the branch ends, `├─` where another one follows.
    #[test]
    fn the_tree_says_which_branch_is_the_last_one() {
        let kept = vec![
            as_space("!space:matrix.org"),
            in_space("!first:matrix.org", &["!space:matrix.org"]),
            in_space("!last:matrix.org", &["!space:matrix.org"]),
            facts("!orphan:matrix.org", 0),
        ];

        let ordered = nest(&kept);
        let last = |id: &str| {
            ordered
                .iter()
                .find(|room| room.room_id == id)
                .unwrap()
                .is_last
        };
        assert!(!last("!first:matrix.org"), "another sibling follows");
        assert!(last("!last:matrix.org"), "the branch ends here");
        // A root is the last of nothing, so it always ends its own (empty)
        // sibling set.
        assert!(last("!space:matrix.org"));
    }

    #[test]
    fn a_named_unjoined_parent_is_synthesized_and_kept_out_of_joined_rooms() {
        let parent_id = "!parent:matrix.org";
        let mut child = facts("!child:matrix.org", 0);
        child.unjoined_parents = vec![parent_id.to_string()];
        let mut facts = vec![child];
        add_unjoined_parent_spaces(
            &mut facts,
            &HashMap::from([(parent_id.to_string(), Some("Grand salon".to_string()))]),
        );

        assert_eq!(facts.len(), 2);
        let parent = facts
            .iter()
            .find(|fact| fact.room_id == parent_id)
            .expect("the accessible parent is included");
        assert!(parent.is_space);
        assert!(parent.unjoined, "the synthetic row is never a joined space");

        let rooms = summarise(facts);
        let parent = rooms
            .iter()
            .find(|room| room.room_id == parent_id)
            .expect("the parent survives as a visible row");
        let child = rooms
            .iter()
            .find(|room| room.room_id == "!child:matrix.org")
            .expect("the joined child remains visible");
        assert_eq!(parent.name, "Grand salon");
        assert!(parent.unjoined);
        assert_eq!(child.depth, 1, "the joined child sits beneath the parent");
        assert_eq!(child.spaces, ["Grand salon"]);
    }

    #[test]
    fn an_unreadable_parent_does_not_move_its_child_out_of_rooms() {
        let parent_id = "!private:matrix.org";
        let mut child = facts("!child:matrix.org", 0);
        child.unjoined_parents = vec![parent_id.to_string()];
        let mut facts = vec![child];
        add_unjoined_parent_spaces(&mut facts, &HashMap::from([(parent_id.to_string(), None)]));

        let rooms = summarise(facts);
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_id, "!child:matrix.org");
        assert_eq!(rooms[0].depth, 0);
    }

    #[test]
    fn a_joined_parent_remains_a_verified_space() {
        let parent_id = "!parent:matrix.org";
        let mut parent = as_space(parent_id);
        parent.name = Some("Joined".to_string());
        let mut child = facts("!child:matrix.org", 0);
        child.unjoined_parents = vec![parent_id.to_string()];
        let mut facts = vec![parent, child];
        add_unjoined_parent_spaces(&mut facts, &HashMap::new());

        assert_eq!(facts.len(), 2, "no synthetic duplicate is created");
        let rooms = summarise(facts);
        let parent = rooms.iter().find(|room| room.room_id == parent_id).unwrap();
        assert!(parent.is_space);
        assert!(!parent.unjoined);
    }

    #[test]
    fn a_parent_needed_by_a_child_is_reserved_within_the_room_cap() {
        let parent_id = "!parent:matrix.org";
        let mut child = facts("!child:matrix.org", MAX_ROOMS as u64);
        child.unjoined_parents = vec![parent_id.to_string()];
        let mut all = vec![child];
        all.extend(
            (0..MAX_ROOMS - 1)
                .map(|index| facts(&format!("!room{index}:matrix.org"), index as u64)),
        );
        add_unjoined_parent_spaces(
            &mut all,
            &HashMap::from([(parent_id.to_string(), Some("Grand salon".to_string()))]),
        );

        let rooms = summarise(all);
        assert_eq!(rooms.len(), MAX_ROOMS);
        let parent = rooms
            .iter()
            .find(|room| room.room_id == parent_id)
            .expect("the structural parent is reserved");
        assert!(parent.unjoined);
        let child = rooms
            .iter()
            .find(|room| room.room_id == "!child:matrix.org")
            .expect("the selected child remains in the list");
        assert_eq!(child.depth, 1);
    }

    /// The vertical rail of a tree. A nested row has to know whether an uncle
    /// appeared below its own branch, or it detaches from it the moment one
    /// does: the rail is what keeps `│` drawn through the level above.
    #[test]
    fn the_rail_survives_an_uncle_below_the_branch() {
        let kept = vec![
            as_space("!space:matrix.org"),
            in_space("!kid:matrix.org", &["!space:matrix.org"]),
            in_space("!grandkid:matrix.org", &["!kid:matrix.org"]),
            in_space("!uncle:matrix.org", &["!space:matrix.org"]),
        ];

        let ordered = nest(&kept);
        let rails = |id: &str| {
            ordered
                .iter()
                .find(|room| room.room_id == id)
                .unwrap()
                .continuing_rails
        };
        assert_eq!(
            rails("!grandkid:matrix.org"),
            1,
            "its parent has an uncle after it, so the rail keeps going"
        );
        assert_eq!(
            rails("!uncle:matrix.org"),
            0,
            "the last child of a set carries no rail either"
        );

        // Same tree, but the last room is a sibling of `!kid`: now `!grandkid`
        // sits under a branch that has something after it.
        let kept = vec![
            as_space("!space:matrix.org"),
            in_space("!kid:matrix.org", &["!space:matrix.org"]),
            in_space("!grandkid:matrix.org", &["!kid:matrix.org"]),
        ];
        let ordered = nest(&kept);
        assert_eq!(
            ordered[2].continuing_rails, 0,
            "the only branch is the last one, no rail"
        );

        let mut kid = in_space("!kid:matrix.org", &["!space:matrix.org"]);
        kid.name = Some("A kid".to_string());
        let mut kid2 = in_space("!kid2:matrix.org", &["!space:matrix.org"]);
        kid2.name = Some("B kid".to_string());
        let kept = vec![
            as_space("!space:matrix.org"),
            kid,
            in_space("!grandkid:matrix.org", &["!kid:matrix.org"]),
            kid2,
        ];
        let ordered = nest(&kept);
        let grandkid = ordered
            .iter()
            .find(|room| room.room_id == "!grandkid:matrix.org")
            .expect("the grandchild is in the tree");
        assert_eq!(
            grandkid.continuing_rails, 1,
            "its parent has a brother after it, so the rail keeps going"
        );
    }

    /// There is one section heading for all spaces and one for all root rooms.
    #[test]
    fn only_the_first_space_and_first_root_room_open_sections() {
        let kept = vec![
            as_space("!one:matrix.org"),
            in_space("!kid:matrix.org", &["!one:matrix.org"]),
            as_space("!two:matrix.org"),
            facts("!orphan:matrix.org", 0),
            facts("!orphan2:matrix.org", 0),
        ];

        let ordered = nest(&kept);
        let opens = |id: &str| {
            ordered
                .iter()
                .find(|room| room.room_id == id)
                .unwrap()
                .opens_block
        };
        assert!(opens("!one:matrix.org"), "a space is its own heading");
        assert!(!opens("!kid:matrix.org"), "a child is not a section");
        assert!(!opens("!two:matrix.org"), "spaces share one heading");
        assert!(opens("!orphan:matrix.org"), "the orphans' shared heading");
        assert!(
            !opens("!orphan2:matrix.org"),
            "only the first orphan opens it"
        );
    }

    #[test]
    fn children_sort_direct_rooms_before_subspaces_case_insensitively() {
        let mut space = as_space("!space:matrix.org");
        space.name = Some("Alpha".into());
        let mut zulu = in_space("!zulu:matrix.org", &["!space:matrix.org"]);
        zulu.name = Some("zulu".into());
        let mut beta = in_space("!beta:matrix.org", &["!space:matrix.org"]);
        beta.name = Some("Beta".into());
        let mut child_space = as_space("!child-space:matrix.org");
        child_space.name = Some("charlie".into());
        child_space.parents = vec!["!space:matrix.org".into()];
        let kept = vec![zulu, child_space, space, beta];

        let nested = tree(&kept);
        let ids: Vec<&str> = nested.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "!space:matrix.org",
                "!beta:matrix.org",
                "!zulu:matrix.org",
                "!child-space:matrix.org",
            ]
        );
    }

    #[test]
    fn root_spaces_sort_before_rooms_and_root_rooms_keep_relevance_order() {
        let mut zulu = as_space("!zulu:matrix.org");
        zulu.name = Some("Zulu".into());
        let mut alpha = as_space("!alpha:matrix.org");
        alpha.name = Some("alpha".into());
        let mut busy = facts("!busy:matrix.org", 900);
        busy.name = Some("Busy".into());
        let mut quiet = facts("!quiet:matrix.org", 100);
        quiet.name = Some("Quiet".into());
        let kept = vec![busy, zulu, quiet, alpha];

        let ordered = nest(&kept);
        let ids: Vec<&str> = ordered.iter().map(|room| room.room_id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "!alpha:matrix.org",
                "!zulu:matrix.org",
                "!busy:matrix.org",
                "!quiet:matrix.org",
            ]
        );
        assert!(ordered[0].opens_block);
        assert!(!ordered[1].opens_block);
        assert!(!ordered[2].is_space && ordered[2].opens_block);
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
    fn the_cap_reserves_a_space_needed_by_a_selected_child() {
        // The child's parent is less active than every filler, but it must stay
        // so the selected child is not shown as a root room.
        let mut space = as_space("!space:matrix.org");
        space.last_activity = 0;
        let mut child = in_space("!child:matrix.org", &["!space:matrix.org"]);
        child.last_activity = 999;

        let mut fillers = Vec::new();
        // The parent and child together displace the least-relevant filler.
        for index in 0..MAX_ROOMS - 1 {
            fillers.push(facts(&format!("!filler{index}:matrix.org"), 10_000));
        }
        fillers.push(child);
        fillers.push(space);

        let rooms = summarise(fillers);
        assert_eq!(rooms.len(), MAX_ROOMS);
        assert!(
            rooms.iter().any(|room| room.room_id == "!space:matrix.org"),
            "the selected child's parent is reserved within the cap"
        );
        let child = rooms
            .iter()
            .find(|room| room.room_id == "!child:matrix.org")
            .expect("the active child survived");
        assert_eq!(child.depth, 1, "it stays nested under its parent");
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
        assert_eq!(rooms[0].room_id, "!space:matrix.org");
        assert_eq!(rooms[2].room_id, "!other:matrix.org");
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
    fn unnamed_display_placeholders_do_not_change_which_rooms_survive_the_cap() {
        let mut all: Vec<RoomFacts> = (0..MAX_ROOMS + 10)
            .map(|index| {
                let mut room = facts(&format!("!room{index}:matrix.org"), 1);
                room.heroes.clear();
                room
            })
            .collect();
        all.reverse();

        let mut expected: Vec<String> = all.iter().map(|room| room.room_id.clone()).collect();
        expected.sort();
        expected.truncate(MAX_ROOMS);

        let rooms = summarise(all);
        let actual: Vec<String> = rooms.iter().map(|room| room.room_id.clone()).collect();
        assert_eq!(
            actual, expected,
            "the display label does not affect the pre-existing id tie-breaker"
        );
        assert!(
            rooms.iter().all(|room| room.name == "salon sans nom"),
            "the internal id remains hidden from the sidebar"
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

    /// An unnamed room with no heroes read as its raw `!id:server` -- the
    /// sidebar row a reader cannot act on. The joined members are always
    /// present, so they are the fallback.
    #[test]
    fn an_unnamed_room_falls_back_to_its_members() {
        let me: OwnedUserId = "@me:matrix.org".try_into().expect("a user id");
        let other: OwnedUserId = "@akiboualao:matrix.org".try_into().expect("a user id");
        let third: OwnedUserId = "@someone:matrix.org".try_into().expect("a user id");

        // A 1:1: the reader is left out, which is what a DM is named after.
        assert_eq!(
            label_heroes(Vec::new(), std::slice::from_ref(&other), &me),
            vec![other.to_string()],
        );

        // A room where the only other member is the reader names nothing.
        let empty: Vec<String> = label_heroes(Vec::new(), std::slice::from_ref(&me), &me);
        assert!(
            empty.is_empty(),
            "naming a room after yourself says nothing"
        );

        // Heroes win: the SDK's list is the more deliberate answer when it has
        // one, and replacing it would undo the members it already resolved.
        assert_eq!(
            label_heroes(vec!["Ana".into()], std::slice::from_ref(&other), &me),
            vec!["Ana".to_string()],
        );

        // Three are kept, the "and N others" shape already exists for heroes.
        let many = label_heroes(Vec::new(), &[other, third], &me);
        assert_eq!(many.len(), 2, "a pair is named in full");
    }

    #[test]
    fn names_a_room_from_its_name_then_heroes_then_placeholder() {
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
        assert_eq!(summarise(vec![two])[0].name, "salon sans nom");

        let mut space = as_space("!space:matrix.org");
        space.heroes.clear();
        assert_eq!(summarise(vec![space])[0].name, "espace sans nom");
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
    fn a_rebuild_keeps_the_first_sync_step_and_the_cache_flag() {
        // `set_step` and `set_cached` write straight onto the published status;
        // rebuilding it from the room facts must not reset them, or the first
        // sync screen reads "connecting" for its whole life and a launch that
        // restored rooms is announced as a cold start.
        let previous = Status {
            phase: Phase::Syncing,
            step: SyncStep::FetchingRooms,
            cached: true,
            ..Status::default()
        };

        let status = build_status(vec![facts("!a:matrix.org", 5)], &previous, 100, true);
        assert_eq!(status.step, SyncStep::FetchingRooms);
        assert!(status.cached);
        assert_eq!(status.phase, Phase::Syncing);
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
                ..Default::default()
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
    fn the_room_on_screen_is_not_counted_unread() {
        // The user is looking at `!reading`; its messages are on screen, so they
        // must not count in the bar badge even before the read receipt has been
        // echoed back by the server.
        let mut reading = facts("!reading:matrix.org", 10);
        reading.unread_messages = 4;
        reading.mentions = 1;

        let mut other = facts("!other:matrix.org", 5);
        other.unread_messages = 2;

        let mut status = build_status(vec![reading, other], &Status::default(), 100, true);
        assert_eq!(status.totals.unread, 6);
        assert_eq!(status.totals.mentions, 1);

        clear_room_counts(&mut status, "!reading:matrix.org");

        let reading = status
            .rooms
            .iter()
            .find(|room| room.room_id == "!reading:matrix.org")
            .expect("still in the list");
        assert_eq!(reading.counts.unread, 0, "the room on screen is read");
        assert_eq!(reading.counts.mentions, 0);
        assert_eq!(reading.notification_count, 0);
        assert_eq!(
            status.totals.unread, 2,
            "the totals follow the cleared room"
        );
        assert_eq!(status.totals.mentions, 0);

        // A room id that is not in the list is a no-op, not a panic.
        clear_room_counts(&mut status, "!absent:matrix.org");
        assert_eq!(status.totals.unread, 2);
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
