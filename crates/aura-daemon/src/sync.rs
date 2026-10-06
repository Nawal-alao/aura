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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::messages;
use crate::rooms::{self, Activity};
use crate::session::write_status;
use aura_core::{Event, Phase, Status};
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

/// State shared by the sync loop and the status publisher.
#[derive(Debug, Default)]
pub struct Shared {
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
    /// Wakes the publisher when the sync loop observed a change.
    dirty: Notify,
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
}

/// Creates the channel that carries messages to any attached TUI.
///
/// Both halves are returned on purpose: `broadcast` drops events when a sender
/// outlives every receiver, so a server that kept only the sender would deliver
/// nothing at all. The sender goes to the sync loop, the receiver to the socket.
pub fn event_channel() -> (broadcast::Sender<Event>, broadcast::Receiver<Event>) {
    broadcast::channel(EVENT_BUFFER)
}

/// Runs `/sync` forever, publishing status as rooms change.
///
/// A single failed request must not kill the daemon: the point of a background
/// client is outlasting a flaky network. The SDK already retries transient
/// errors internally and only surfaces the errors it could not absorb, so when
/// this call fails we wait and start the loop again rather than exiting.
/// The first sync asks for `full_state` (there is no token yet, so it is the
/// only time it can help); reconnects reuse the stored token and do not repeat
/// that cost. Backoff is capped so a long outage reads as one warning a minute
/// instead of a busy loop.
pub async fn run(
    shared: Arc<Shared>,
    client: Client,
    status_path: PathBuf,
    events: broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    // The publisher outlives this loop: it keeps rewriting status.json
    // (including the honest "offline" during a backoff) for as long as the
    // daemon is trying to reconnect.
    let _publisher = tokio::spawn({
        let shared = Arc::clone(&shared);
        let client = client.clone();
        async move { publish_forever(client, status_path, shared).await }
    });

    let callback = |response: SyncResponse| {
        let shared = Arc::clone(&shared);
        let client = client.clone();
        let events = events.clone();
        async move {
            absorb(&client, &shared, &events, response);
            LoopCtrl::Continue
        }
    };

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
    shared.mark_dirty();

    let mut delay = BACKOFF_INITIAL;
    let mut settings = first;
    loop {
        let result = client.sync_with_callback(settings.clone(), &callback).await;
        let failure = match &result {
            Ok(()) => {
                // A `LoopCtrl::Break` despite a callback that always says
                // Continue; treat a clean stop the same as a failed one and
                // keep talking to the homeserver.
                tracing::warn!("sync loop stopped without an error, reconnecting");
                Some("sync loop stopped".to_string())
            }
            Err(error) => {
                tracing::warn!(%error, "sync stopped, reconnecting");
                // A homeserver rejection names the outage, so the header and
                // `aura status` can say why instead of just "offline".
                Some(format!("{error:#}"))
            }
        };

        // Never leave `connected: true` in the file while nothing is flowing:
        // the retry backoff is an outage, not a live connection. The first
        // failure flips the phase too; later ones keep the same message so an
        // outage is one status rewrite, not one per backoff tick.
        let reason = failure.expect("a sync result is always a failure here");
        if shared.is_connected() || shared.phase() != Phase::Error {
            shared.set_connected(false);
            shared.record_error(reason);
            shared.mark_dirty();
        }

        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(BACKOFF_CAP);
        settings = reconnect.clone();
    }
}

/// First wait between reconnect attempts, doubling up to [`BACKOFF_CAP`].
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// Longest a failed sync delays the next attempt, so a dead account is one log
/// line every half a minute rather than a hot loop against the server.
const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// Folds one sync response into the shared state and wakes the publisher.
fn absorb(
    client: &Client,
    shared: &Shared,
    events: &broadcast::Sender<Event>,
    response: SyncResponse,
) {
    let mut changed = false;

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
    changed |= response
        .rooms
        .joined
        .values()
        .any(|update| state_changed(&update.state));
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

    let live: BTreeSet<String> = response
        .rooms
        .iter_all_room_ids()
        .map(|id| id.to_string())
        .collect();
    shared.forget_missing(&live);

    // A response is proof of connection: flip the flag, mark the phase live and
    // wake the publisher so a successful reconnect republishes a live status.
    // The `!is_connected` half also covers an empty account that never changes
    // anything else.
    if changed || !shared.is_connected() {
        shared.set_connected(true);
        shared.set_phase(Phase::Live);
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
async fn publish_forever(client: Client, path: PathBuf, shared: Arc<Shared>) {
    loop {
        if let Err(error) = publish_once(&client, &path, &shared).await {
            tracing::warn!(%error, "could not publish status");
        }
        shared.wait_dirty().await;
    }
}

/// Builds and writes the current status if it changed.
///
/// A failed write is logged and retried on the next wake rather than killing the
/// loop: the path is fixed at startup, so there is nothing a user could act on
/// from inside the daemon.
pub async fn publish_once(client: &Client, path: &Path, shared: &Shared) -> anyhow::Result<bool> {
    // Cloned rather than held across `await`: a `MutexGuard` is not `Send`, and
    // holding it would serialise every publisher against the store reads below.
    let activity = shared.activity().clone();

    let mut facts = Vec::new();
    for room in client.rooms() {
        facts.push(rooms::collect_facts(&room, &activity).await);
    }

    let mut previous = shared.published();
    let status = rooms::build_status(facts, &previous, now_seconds(), shared.is_connected());
    // The session that actually restored is the source of truth for the
    // account: after a re-login to a different homeserver the status built from
    // `previous` would keep advertising the old ID forever.
    let status = match client.user_id() {
        Some(user_id) => Status {
            user_id: user_id.to_string(),
            ..status
        },
        None => status,
    };

    // An unchanged account must not rewrite the file: the QML widget watches it,
    // and a needless write restarts a render for no reason.
    if status == *previous {
        return Ok(false);
    }

    write_status(path, &status)?;
    *previous = status;
    Ok(true)
}

/// Unix seconds, saturating at 0 if the clock is set before the epoch.
fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use super::{EVENT_BUFFER, Phase, Shared, newest_timestamp, now_seconds, state_changed};
    use matrix_sdk::ruma::MilliSecondsSinceUnixEpoch;
    use matrix_sdk::ruma::UInt;
    use matrix_sdk::ruma::serde::Raw;
    use matrix_sdk::sync::State;

    fn stamp(millis: u64) -> MilliSecondsSinceUnixEpoch {
        MilliSecondsSinceUnixEpoch(UInt::try_from(millis).expect("fits"))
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
}
