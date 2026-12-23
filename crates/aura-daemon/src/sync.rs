//! The background `/sync` loop and the status publication it drives.
//!
//! # Why publication is separate from syncing
//!
//! `/sync` returns every few seconds even when nothing changed, and a busy
//! account can return every few hundred milliseconds. Writing `status.json` on
//! every response would make the QML bar widget re-read and re-render constantly
//! for no visible change, so the sync loop only *signals* that something moved
//! and a separate task does the rebuilding.
//!
//! Rebuilding is genuinely expensive: every room needs its members and heroes read
//! out of the state store. Doing that per sync response would turn a passive
//! account into constant database traffic.
//!
//! # Timing comes from the timeline, not from a side channel
//!
//! [`SyncResponse`] carries already-decrypted [`TimelineEvent`]s, so this loop
//! never has to reach into the event cache to know what arrived. Ordering and
//! previews both come from the same pass, which is why they cannot disagree.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::messages;
use crate::rooms::{self, Activity, RoomFacts};
use crate::session::write_status;
use aura_core::{Event, Phase, Status, SyncStep};
use matrix_sdk::Client;
use matrix_sdk::LoopCtrl;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::sync::SyncResponse;
use tokio::sync::{Notify, broadcast};

/// Number of events buffered for the TUI before old ones are dropped.
///
/// The TUI is a viewer, not a log: if it cannot keep up, showing recent messages
/// matters more than showing all of them. A bounded channel also means one stuck
/// client cannot make the daemon grow without limit. The TUI starts from a full
/// room list snapshot anyway, so dropped messages are recoverable.
const EVENT_BUFFER: usize = 512;

/// Which room a visible client currently has on screen.
///
/// Owned by [`Shared`] rather than the socket server so the sync loop can act on
/// it: the room a user is looking at is read by definition, and the loop is the
/// only place that sees a new message arrive while that room stays focused.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Focus {
    /// The room on screen, if any.
    pub room_id: Option<String>,
    /// Whether a client is actually visible. A preview window reports itself
    /// invisible, because reading a room in one must not mark it read.
    pub visible: bool,
}

impl Focus {
    /// The room to treat as read: only a visible client reads.
    fn read_target(&self) -> Option<&str> {
        if self.visible {
            self.room_id.as_deref()
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
struct ParentNameCache {
    generation: u64,
    names: HashMap<String, Option<String>>,
    pending: HashSet<String>,
    queued: Vec<String>,
}

/// State shared by the sync loop and the status publisher.
#[derive(Debug, Default)]
pub struct Shared {
    /// Which room a visible client has on screen, and whether it is visible.
    ///
    /// The publisher zeroes this room's unread counters, so a message the user
    /// is looking at never counts in the bar badge, and the sync loop sends a
    /// read receipt so the server and every other client agree.
    focus: Mutex<Focus>,
    /// The `(room, event)` of the last read receipt the sync loop sent for the
    /// focused room.
    ///
    /// The SDK reports a room unread until the receipt it just sent comes back
    /// in a later response, so without this the loop would re-send the receipt
    /// on every sync response until the count finally dropped.
    marked_read: Mutex<Option<(String, String)>>,
    /// Activity stamps, so ordering survives a daemon restart.
    activity: Mutex<Activity>,
    /// The last published status, so revisions advance monotonically and an
    /// unchanged account is not rewritten.
    published: Mutex<Status>,
    /// Whether the sync loop is currently talking to the homeserver.
    ///
    /// Defaults to disconnected, matching the status published before the first
    /// request; the loop flips it on after a response and off when a sync stops,
    /// so a retry backoff never masquerades as a live connection.
    connected: std::sync::atomic::AtomicBool,
    /// Whether any TUI is currently attached and visible (focused).
    ///
    /// Updated by the socket server when a client reports its focus visibility.
    /// When false, the daemon should push notifications (e.g., to the bar widget).
    client_attached: std::sync::atomic::AtomicBool,
    /// Wakes the publisher when the sync loop observed a change.
    dirty: Notify,
    /// Per-room facts, refreshed incrementally.
    ///
    /// Rebuilding every room from the SDK on every `/sync` is what made a busy
    /// account burn a core: `latest_event`, `parent_spaces` and the state reads
    /// they drive all hit the store, and a firehose returns a response every
    /// second. Caching them means a publish only re-reads the rooms the response
    /// actually named.
    facts: Mutex<HashMap<String, RoomFacts>>,
    /// Rooms a sync response named and the publisher has not refreshed yet.
    dirty_rooms: Mutex<HashSet<String>>,
    /// `m.space.child` edges, recomputed only when a space's state changed.
    ///
    /// Reading every room's space-child list is the other O(rooms) scan in the
    /// publish path; state changes are rare, so the result is worth keeping.
    edges: Mutex<HashMap<String, String>>,
    /// Names requested from the homeserver for declared, unjoined parents.
    ///
    /// `None` is cached too: private or nameless spaces must not trigger a
    /// request on every sync response.
    parent_names: Mutex<ParentNameCache>,
    /// Set when the cached [`Shared::edges`] may be stale.
    edges_dirty: AtomicBool,
    /// Set when the next publish must re-read every room (a login, a resync).
    full_refresh: AtomicBool,
    /// Set once when the homeserver says the access token is dead.
    ///
    /// A rejected token is not a network outage: retrying it at the outage
    /// cadence forever is pointless, so the loop backs off hard and tells the
    /// TUI once that the session has to be re-established.
    token_dead: AtomicBool,
    /// Set when the first sync response has been processed, so the step
    /// advances from FetchingRooms to Done.
    first_sync_done: AtomicBool,
}

impl Shared {
    /// Records activity for a room, returning whether the stamp moved.
    ///
    /// A poisoned lock is recovered rather than propagated: this is a cache of
    /// timestamps, and a panic in an unrelated task must not stop syncing.
    pub fn observe(&self, room_id: &str, stamp: u64) -> bool {
        let mut activity = self.activity();
        let before = activity.get(room_id);
        activity.observe(room_id, stamp);
        before != activity.get(room_id)
    }

    /// Drops activity for rooms that are gone, so the map cannot grow without
    /// bound over a long-lived session.
    pub fn forget_missing(&self, live: &BTreeSet<String>) {
        self.activity().retain(live);
    }

    pub fn activity(&self) -> MutexGuard<'_, Activity> {
        self.activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The last published status.
    ///
    /// The socket server hands this straight to a newly attached client. It is a
    /// clone rather than a reference because the server has no business holding
    /// the publisher's lock while a client write stalls.
    pub fn published_status(&self) -> Status {
        self.published().clone()
    }

    /// Whether the sync loop is currently connected to the homeserver.
    pub fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_connected(&self, connected: bool) {
        self.connected
            .store(connected, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a TUI is currently attached and visible.
    pub fn is_client_attached(&self) -> bool {
        self.client_attached
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets whether a TUI is attached and visible.
    ///
    /// Call when a client reports focus visibility, or when the last client
    /// disconnects. The caller is responsible for marking the status dirty
    /// when the value actually changes, to avoid double-waking the publisher.
    pub fn set_client_attached(&self, attached: bool) {
        self.client_attached
            .store(attached, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sets the fine-grained first-sync step and broadcasts the update.
    ///
    /// Only called by the daemon when it reaches a real milestone in the
    /// startup sequence. Each step corresponds to a moment the daemon
    /// genuinely passes through; nothing is invented to fill gaps.
    pub fn set_step(&self, step: SyncStep) {
        let mut status = self.published();
        status.step = step;
        // Also update the phase to match: while stepping through the first
        // sync we are in Phase::Syncing; once Done we become Live.
        status.phase = match step {
            SyncStep::Connecting => Phase::Connecting,
            SyncStep::PreparingEncryption | SyncStep::LoadingKeys | SyncStep::FetchingRooms => {
                Phase::Syncing
            }
            SyncStep::Done => Phase::Live,
        };
        // Mark dirty so the publisher wakes and broadcasts the new status.
        self.mark_dirty();
    }

    /// Sets whether the local store had rooms at startup (a cache).
    ///
    /// This is called once at the start of the sync loop, based on whether
    /// `client.rooms()` is already populated. A cached launch shows the rooms
    /// immediately with a small indicator; a first sync without cache shows
    /// the dedicated welcome screen.
    pub fn set_cached(&self, cached: bool) {
        let mut status = self.published();
        status.cached = cached;
        self.mark_dirty();
    }

    /// A snapshot of which room a visible client has on screen.
    ///
    /// Cloned rather than held: the socket server reads this to fill
    /// `active_room` and must not keep the publisher's lock while a client
    /// write stalls.
    pub fn focus(&self) -> Focus {
        self.focus
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Records the focused room and whether a client is visible.
    ///
    /// Returns whether anything moved, so the caller wakes the publisher only on
    /// a real change: a TUI re-announcing the focus it already holds would
    /// otherwise rewrite `status.json` several times a second.
    pub fn set_focus(&self, room_id: Option<String>, visible: bool) -> bool {
        let mut focus = self
            .focus
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let changed = focus.room_id != room_id || focus.visible != visible;
        focus.room_id = room_id;
        focus.visible = visible;
        changed
    }

    /// The room a visible client is reading, if any.
    pub fn focus_read_target(&self) -> Option<String> {
        self.focus().read_target().map(str::to_string)
    }

    /// Reserves the right to send a read receipt for `event_id` in `room_id`.
    ///
    /// Returns true exactly once per `(room, event)`. The focused room keeps
    /// being reported unread by the SDK until the receipt it just sent is echoed
    /// back, so this is what stops the sync loop from re-sending that receipt on
    /// every response in the meantime.
    pub fn claim_read_receipt(&self, room_id: &str, event_id: &str) -> bool {
        let mut marked = self
            .marked_read
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if marked
            .as_ref()
            .is_some_and(|(room, event)| room == room_id && event == event_id)
        {
            return false;
        }
        *marked = Some((room_id.to_string(), event_id.to_string()));
        true
    }

    /// Overrides the phase the next publication will carry.
    ///
    /// The phase lives in the last published [`Status`] (one mutex, shared with
    /// the publisher); writing it here and marking the status dirty lets the
    /// loop set "syncing"/"live"/"error" without a second piece of state to
    /// drift apart from what `status.json` actually says.
    fn set_phase(&self, phase: Phase) {
        self.published().phase = phase;
    }

    /// Marks the last sync as failed and records why, for the header and for
    /// `aura status`.
    fn record_error(&self, reason: String) {
        let mut status = self.published();
        status.phase = Phase::Error;
        status.warnings = vec![reason];
    }

    fn phase(&self) -> Phase {
        self.published().phase
    }

    fn published(&self) -> MutexGuard<'_, Status> {
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Seeds the in-memory status from the status file.
    ///
    /// Called at startup so the first sync publish carries forward previews
    /// and activity from the previous run rather than starting from scratch.
    pub fn seed_from_file(&self, path: &std::path::Path) {
        let file_status = std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Status>(&raw).ok());
        if let Some(status) = file_status {
            *self.published.lock().unwrap() = status;
        }
    }

    /// Signals that the published status is stale.
    pub fn mark_dirty(&self) {
        self.dirty.notify_one();
    }

    /// Waits until the status is stale.
    ///
    /// A notification sent before this call is not missed: `Notify` stores one
    /// permit, so a change arriving while the publisher is rebuilding still wakes
    /// it for another pass instead of being dropped.
    pub async fn wait_dirty(&self) {
        self.dirty.notified().await;
    }

    /// Marks rooms whose facts the next publish must re-read.
    ///
    /// A create-or-insert under one lock: several rooms land per response, and
    /// taking the lock once keeps the sync loop out of the publisher's way.
    pub fn touch_rooms(&self, ids: impl IntoIterator<Item = String>) {
        let mut dirty = self
            .dirty_rooms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids {
            dirty.insert(id);
        }
    }

    /// Marks one room's facts stale, so the next publish re-reads it.
    ///
    /// Needed when a room appears without a sync response naming it: a room the
    /// account has just joined is not in any timeline event, so nothing else
    /// would mark it and the sidebar would keep publishing a list without the
    /// room the reader just asked for. A join is the case that cannot wait for
    /// the next incremental pass to notice.
    pub fn mark_room_dirty(&self, room_id: &str) {
        self.dirty_rooms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(room_id.to_string());
    }

    /// Takes the rooms pending a refresh, leaving the set empty.
    ///
    /// Taken rather than read so a slow publish cannot re-read a room twice; a
    /// room that changes again is re-added by the next sync response.
    pub fn take_dirty_rooms(&self) -> HashSet<String> {
        std::mem::take(
            &mut *self
                .dirty_rooms
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// Requires the next publish to rebuild every room.
    ///
    /// A login replaces the account and a resync is the user asking for the
    /// truth, so neither can trust the incremental cache.
    pub fn force_full_refresh(&self) {
        self.full_refresh.store(true, Ordering::Relaxed);
        self.mark_dirty();
    }

    /// Whether a full rebuild is pending, clearing the flag.
    pub fn take_full_refresh(&self) -> bool {
        self.full_refresh.swap(false, Ordering::Relaxed)
    }

    /// Whether the fact cache is empty (first publish after a start).
    pub fn facts_are_empty(&self) -> bool {
        self.facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    /// Replaces the facts of the refreshed rooms and drops rooms that are gone.
    ///
    /// `live` is every room the client still knows about, so a room that left
    /// the account cannot keep a stale row alive in the cache.
    pub fn cache_facts(&self, refreshed: Vec<RoomFacts>, live: &HashSet<String>) {
        let mut facts = self
            .facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        facts.retain(|room_id, _| live.contains(room_id));
        for room in refreshed {
            facts.insert(room.room_id.clone(), room);
        }
    }

    /// A snapshot of every cached room fact.
    pub fn facts_snapshot(&self) -> Vec<RoomFacts> {
        self.facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// The cached `m.space.child` edges.
    pub fn edges_snapshot(&self) -> HashMap<String, String> {
        self.edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Stores freshly read space edges and clears the stale flag.
    pub fn set_edges(&self, edges: HashMap<String, String>) {
        *self
            .edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = edges;
        self.edges_dirty.store(false, Ordering::Relaxed);
    }

    fn queue_parent_name_lookups(&self, parent_ids: impl IntoIterator<Item = String>) {
        let mut cache = self
            .parent_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for parent_id in parent_ids {
            if !cache.names.contains_key(&parent_id) && cache.pending.insert(parent_id.clone()) {
                cache.queued.push(parent_id);
            }
        }
    }

    fn take_parent_name_lookups(&self) -> Vec<(String, u64)> {
        let mut cache = self
            .parent_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = cache.generation;
        std::mem::take(&mut cache.queued)
            .into_iter()
            .map(|parent_id| (parent_id, generation))
            .collect()
    }

    fn parent_names_snapshot(&self) -> HashMap<String, Option<String>> {
        self.parent_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .names
            .clone()
    }

    fn finish_parent_name_lookup(
        &self,
        parent_id: String,
        generation: u64,
        name: Option<String>,
    ) -> bool {
        let mut cache = self
            .parent_names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.generation != generation || !cache.pending.remove(&parent_id) {
            return false;
        }
        cache.names.insert(parent_id, name);
        true
    }

    /// Invalidates the cached edges, for a state change that may have moved a room.
    pub fn mark_edges_dirty(&self) {
        self.edges_dirty.store(true, Ordering::Relaxed);
    }

    /// Whether the cached edges may be stale.
    pub fn edges_need_refresh(&self) -> bool {
        self.edges_dirty.load(Ordering::Relaxed)
    }

    /// Records that the homeserver rejected the access token, returning whether
    /// this is the first time the loop saw it.
    pub fn mark_token_dead(&self) -> bool {
        !self.token_dead.swap(true, Ordering::Relaxed)
    }

    /// Clears the dead-token flag, once a fresh session has synced.
    fn clear_token_dead(&self) {
        self.token_dead.store(false, Ordering::Relaxed);
    }

    /// Forgets the account that was syncing, so what the next publish describes
    /// is the account taking over rather than a merge of the two.
    ///
    /// Only the memory: the new session's own first publish rewrites
    /// `status.json`. The revision still advances, because a reader (the bar
    /// widget) that saw 42 must not accept a lower number as newer.
    pub fn reset_for_session(&self) {
        // An empty live set drops every stamp. Room ids from the previous
        // account would otherwise keep its ordering alive and interleave with
        // the new account's rooms on the very first sort.
        self.forget_missing(&BTreeSet::new());
        // The room facts and space edges described the account that just left;
        // keeping them would publish the previous account's rooms until its
        // replacements arrived.
        self.facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.take_dirty_rooms();
        self.edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        {
            let mut parent_names = self
                .parent_names
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            parent_names.generation = parent_names.generation.wrapping_add(1);
            parent_names.names.clear();
            parent_names.pending.clear();
            parent_names.queued.clear();
        }
        self.mark_edges_dirty();
        // The focus names a room of the account that just left, and the read
        // watermark would let the new account's first unread event in the same
        // room id slip past the receipt.
        self.set_focus(None, false);
        *self
            .marked_read
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.set_connected(false);
        let mut status = self.published();
        *status = Status {
            revision: status.revision + 1,
            ..Status::default()
        };
        // A new session means a new first sync.
        self.first_sync_done.store(false, Ordering::Relaxed);
    }

    /// Marks the first sync response as processed, advancing the step to Done.
    ///
    /// Called once from `absorb` when the first sync response arrives. Uses
    /// an atomic to ensure it only happens once per session.
    fn mark_first_sync_done(&self) {
        if !self.first_sync_done.swap(true, Ordering::Relaxed) {
            self.set_step(SyncStep::Done);
        }
    }

    /// The status a logout leaves behind: no account, so no rooms, no user id
    /// and no claim of a connection -- only the reason it stopped.
    ///
    /// Deliberately not `publish_disconnected` (process death), which keeps the
    /// room list: there the rooms are still true and only the connection is
    /// gone, while a logout means the account itself is no longer here.
    pub fn record_logged_out(&self, reason: &str) -> Status {
        self.set_connected(false);
        // No account is here any more, so the cached rooms describe a stranger.
        self.facts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.take_dirty_rooms();
        self.edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.mark_edges_dirty();
        let mut previous = self.published();
        let status = Status {
            revision: previous.revision + 1,
            connected: false,
            user_id: String::new(),
            phase: Phase::Error,
            // TUIs are still attached to the daemon, not to the account.
            client_attached: previous.client_attached,
            warnings: vec![reason.to_string()],
            ..Status::default()
        };
        *previous = status.clone();
        status
    }
}

/// Creates the channel that carries messages to any attached TUI.
///
/// Both halves are returned on purpose: `broadcast` drops events when a sender
/// outlives every receiver, so a server that kept only the sender would deliver
/// nothing at all. The sender goes to the sync loop, the receiver to the socket.
pub fn event_channel() -> (broadcast::Sender<Event>, broadcast::Receiver<Event>) {
    broadcast::channel(EVENT_BUFFER)
}

/// A background task aborted when this handle is dropped.
///
/// Dropping a `JoinHandle` does not stop the task. A supervisor that aborts the
/// sync loop (a logout, a login) would otherwise leave the old task behind,
/// still holding a clone of the client and working for the account that just
/// went away -- a publisher still writing `status.json`, a decryption watcher
/// still forwarding the old account's messages.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Forwards a message again once its key finally arrives.
///
/// A message that could not be decrypted is rendered as a placeholder, and the
/// key can arrive long after: another device comes online, the reader verifies a
/// session, a key backup is unlocked. The event cache re-decrypts the event in
/// place and reports which ones it resolved. Re-rendering those and sending them
/// down the same channel is what lets the TUI replace "⚠ cannot decrypt" with the
/// real text instead of leaving the placeholder on screen for the life of the
/// window.
async fn watch_decryptions(client: Client, own_user_id: String, sink: broadcast::Sender<Event>) {
    use matrix_sdk::event_cache::RedecryptorReport;
    use tokio_stream::StreamExt;

    let mut reports = client.event_cache().subscribe_to_decryption_reports();
    while let Some(report) = reports.next().await {
        // A lagging redecryptor or a fresh backup are not events to forward;
        // only the report that names re-decrypted events is.
        let Ok(RedecryptorReport::ResolvedUtds { room_id, events }) = report else {
            continue;
        };
        let Some(room) = client.get_room(&room_id) else {
            continue;
        };
        // The cache is where the event now lives, decrypted. Reading it back
        // rather than trusting the report means the row is rendered from the
        // same `TimelineEvent` shape the sync path uses.
        let Ok((cache, _handles)) = room.event_cache().await else {
            continue;
        };
        for event_id in &events {
            let Ok(Some(event)) = cache.find_event(event_id).await else {
                continue;
            };
            forward(
                room_id.as_str(),
                std::slice::from_ref(&event),
                &own_user_id,
                &sink,
            );
        }
    }
}

/// Runs `/sync` forever, publishing status as rooms change.
///
/// A single failed request must not kill the daemon: the point of a background
/// client is outlasting a flaky network. The SDK already retries transient
/// errors internally and only surfaces the errors it could not absorb, so when
/// this call fails we wait and start the loop again rather than exiting.
/// A single `full_state` sync (one `sync_once`) rebuilds the room list, then
/// the long-poll loop runs incrementally. Backoff is capped so a long outage
/// reads as one warning a minute instead of a busy loop.
pub async fn run(
    shared: Arc<Shared>,
    client: Client,
    status_path: PathBuf,
    events: broadcast::Sender<Event>,
    config: aura_core::Config,
) -> anyhow::Result<()> {
    // The publisher must not outlive this loop: it keeps rewriting status.json
    // (including the honest "offline" during a backoff) for as long as the
    // daemon is trying to reconnect -- and stops the moment this loop is
    // aborted for a logout or a login, or it would describe the old account.
    let _publisher = AbortOnDrop(tokio::spawn({
        let shared = Arc::clone(&shared);
        let client = client.clone();
        let events = events.clone();
        let notifier = crate::notify::Notifier::default();
        async move { publish_forever(client, status_path, shared, events, notifier, config).await }
    }));

    // A message whose key arrives late is re-decrypted by the event cache, and
    // the TUI has to hear about it or its "cannot decrypt" placeholder never
    // clears. This runs for the life of the sync loop, aborted with it.
    let _decryptions = AbortOnDrop(tokio::spawn({
        let client = client.clone();
        let events = events.clone();
        let own_user_id = client.user_id().map(|id| id.to_string());
        async move {
            if let Some(own_user_id) = own_user_id {
                watch_decryptions(client, own_user_id, events).await;
            }
        }
    }));

    let callback = |response: SyncResponse| {
        let shared = Arc::clone(&shared);
        let client = client.clone();
        let events = events.clone();
        async move {
            absorb(&client, &shared, &events, response).await;
            LoopCtrl::Continue
        }
    };

    // Check if the store already has rooms (a cached launch vs first sync).
    let has_cache = !client.rooms().is_empty();
    shared.set_cached(has_cache);

    // First connection: raw `/sync` so the daemon reports "connected" as soon
    // as something comes back instead of sitting on a 30 s long-poll.
    let first = SyncSettings::new()
        .full_state(true)
        .ignore_timeout_on_first_sync(true);
    let reconnect = SyncSettings::new().ignore_timeout_on_first_sync(true);

    // The session is restored by this point, so the honest phase is "syncing",
    // not the "connecting" the daemon started with: someone attaching now has to
    // know the earlier publishes were just the daemon warming up.
    shared.set_phase(Phase::Syncing);
    // The first sync is about to fetch the room list.
    shared.set_step(SyncStep::FetchingRooms);
    shared.mark_dirty();

    let mut delay = BACKOFF_INITIAL;

    // Only a session with no cached rooms (a fresh login) needs one full-state
    // sync to build the room list; a restored session already has it on disk
    // and can resume incrementally. `full_state` makes the server resend every
    // state event even when a `since` token is present and -- per the spec --
    // answer at once instead of honouring the long-poll `timeout`. The SDK
    // never clears `full_state` inside `sync_with_callback`, so passing it to
    // the looping call re-downloaded and re-processed the whole account on
    // every poll with no idle time between them: the daemon-heating bug. A
    // failure here is treated like any other and the loop retries.
    if !has_cache {
        match client.sync_once(first).await {
            Ok(response) => absorb(&client, &shared, &events, response).await,
            Err(error) => {
                tracing::warn!(%error, "initial full-state sync failed, continuing incrementally");
            }
        }
    }

    let mut settings = reconnect.clone();
    loop {
        let result = client.sync_with_callback(settings.clone(), &callback).await;
        let mut token_dead = false;
        let failure = match &result {
            Ok(()) => {
                // A `LoopCtrl::Break` despite a callback that always says
                // Continue; treat a clean stop the same as a failed one and
                // keep talking to the homeserver.
                tracing::warn!("sync loop stopped without an error, reconnecting");
                "sync loop stopped".to_string()
            }
            Err(error) => {
                token_dead = is_unknown_token(error);
                if token_dead {
                    tracing::warn!("the access token was rejected; waiting for a re-login");
                } else {
                    tracing::warn!(%error, "sync stopped, reconnecting");
                }
                // A homeserver rejection names the outage, so the header and
                // `aura status` can say why instead of just "offline".
                format!("{error:#}")
            }
        };

        // A dead token is not an outage to retry at the outage cadence: tell
        // the TUIs once so they can reopen the login screen, and back off hard.
        if token_dead && shared.mark_token_dead() {
            let _ = events.send(Event::SyncError {
                message: aura_core::i18n::t(aura_core::i18n::Msg::SessionExpired).to_string(),
            });
        }

        // Never leave `connected: true` in the file while nothing is flowing:
        // the retry backoff is an outage, not a live connection. The first
        // failure flips the phase too; later ones keep the same message so an
        // outage is one status rewrite, not one per backoff tick.
        let reason = failure;
        if shared.is_connected() || shared.phase() != Phase::Error {
            shared.set_connected(false);
            shared.record_error(reason);
            shared.mark_dirty();
        }

        tokio::time::sleep(if token_dead {
            DEAD_TOKEN_BACKOFF
        } else {
            delay
        })
        .await;
        delay = (delay * 2).min(BACKOFF_CAP);
        settings = reconnect.clone();
    }
}

/// First wait between reconnect attempts, doubling up to [`BACKOFF_CAP`].
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// Longest a failed sync delays the next attempt, so a dead account is one log
/// line every half a minute rather than a hot loop against the server.
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// How long a dead access token waits before asking again.
///
/// The SDK refreshes tokens on its own; only a token that cannot be refreshed
/// gets here, and that will not fix itself in seconds. Five minutes keeps the
/// daemon ready for a re-login without hammering matrix.org.
const DEAD_TOKEN_BACKOFF: Duration = Duration::from_secs(300);

/// Whether a sync error is the homeserver rejecting the access token.
fn is_unknown_token(error: &matrix_sdk::Error) -> bool {
    matches!(
        error.client_api_error_kind(),
        Some(matrix_sdk::ruma::api::error::ErrorKind::UnknownToken { .. })
    )
}

/// Folds one sync response into the shared state and wakes the publisher.
async fn absorb(
    client: &Client,
    shared: &Shared,
    events: &broadcast::Sender<Event>,
    response: SyncResponse,
) {
    let mut changed = false;

    // Every room the response names is worth re-reading: a read receipt, a
    // notification count and a state change all live here, and only some of
    // them set `changed`. Touching is cheap; the actual store reads happen once,
    // in the publisher.
    let touched: Vec<String> = response
        .rooms
        .iter_all_room_ids()
        .map(|id| id.to_string())
        .collect();

    // `TimelineEvent` carries no room id, so the map key is the only source.
    for (room_id, update) in &response.rooms.joined {
        if update.timeline.events.is_empty() {
            continue;
        }
        changed = true;

        if let Some(newest) = newest_timestamp(&update.timeline.events) {
            changed |= shared.observe(room_id.as_str(), newest);
        }

        forward(
            room_id.as_str(),
            &update.timeline.events,
            client.user_id().map_or("", |id| id.as_str()),
            events,
        );
    }

    // A verification request is the one to-device event a client has to hear
    // about: it is the only way the acceptor learns there is something to
    // accept. Announcing it does not change any room, so it rides alongside
    // the timeline pass rather than counting as a room change.
    crate::verification::announce(&response, events);

    // Read receipts and notification counts change the badge without adding
    // events, so they count as a change on their own.
    if !response.notifications.is_empty() {
        changed = true;
    }

    // A room can change everything the status file shows without a single timeline
    // event: being renamed, muted, or having its avatar or topic updated all
    // arrive as state events. Ignoring those leaves the bar and room list showing
    // stale names and a stale badge indefinitely, because the next sync response
    // will legitimately carry no timeline events either.
    // `State` is an enum rather than a map, so its two variants are matched
    // instead of asked for `len()`: `Before` means the change landed before this
    // sync's timeline and `After` means it landed with it, and both count.
    let state_moved = response
        .rooms
        .joined
        .values()
        .any(|update| state_changed(&update.state));
    changed |= state_moved;
    changed |= response
        .rooms
        .invited
        .values()
        .any(|update| !update.invite_state.is_empty());
    changed |= response
        .rooms
        .knocked
        .values()
        .any(|update| !update.knock_state.is_empty());

    // A membership or child change can move a room between spaces, so the edges
    // have to be re-read with it. Timeline-only traffic cannot.
    if state_moved || !response.rooms.invited.is_empty() || !response.rooms.knocked.is_empty() {
        shared.mark_edges_dirty();
    }

    shared.touch_rooms(touched);

    let live: BTreeSet<String> = response
        .rooms
        .iter_all_room_ids()
        .map(|id| id.to_string())
        .collect();
    shared.forget_missing(&live);
    // A response proves the token is good again (a refresh, a re-login).
    shared.clear_token_dead();

    // A response is proof of connection: flip the flag, mark the phase live and
    // wake the publisher so a successful reconnect republishes a live status.
    // The `!is_connected` half also covers an empty account that never changes
    // anything else.
    if changed || !shared.is_connected() {
        shared.set_connected(true);
        shared.set_phase(Phase::Live);
    }

    // The first sync response marks the end of the initial fetch.
    shared.mark_first_sync_done();

    // Keep the room the user is reading read as new messages land. The receipt
    // makes the server and the user's other clients agree; the publisher's own
    // handling of `shared.focus()` is what clears the bar badge immediately.
    changed |= crate::server::mark_focused_read(client, shared).await;

    // Only a real change wakes the publisher now. `last_sync` still moves on a
    // quiet account, but the publisher's own periodic tick carries that, so a
    // firehose of empty responses no longer drives a full rebuild every second.
    if changed || !shared.is_connected() {
        shared.mark_dirty();
    }
}

/// Whether a sync response carried any room state change.
///
/// Renames, mutes, avatars and topics all arrive here rather than in the timeline,
/// and every one of them changes what `status.json` shows. Skipping them would
/// leave the bar showing a stale room name and a stale badge with nothing left to
/// correct it, because the *next* response would legitimately carry no state at
/// all.
fn state_changed(state: &matrix_sdk::sync::State) -> bool {
    match state {
        matrix_sdk::sync::State::Before(events) => !events.is_empty(),
        matrix_sdk::sync::State::After(events) => !events.is_empty(),
    }
}

/// Sends the renderable messages of one timeline to any attached TUI.
fn forward(
    room_id: &str,
    events: &[TimelineEvent],
    own_user_id: &str,
    sink: &broadcast::Sender<Event>,
) {
    for timeline_event in events {
        let Some(rendered) = messages::render_event(room_id, timeline_event, own_user_id) else {
            continue;
        };

        // One match rather than three call sites: an event is exactly one of
        // these, and `has_body` filters the only one that can be blank. A
        // reaction or an edit carrying an empty body is not a reason to drop it.
        let outgoing = match rendered {
            messages::Rendered::Reaction(reaction) => Some(reaction.to_event()),
            messages::Rendered::Edit(edit) => Some(edit.to_event()),
            messages::Rendered::Row(message) => message.has_body().then(|| message.to_event()),
        };

        // No subscribers is not an error: the daemon runs with the TUI closed.
        if let Some(event) = outgoing {
            let _ = sink.send(event);
        }
    }
}

/// The newest activity timestamp in a timeline, in whole seconds.
fn newest_timestamp(events: &[TimelineEvent]) -> Option<u64> {
    events
        .iter()
        .filter_map(|event| event.timestamp)
        .map(|stamp| u64::from(stamp.get()) / 1000)
        .max()
}

/// Publishes the status file, rebuilding it whenever the sync loop says it is stale.
///
/// Also broadcasts the same status to attached clients. The room list lives in
/// `status.rooms`, and a TUI only ever hears about a room through an event: a
/// file rewrite the bar widget watches is invisible to it, so without this the
/// room list would only ever change on a snapshot request.
async fn publish_forever(
    client: Client,
    path: PathBuf,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    notifier: crate::notify::Notifier,
    config: aura_core::Config,
) {
    loop {
        match publish_once(&client, &path, &shared, &notifier, &config).await {
            Ok(true) => {
                // No subscribers is normal (daemon running with no TUI open).
                let _ = events.send(Event::Status(Box::new(shared.published_status())));
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "could not publish status"),
        }
        spawn_parent_name_lookups(&client, &shared);

        // Wake on a real change, or on the age of `last_sync` alone. The timeout
        // is what keeps the bar's "last heard from" honest on a quiet account
        // without letting every empty sync response drive a rebuild.
        tokio::select! {
            () = shared.wait_dirty() => {}
            () = tokio::time::sleep(LAST_SYNC_REFRESH) => {}
        }
    }
}

fn spawn_parent_name_lookups(client: &Client, shared: &Arc<Shared>) {
    for (parent_id, generation) in shared.take_parent_name_lookups() {
        let client = client.clone();
        let shared = Arc::clone(shared);
        tokio::spawn(async move {
            let name = match rooms::unjoined_parent_name(&client, &parent_id).await {
                Ok(name) => name,
                Err(error) => {
                    tracing::debug!(%error, parent_id, "could not fetch unjoined parent summary");
                    None
                }
            };
            if shared.finish_parent_name_lookup(parent_id, generation, name) {
                shared.mark_dirty();
            }
        });
    }
}

/// How stale `last_sync` may get before the publisher refreshes it on its own.
const LAST_SYNC_REFRESH: Duration = Duration::from_secs(30);

/// A rebuild slower than this is worth a warning: it is the shape of the
/// daemon-heating bug rather than ordinary work.
const SLOW_PUBLISH: Duration = Duration::from_millis(1500);

/// Builds and writes the current status if it changed.
///
/// A failed write is logged and retried on the next wake rather than killing the
/// loop: the path is fixed at startup, so there is nothing a user could act on
/// from inside the daemon.
pub async fn publish_once(
    client: &Client,
    path: &Path,
    shared: &Shared,
    notifier: &crate::notify::Notifier,
    config: &aura_core::Config,
) -> anyhow::Result<bool> {
    // Cloned rather than held across `await`: a `MutexGuard` is not `Send`, and
    // holding it would serialise every publisher against the store reads below.
    let activity = shared.activity().clone();
    let started = std::time::Instant::now();

    // Every room the client still knows about, and the rooms whose facts moved
    // since the last publish. On the first publish (or a resync) everything is
    // refreshed; otherwise only the rooms a sync response actually named, which
    // is what keeps a firehose from re-reading the whole account every second.
    let rooms = client.rooms();
    let live: HashSet<String> = rooms
        .iter()
        .map(|room| room.room_id().to_string())
        .collect();
    let full = shared.take_full_refresh() || shared.facts_are_empty();
    let dirty = shared.take_dirty_rooms();

    let mut refreshed = Vec::new();
    for room in &rooms {
        let room_id = room.room_id().to_string();
        if full || dirty.contains(&room_id) {
            refreshed.push(rooms::collect_facts(room, &activity).await);
        }
    }
    let refreshed_count = refreshed.len();
    shared.cache_facts(refreshed, &live);

    // The reverse edge: spaces that only maintain `m.space.child` would
    // otherwise publish a flat list no matter how their trees nest. Re-read only
    // when a state change could have moved a room, or when nothing is cached.
    let edges = if full || shared.edges_need_refresh() || shared.edges_snapshot().is_empty() {
        let edges = rooms::space_child_edges(client).await;
        shared.set_edges(edges.clone());
        edges
    } else {
        shared.edges_snapshot()
    };

    let mut facts = shared.facts_snapshot();
    let joined_ids: HashSet<String> = facts
        .iter()
        .filter(|fact| !fact.unjoined)
        .map(|fact| fact.room_id.clone())
        .collect();
    shared.queue_parent_name_lookups(
        facts
            .iter()
            .flat_map(|fact| fact.unjoined_parents.iter())
            .filter(|parent_id| !joined_ids.contains(parent_id.as_str()))
            .cloned(),
    );
    rooms::add_unjoined_parent_spaces(&mut facts, &shared.parent_names_snapshot());
    rooms::apply_child_edges(&mut facts, &edges);

    // A publish that takes real time is the signature of the daemon heating the
    // machine (section 19 of the journal). One line with the counts is enough to
    // tell a firehose from a slow store.
    let elapsed = started.elapsed();
    if elapsed > SLOW_PUBLISH {
        tracing::warn!(
            elapsed_ms = elapsed.as_millis(),
            rooms = rooms.len(),
            refreshed = refreshed_count,
            edges = edges.len(),
            "status rebuild is slow"
        );
    }

    // Mentions moved since the last publish become desktop toasts whenever no
    // TUI is attached to read them; the bar badge is the same mention count, so
    // the two can never disagree about what deserves attention. A focused TUI
    // only keeps its own room loud when `notify_in_active_room` is set.
    let focused = shared.focus_read_target();
    let notified = notifier.observe(
        &facts,
        crate::notify::Settings {
            attached: shared.is_client_attached(),
            focused: focused.as_deref(),
            in_active_room: config.notify_in_active_room,
            timeout_ms: config.notify_timeout_ms,
        },
    );
    if notified > 0 {
        tracing::info!(notified, "sent desktop notifications");
    }

    let mut previous = shared.published();
    let mut status = rooms::build_status(facts, &previous, now_seconds(), shared.is_connected());
    // Reflect the current TUI attachment state so the bar widget knows
    // whether to suppress or push notifications.
    status.client_attached = shared.is_client_attached();
    // The session that actually restored is the source of truth for the
    // account: after a re-login to a different homeserver the status built from
    // `previous` would keep advertising the old ID forever.
    let mut status = match client.user_id() {
        Some(user_id) => Status {
            user_id: user_id.to_string(),
            ..status
        },
        None => status,
    };

    // The room a visible client is reading is not unread to that user: its
    // messages are on screen. Clearing it here (not just via the read receipt)
    // is what makes the bar badge drop the moment the user looks at the room,
    // instead of a sync later once the SDK has echoed the receipt.
    if let Some(room_id) = shared.focus_read_target() {
        rooms::clear_room_counts(&mut status, &room_id);
    }

    // An unchanged account must not rewrite the file: the QML widget watches it,
    // and a needless write restarts a render for no reason. `revision` is what
    // makes every rebuild differ, so the comparison ignores it and `last_sync`
    // moves only when the file is actually due.
    let stale = status.last_sync.saturating_sub(previous.last_sync) >= LAST_SYNC_REFRESH.as_secs();
    if !status_content_changed(&status, &previous) && !stale {
        return Ok(false);
    }

    // One bump per write, so a reader that saw `previous` cannot accept the new
    // file as older.
    status.revision = previous.revision + 1;
    // The in-memory status always advances -- the socket snapshot and the
    // notification bookkeeping read it -- but the file is only written when the
    // reader wants `status.json` for the bar widget.
    if config.publish_status {
        write_status(path, &status)?;
    }
    *previous = status;
    Ok(true)
}

/// Whether anything a reader renders differs, ignoring `revision` and `last_sync`.
///
/// `build_status` always bumps the revision, so comparing whole [`Status`] values
/// would make every publish look like a change and rewrite the file forever.
fn status_content_changed(new: &Status, old: &Status) -> bool {
    new.connected != old.connected
        || new.user_id != old.user_id
        || new.phase != old.phase
        || new.client_attached != old.client_attached
        || new.warnings != old.warnings
        || new.rooms != old.rooms
        || new.totals != old.totals
}

/// Unix seconds, saturating at 0 if the clock is set before the epoch.
pub(crate) fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::{
        EVENT_BUFFER, Phase, Shared, Status, SyncStep, newest_timestamp, now_seconds,
        state_changed, status_content_changed,
    };
    use crate::rooms::RoomFacts;
    use matrix_sdk::ruma::MilliSecondsSinceUnixEpoch;
    use matrix_sdk::ruma::UInt;
    use matrix_sdk::ruma::serde::Raw;
    use matrix_sdk::sync::State;
    use std::collections::HashSet;

    fn stamp(millis: u64) -> MilliSecondsSinceUnixEpoch {
        MilliSecondsSinceUnixEpoch(UInt::try_from(millis).expect("fits"))
    }

    #[test]
    fn only_a_visible_focus_is_a_read_target() {
        let shared = Shared::default();
        assert_eq!(shared.focus_read_target(), None);

        assert!(shared.set_focus(Some("!a:matrix.org".into()), false));
        assert_eq!(
            shared.focus_read_target(),
            None,
            "a hidden client reads nothing: a preview window must not mark a room"
        );

        assert!(shared.set_focus(Some("!a:matrix.org".into()), true));
        assert_eq!(shared.focus_read_target().as_deref(), Some("!a:matrix.org"));

        assert!(
            !shared.set_focus(Some("!a:matrix.org".into()), true),
            "re-announcing the same focus is not a change, so it must not wake the publisher"
        );
    }

    #[test]
    fn parent_name_lookups_are_deduplicated_cached_and_session_scoped() {
        let shared = Shared::default();
        let parent = "!parent:matrix.org".to_string();

        shared.queue_parent_name_lookups([parent.clone(), parent.clone()]);
        let queued = shared.take_parent_name_lookups();
        assert_eq!(queued.len(), 1, "the same parent is only requested once");
        let (parent_id, generation) = queued.into_iter().next().unwrap();
        assert!(
            shared.finish_parent_name_lookup(parent_id.clone(), generation, None),
            "an inaccessible/private result is cached too"
        );

        shared.queue_parent_name_lookups([parent.clone()]);
        assert!(
            shared.take_parent_name_lookups().is_empty(),
            "a cached negative result is not fetched again every sync"
        );

        let next = "!other:matrix.org".to_string();
        shared.queue_parent_name_lookups([next.clone()]);
        let (stale_id, stale_generation) = shared
            .take_parent_name_lookups()
            .into_iter()
            .next()
            .unwrap();
        shared.reset_for_session();
        assert!(
            !shared.finish_parent_name_lookup(stale_id, stale_generation, Some("Old".into())),
            "an in-flight result from the prior account is ignored"
        );

        shared.queue_parent_name_lookups([next.clone()]);
        let (new_id, new_generation) = shared
            .take_parent_name_lookups()
            .into_iter()
            .next()
            .unwrap();
        assert!(shared.finish_parent_name_lookup(new_id, new_generation, Some("New".to_string())));
        assert_eq!(
            shared.parent_names_snapshot().get(&next),
            Some(&Some("New".to_string()))
        );
    }

    #[test]
    fn a_read_receipt_is_claimed_once_per_event() {
        let shared = Shared::default();

        assert!(shared.claim_read_receipt("!a:matrix.org", "$1"));
        assert!(
            !shared.claim_read_receipt("!a:matrix.org", "$1"),
            "the same event is claimed once, so the lagging unread count cannot cause a repeat"
        );
        assert!(
            shared.claim_read_receipt("!a:matrix.org", "$2"),
            "a newer event is newly claimable"
        );
        assert!(
            shared.claim_read_receipt("!b:matrix.org", "$2"),
            "the same event id in another room is a different claim"
        );
    }

    #[test]
    fn the_phase_helpers_are_the_single_source_the_publisher_reads() {
        let shared = Shared::default();
        assert_eq!(shared.published_status().phase, Phase::Connecting);

        shared.set_phase(Phase::Syncing);
        assert_eq!(shared.published_status().phase, Phase::Syncing);

        shared.record_error("401: token missing".to_string());
        let status = shared.published_status();
        assert_eq!(status.phase, Phase::Error, "a failed sync says so");
        assert_eq!(
            status.warnings,
            vec!["401: token missing".to_string()],
            "`aura status` must be able to say why"
        );
    }

    #[test]
    fn observing_reports_only_real_movement() {
        let shared = Shared::default();

        assert!(shared.observe("!a:matrix.org", 100));
        // A repeat of the same stamp must not wake the publisher: `/sync`
        // re-delivers read receipts for unchanged rooms constantly, and
        // republishing on those would make the bar widget flicker for ever.
        assert!(!shared.observe("!a:matrix.org", 100));
        assert!(!shared.observe("!a:matrix.org", 50), "must not regress");
        assert!(shared.observe("!a:matrix.org", 101));
    }

    /// A room the account has just joined is in no sync response, so nothing
    /// else would mark its facts stale: without this, the sidebar keeps
    /// publishing a list that lacks the room the reader just asked for, which
    /// looks exactly like a join that failed.
    #[test]
    fn a_joined_room_is_marked_for_a_refresh() {
        let shared = Shared::default();

        shared.mark_room_dirty("!fresh:matrix.org");

        let pending = shared.take_dirty_rooms();
        assert!(
            pending.contains("!fresh:matrix.org"),
            "the newly joined room is queued for a re-read: {pending:?}"
        );
        assert!(
            shared.take_dirty_rooms().is_empty(),
            "the set is taken, not read: a slow publish must not re-read it"
        );
        // Idempotent: a second join of the same room is one entry.
        shared.mark_room_dirty("!fresh:matrix.org");
        shared.mark_room_dirty("!fresh:matrix.org");
        assert_eq!(shared.take_dirty_rooms().len(), 1);
    }

    #[test]
    fn forgetting_missing_rooms_bounds_the_map() {
        let shared = Shared::default();
        shared.observe("!gone:matrix.org", 10);
        shared.observe("!kept:matrix.org", 10);

        let live: std::collections::BTreeSet<String> =
            ["!kept:matrix.org".to_string()].into_iter().collect();
        shared.forget_missing(&live);

        assert_eq!(shared.activity().get("!gone:matrix.org"), 0);
        assert_eq!(shared.activity().get("!kept:matrix.org"), 10);
        assert_eq!(shared.activity().len(), 1);
    }

    #[test]
    fn an_empty_timeline_has_no_newest_timestamp() {
        assert_eq!(newest_timestamp(&[]), None);
    }

    #[test]
    fn newest_timestamp_picks_the_latest_event_not_the_last_one() {
        // Sync timelines are not guaranteed to be ordered, and the room list
        // sorts by activity, so the maximum is what matters.
        // Real millisecond values: anything below 1000 truncates to 0 seconds.
        let events = vec![
            timeline_event(1_700_000_050_000),
            timeline_event(1_700_000_300_000),
            timeline_event(1_700_000_100_000),
        ];

        assert_eq!(newest_timestamp(&events), Some(1_700_000_300));
    }

    fn timeline_event(millis: u64) -> matrix_sdk::deserialized_responses::TimelineEvent {
        matrix_sdk::deserialized_responses::TimelineEvent::from_plaintext_with_max_timestamp(
            raw_event(millis),
            stamp(millis),
        )
    }

    fn raw_event(
        millis: u64,
    ) -> matrix_sdk::ruma::serde::Raw<matrix_sdk::ruma::events::AnySyncTimelineEvent> {
        use matrix_sdk::ruma::serde::Raw;
        let raw = serde_json::value::to_raw_value(&serde_json::json!({
            "type": "m.room.message",
            "event_id": format!("${millis}"),
            "sender": "@ana:matrix.org",
            "origin_server_ts": millis,
            "content": { "msgtype": "m.text", "body": "salut" }
        }))
        .expect("serializable json");
        Raw::from_json(raw)
    }

    #[test]
    fn a_slow_client_loses_old_messages_not_new_ones() {
        // The bound exists so one stuck TUI cannot make the daemon grow without
        // limit. What matters is which end gets dropped: losing the oldest is
        // acceptable, losing the newest would mean a live room silently stops
        // updating.
        let (sender, mut receiver) = tokio::sync::broadcast::channel(EVENT_BUFFER);

        let sent = EVENT_BUFFER * 8;
        for index in 0..sent {
            let _ = sender.send(aura_core::Event::Message {
                room_id: "!a:matrix.org".into(),
                event_id: index.to_string(),
                sender: "@ana:matrix.org".into(),
                body: "salut".into(),
                decrypted: true,
                timestamp: index as u64,
                is_own: false,
                mxc_uri: None,
                image_width: None,
                image_height: None,
                file_size: None,
                file_name: None,
                thread_root: None,
                reply: None,
            });
        }

        let mut newest: Option<usize> = None;
        let mut received = 0;
        let mut lagged = false;
        loop {
            match receiver.try_recv() {
                Ok(aura_core::Event::Message { event_id, .. }) => {
                    let index: usize = event_id.parse().expect("numeric event id");
                    newest = Some(index);
                    received += 1;
                }
                Ok(_) => {}
                // `Lagged` reports how many were dropped; the ones after it are
                // still buffered.
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => lagged = true,
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            }
        }

        assert!(
            lagged,
            "the buffer must have overflowed for this to mean anything"
        );
        assert!(
            received < sent,
            "the bound is pointless if nothing was dropped"
        );
        assert_eq!(
            newest,
            Some(sent - 1),
            "the newest message must survive a slow client"
        );
    }

    /// A room rename or mute arrives as a state change, not a timeline event, so
    /// the publisher has to be woken by it or the bar shows stale data forever.
    #[test]
    fn a_state_change_counts_as_something_to_publish() {
        let event = Raw::from_json_string(
            r##"{"type":"m.room.name","content":{"name":"renamed"},"sender":"@a","event_id":"$e"}"##
                .to_string(),
        )
        .expect("valid state event");

        assert!(
            state_changed(&State::After(vec![event.clone()])),
            "a rename after the timeline must count"
        );
        assert!(
            state_changed(&State::Before(vec![event])),
            "a rename before the timeline must count"
        );

        // An empty state is the common case on a quiet account and must not cause
        // a status rewrite, since the QML widget watches the file.
        assert!(!state_changed(&State::After(Vec::new())));
        assert!(!state_changed(&State::Before(Vec::new())));
    }

    #[test]
    fn now_seconds_never_goes_backwards_through_the_epoch() {
        assert!(now_seconds() > 1_600_000_000, "sanity check on the clock");
    }

    #[test]
    fn resetting_for_a_new_session_forgets_the_account_it_replaces() {
        // A login swaps accounts while the daemon keeps running: room ids from
        // the old one would otherwise keep their ordering alive and interleave
        // with the new account's rooms on the very first sort.
        let shared = Shared::default();
        shared.observe("!old:matrix.org", 100);
        shared.set_connected(true);
        shared.set_phase(Phase::Live);
        let before = shared.published_status().revision;

        shared.reset_for_session();

        let status = shared.published_status();
        assert_eq!(
            status.revision,
            before + 1,
            "a reader that saw `before` must not accept an older number"
        );
        assert!(
            !shared.is_connected(),
            "the new session has not synced anything yet"
        );
        assert_eq!(status.phase, Phase::Connecting);
        assert_eq!(
            shared.activity().get("!old:matrix.org"),
            0,
            "the old account's ordering is gone"
        );
    }

    #[test]
    fn a_logout_leaves_no_account_behind() {
        // Unlike a dropped connection (which keeps the rooms, because they are
        // still true), a logout means the account itself is no longer here --
        // and a room list from an account that left is a lie the bar would
        // happily render.
        let shared = Shared::default();
        shared.set_connected(true);
        shared.set_phase(Phase::Live);
        {
            let mut status = shared.published();
            status.revision = 7;
            status.user_id = "@ana:matrix.org".into();
            status.client_attached = true;
        }

        let status = shared.record_logged_out("logged out; press L to log in");

        assert_eq!(status.revision, 8, "must move so readers see the change");
        assert!(!status.connected);
        assert!(status.user_id.is_empty(), "there is no account any more");
        assert!(status.rooms.is_empty(), "and so no rooms either");
        assert_eq!(status.phase, Phase::Error);
        assert!(
            status.client_attached,
            "the TUIs are still attached to the daemon"
        );
        assert_eq!(
            status.warnings,
            vec!["logged out; press L to log in".to_string()],
            "`aura status` must be able to say why"
        );
        assert_eq!(
            shared.published_status(),
            status,
            "memory and file must not disagree"
        );
    }

    #[test]
    fn a_refused_login_does_not_leave_the_encryption_step_behind() {
        // A login attempt reports "preparing encryption" while it builds its
        // client, before the credentials are ever sent. When the attempt is
        // refused and there is no session to fall back on, the status must stop
        // claiming that step: otherwise the welcome screen keeps drawing
        // "preparing encryption…" for an account that never logged in.
        let shared = Shared::default();
        shared.set_step(SyncStep::PreparingEncryption);
        assert_eq!(
            shared.published_status().phase,
            Phase::Syncing,
            "the attempt really does report the step"
        );

        let status = shared.record_logged_out("login failed: M_FORBIDDEN");

        assert_eq!(status.step, SyncStep::Connecting);
        assert_eq!(status.phase, Phase::Error);
        assert!(!status.connected);
    }

    /// A bare [`RoomFacts`] with no history, for cache-shape tests.
    fn fact(room_id: &str) -> RoomFacts {
        RoomFacts {
            room_id: room_id.into(),
            name: None,
            heroes: vec![],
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
            is_space: false,
            unjoined: false,
            parents: vec![],
            unjoined_parents: vec![],
        }
    }

    #[test]
    fn the_fact_cache_is_incremental_and_bound_by_live_rooms() {
        let shared = Shared::default();
        let live = HashSet::from(["!a:matrix.org".to_string(), "!b:matrix.org".to_string()]);
        shared.cache_facts(vec![fact("!a:matrix.org"), fact("!b:matrix.org")], &live);
        assert_eq!(
            shared.facts_snapshot().len(),
            2,
            "a full cache has every room the client knows"
        );

        // "!b:matrix.org" left the account mid-run: the row kept in the cache
        // would otherwise surface a room that is no longer real.
        let smaller = HashSet::from(["!a:matrix.org".to_string()]);
        shared.cache_facts(Vec::new(), &smaller);
        let facts = shared.facts_snapshot();
        assert_eq!(facts.len(), 1);
        assert_eq!(
            facts[0].room_id, "!a:matrix.org",
            "only the surviving room stays cached"
        );
    }

    #[test]
    fn touching_names_rooms_to_refresh_once() {
        // Every sync response touches its rooms; a room that arrives twice in a
        // row must still be refreshed once, not queued twice.
        let shared = Shared::default();
        shared.touch_rooms(["!a:matrix.org".to_string(), "!a:matrix.org".to_string()]);
        let dirty = shared.take_dirty_rooms();
        assert_eq!(
            dirty,
            HashSet::from(["!a:matrix.org".to_string()]),
            "a set deduplicates the names"
        );
        assert!(
            shared.take_dirty_rooms().is_empty(),
            "the second take must not see what the first consumed"
        );
    }

    #[test]
    fn a_full_refresh_is_consumed_by_the_next_publish() {
        // One-shot: a forced rebuild must not leak into the publish after it,
        // or every second publish would re-read the whole account.
        let shared = Shared::default();
        assert!(!shared.take_full_refresh());
        shared.force_full_refresh();
        assert!(shared.take_full_refresh());
        assert!(!shared.take_full_refresh());
    }

    #[test]
    fn status_content_changed_ignores_revision_and_last_sync() {
        // `revision` differs on every rebuild and `last_sync` ticks on its own;
        // neither is something a reader sees, so neither may force a rewrite.
        let previous = Status {
            revision: 3,
            last_sync: 100,
            user_id: "@ana:matrix.org".into(),
            ..Status::default()
        };
        let mut newer = previous.clone();
        newer.revision = 4;
        newer.last_sync = 200;

        assert!(
            !status_content_changed(&newer, &previous),
            "revision and clock drift are not content"
        );

        newer.warnings.push("need to log in again".into());
        assert!(
            status_content_changed(&newer, &previous),
            "a warning a reader can see is content"
        );
        assert!(
            status_content_changed(&previous, &newer),
            "the comparison must be symmetric"
        );
    }
}
