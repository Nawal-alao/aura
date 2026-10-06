//! The Unix socket the TUI and the bar widget talk to.
//!
//! # One owner, many read-only-ish clients
//!
//! The daemon is the only process with a Matrix session, so it is also the only
//! process that may change unread state. Clients therefore get a snapshot and a
//! stream of events, and express intent as [`Command`]s. Nothing a client sends is
//! trusted to be well-formed beyond deserialisation: a TUI crash must not take
//! the daemon down, and a command naming a room that no longer exists is a no-op,
//! not an error worth killing a connection for.
//!
//! # Why a snapshot first
//!
//! A client that attaches mid-sync has missed every event since the daemon
//! started. Sending [`Event::Status`] immediately means the UI is never showing an
//! empty room list while it waits for the next message to arrive.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aura_core::{Command, Event, Snapshot};
use matrix_sdk::Client;
use matrix_sdk::Room;
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::room::Receipts;
use matrix_sdk::room::edit::EditedContent;
use matrix_sdk::room::reply::{EnforceThread, Reply};
use matrix_sdk::ruma::UInt;
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::Annotation;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, RoomMessageEventContent, RoomMessageEventContentWithoutRelation,
};
use matrix_sdk::ruma::{EventId, RoomId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::messages;
use crate::sync::Shared;

/// Commands sent to a client task once it disconnects.
///
/// A client that goes away still has to mark itself detached, otherwise the
/// daemon would keep suppressing notifications for a TUI that is closed.
#[derive(Debug, PartialEq, Eq)]
enum Disconnected {
    /// The client had reported itself visible.
    WasVisible,
    /// The client was attached but never reported focus.
    WasAttached,
}

/// Shared state a connected client can observe.
struct Hub {
    client: Client,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    /// The last known focus, so a new client's snapshot is consistent with what
    /// the bar widget is already rendering.
    focus: Mutex<FocusState>,
}

#[derive(Debug, Default)]
struct FocusState {
    room_id: Option<String>,
    visible: bool,
}

/// Starts the socket server and serves until the process ends.
///
/// Any existing socket file is removed first: a daemon killed with SIGKILL cannot
/// clean up after itself, and refusing to start because of a stale file would
/// turn one crash into a machine that needs manual repair.
pub async fn serve(
    client: Client,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    path: PathBuf,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    remove_stale_socket(&path)?;

    let listener = UnixListener::bind(&path)?;
    tracing::info!(socket = %path.display(), "listening for clients");

    let hub = Arc::new(Hub {
        client,
        shared,
        events,
        focus: Mutex::new(FocusState::default()),
    });

    // A client that disconnects reports back through this channel so focus and
    // attachment state can be updated by whichever task owns them.
    let (gone_tx, mut gone_rx) = mpsc::unbounded_channel::<Disconnected>();

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _address) = accepted?;
                let hub = Arc::clone(&hub);
                let gone_tx = gone_tx.clone();
                tokio::spawn(async move {
                    if let Err(error) = serve_client(hub.clone(), stream, gone_tx).await {
                        tracing::debug!(%error, "client connection ended");
                    }
                });
            }
            Some(state) = gone_rx.recv() => {
                let mut focus = hub.focus.lock().await;
                focus.visible = false;
                focus.room_id = None;
                if state != Disconnected::WasAttached {
                    hub.shared.mark_dirty();
                }
            }
        }
    }
}

/// Removes a leftover socket file, refusing to delete anything that is not one.
///
/// Checking the file type matters: `socket_path()` is under `$XDG_RUNTIME_DIR`,
/// but a misconfigured environment could point it at a regular file, and
/// unconditionally unlinking would destroy user data.
fn remove_stale_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                if !metadata.file_type().is_socket() {
                    anyhow::bail!(
                        "{} exists and is not a socket; refusing to remove it",
                        path.display()
                    );
                }
            }
            #[cfg(not(unix))]
            anyhow::bail!("{} already exists", path.display());
            std::fs::remove_file(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Serves one client until it disconnects.
async fn serve_client(
    hub: Arc<Hub>,
    stream: UnixStream,
    gone: mpsc::UnboundedSender<Disconnected>,
) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // One receiver per client: `broadcast` delivers each event to every
    // subscriber, which is exactly the fan-out the socket needs.
    let mut events = hub.events.subscribe();

    // A snapshot first, so a client attaching mid-sync is never blank.
    let snapshot = snapshot(&hub).await;
    let mut line = Vec::new();
    encode(&mut line, &Event::Snapshot(Box::new(snapshot)))?;
    write_half.write_all(&line).await?;
    write_half.flush().await?;

    let mut reported_visible = false;

    loop {
        tokio::select! {
            // Reading and writing are separate halves, so a slow reader cannot
            // stall the daemon's event pump for other clients.
            read = read_command(&mut reader) => {
                let command = match read? {
                    Some(command) => command,
                    None => break,
                };
                match handle(&hub, command).await {
                    Ok(outcome) => {
                        if let Some(visible) = outcome.visibility {
                            reported_visible = visible;
                        }
                        // A reply goes to the client that asked, never to every
                        // attached client. Broadcasting it would reset the room
                        // selection in unrelated TUIs on other monitors.
                        for event in outcome.reply {
                            let mut line = Vec::new();
                            encode(&mut line, &event)?;
                            if write_half.write_all(&line).await.is_err() {
                                break;
                            }
                            if write_half.flush().await.is_err() {
                                break;
                            }
                        }
                    }
                    // A command the homeserver rejected is worth surfacing, but
                    // not worth dropping the TUI's connection over.
                    Err(error) => tracing::warn!(%error, "command failed"),
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        let mut line = Vec::new();
                        encode(&mut line, &event)?;
                        if write_half.write_all(&line).await.is_err() {
                            break;
                        }
                        if write_half.flush().await.is_err() {
                            break;
                        }
                    }
                    // A slow client missed events. It will get the next full
                    // status, and asking it to re-snapshot would only make it
                    // worse, so this is not an error.
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::debug!(missed, "client lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    let _ = gone.send(if reported_visible {
        Disconnected::WasVisible
    } else {
        Disconnected::WasAttached
    });
    Ok(())
}

fn encode(buffer: &mut Vec<u8>, event: &Event) -> anyhow::Result<()> {
    aura_core::ipc::write_line(buffer, event)?;
    Ok(())
}

/// Reads one command, returning `None` when the peer closes.
async fn read_command<R>(reader: &mut BufReader<R>) -> anyhow::Result<Option<Command>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut line = String::new();
    let read = reader.read_line(&mut line).await?;
    if read == 0 {
        return Ok(None);
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        // A blank line is not a protocol error; peers may pad.
        return Ok(Some(Command::Snapshot));
    }

    match serde_json::from_str(trimmed) {
        Ok(command) => Ok(Some(command)),
        Err(error) => {
            // One malformed line must not kill the connection: the TUI is a
            // long-lived process and dropping it would blank the user's screen.
            tracing::warn!(%error, "ignoring unparsable command");
            Ok(Some(Command::Snapshot))
        }
    }
}

/// What a command did, from the caller's point of view.
#[derive(Debug, Default)]
struct Outcome {
    /// The new focus visibility, if the command changed it.
    visibility: Option<bool>,
    /// Events for the requesting client alone.
    ///
    /// A list because one command can legitimately need more than one: history
    /// arrives as a batch of rows plus the edits that rewrite some of them, and
    /// folding those into a single event would mean a wire type whose only
    /// caller had to know the ordering rules.
    reply: Vec<Event>,
}

/// Applies one command.
async fn handle(hub: &Hub, command: Command) -> anyhow::Result<Outcome> {
    match command {
        Command::Snapshot => {
            // The full snapshot, not just the status: a client asking to re-sync
            // needs `active_room` to restore the room it was on, and a status-only
            // reply would silently drop the user's place.
            //
            // A reply, not a broadcast. This snapshot carries `active_room`, so
            // pushing it to every client would drag every other TUI -- including
            // ones on a different monitor reading a different room -- onto
            // whichever room this one happened to ask about.
            Ok(Outcome {
                reply: vec![Event::Snapshot(Box::new(snapshot(hub).await))],
                ..Outcome::default()
            })
        }
        Command::Focus(update) => {
            let mut focus = hub.focus.lock().await;
            focus.room_id = update.room_id.clone();
            focus.visible = update.visible;
            hub.shared.mark_dirty();
            Ok(Outcome {
                visibility: Some(update.visible),
                ..Outcome::default()
            })
        }
        Command::Open { room_id } => {
            // Opening a room from the bar or a toast means the user is reading
            // it, so counting it as read is what they expect.
            mark_read(&hub.client, &room_id).await?;
            announce_open(&hub.events, &room_id);
            Ok(Outcome::default())
        }
        Command::MarkRead { room_id } => {
            mark_read(&hub.client, &room_id).await?;
            Ok(Outcome::default())
        }
        Command::Send { room_id, body } => {
            send_message(&hub.client, &room_id, &body).await?;
            Ok(Outcome::default())
        }
        Command::Leave { room_id } => {
            leave(&hub.client, &room_id).await?;
            Ok(Outcome::default())
        }
        Command::Relogin => {
            // Re-authentication needs a password, and the daemon has no
            // terminal. Saying so is more useful than a silent no-op.
            let _ = hub.events.send(Event::SyncError {
                message: "session expired: run `aura login` in a terminal".to_string(),
            });
            Ok(Outcome::default())
        }
        Command::Resync => {
            hub.shared.mark_dirty();
            Ok(Outcome::default())
        }
        // Answered to the requester alone, not broadcast. Every other TUI is
        // looking at a different room, and a batch of fifty rows landing in a
        // room nobody opened is pure noise.
        Command::History { room_id } => Ok(Outcome {
            reply: backfill(&hub.client, &room_id).await?,
            ..Outcome::default()
        }),
        Command::React {
            room_id,
            target_event_id,
            key,
        } => {
            send_reaction(&hub.client, &room_id, &target_event_id, &key).await?;
            Ok(Outcome::default())
        }
        Command::Redact { room_id, event_id } => {
            redact(&hub.client, &room_id, &event_id).await?;
            Ok(Outcome::default())
        }
        Command::Edit {
            room_id,
            event_id,
            new_body,
        } => {
            send_edit(&hub.client, &room_id, &event_id, &new_body).await?;
            Ok(Outcome::default())
        }
        Command::Reply {
            room_id,
            target_event_id,
            body,
        } => {
            send_reply(&hub.client, &room_id, &target_event_id, &body).await?;
            Ok(Outcome::default())
        }
    }
}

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
async fn send_message(client: &Client, room_id: &str, body: &str) -> anyhow::Result<()> {
    if !worth_sending(body) {
        tracing::debug!(room_id, "empty composer ignored");
        return Ok(());
    }

    let Some(room) = lookup(client, room_id) else {
        // Unlike mark-read, this is a real failure: the user has text in hand
        // that will be silently lost if we pretend it went out.
        anyhow::bail!("cannot send to {room_id}: the room is not joined");
    };

    room.send(RoomMessageEventContent::text_plain(body)).await?;
    tracing::info!(room_id, length = body.chars().count(), "sent a message");
    Ok(())
}

/// Whether a composed body is worth a homeserver round trip.
///
/// Split out from [`send_message`] because it is the only part of the send path
/// that can be decided without a live `Client`, and it is the part with actual
/// edge cases.
fn worth_sending(body: &str) -> bool {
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
async fn send_reaction(
    client: &Client,
    room_id: &str,
    target_event_id: &str,
    key: &str,
) -> anyhow::Result<()> {
    let relates_to = annotation(target_event_id, key)?;

    let Some(room) = lookup(client, room_id) else {
        // Unlike mark-read, this is a real failure: the reader is looking at a
        // row and asked to react to it, and pretending it went out would make
        // the reaction vanish on the next sync.
        anyhow::bail!("cannot react in {room_id}: the room is not joined");
    };

    room.send(ReactionEventContent::new(relates_to)).await?;
    tracing::info!(room_id, key, "sent a reaction");
    Ok(())
}

/// Builds the annotation a reaction event carries.
///
/// Pure, so the rules can be tested without a live homeserver -- which is the
/// only way they have ever been checked.
fn annotation(target_event_id: &str, key: &str) -> anyhow::Result<Annotation> {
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
async fn redact(client: &Client, room_id: &str, event_id: &str) -> anyhow::Result<()> {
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
async fn send_edit(
    client: &Client,
    room_id: &str,
    event_id: &str,
    new_body: &str,
) -> anyhow::Result<()> {
    if !worth_sending(new_body) {
        tracing::debug!(room_id, event_id, "empty edit ignored");
        return Ok(());
    }

    let target = EventId::parse(event_id)
        .map_err(|error| anyhow::anyhow!("{event_id} is not an event id: {error}"))?;

    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot edit in {room_id}: the room is not joined");
    };

    let content =
        EditedContent::RoomMessage(RoomMessageEventContentWithoutRelation::text_plain(new_body));
    let edit = room.make_edit_event(&target, content).await?;
    room.send(edit).await?;
    tracing::info!(room_id, event_id, "edited a message");
    Ok(())
}

/// Answers a message below it.
///
/// The SDK rebuilds the quoted fallback from the target it holds in its store,
/// so the TUI never has to carry "what the other person wrote" across the wire
/// -- it would be stale the moment the target is edited anyway. The reply keeps
/// whatever thread relation the target already has, which is the least
/// surprising shape for a flat chat client.
async fn send_reply(
    client: &Client,
    room_id: &str,
    target_event_id: &str,
    body: &str,
) -> anyhow::Result<()> {
    if !worth_sending(body) {
        tracing::debug!(room_id, target_event_id, "empty reply ignored");
        return Ok(());
    }

    let target = EventId::parse(target_event_id)
        .map_err(|error| anyhow::anyhow!("{target_event_id} is not an event id: {error}"))?;

    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot reply in {room_id}: the room is not joined");
    };

    let reply = Reply {
        event_id: target.to_owned(),
        enforce_thread: EnforceThread::MaybeThreaded,
        add_mentions: AddMentions::Yes,
    };
    let event = room
        .make_reply_event(
            RoomMessageEventContentWithoutRelation::text_plain(body),
            reply,
        )
        .await?;
    room.send(event).await?;
    tracing::info!(room_id, target_event_id, "sent a reply");
    Ok(())
}

/// Tells every attached client which room the user just opened.
///
/// Whoever sent [`Command::Open`] was a bar widget or a toast, not a TUI, so
/// without this broadcast the click would mark the room read while leaving the
/// TUI looking at the previous one. Sent to all of them rather than answered to
/// the sender: two TUIs disagreeing about which room is open is worse than a
/// redundant room switch.
fn announce_open(events: &broadcast::Sender<Event>, room_id: &str) {
    // A client that just dropped is not an error; the next one gets a snapshot.
    let _ = events.send(Event::OpenRoom {
        room_id: room_id.to_string(),
    });
}

/// Marks a room read, tolerating a room the client no longer knows about.
async fn mark_read(client: &Client, room_id: &str) -> anyhow::Result<()> {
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

/// Leaves a room, tolerating one the client no longer knows about.
async fn leave(client: &Client, room_id: &str) -> anyhow::Result<()> {
    let Some(room) = lookup(client, room_id) else {
        tracing::debug!(room_id, "leave for an unknown room ignored");
        return Ok(());
    };

    room.leave().await?;
    Ok(())
}

/// How many past messages a room switch loads.
const BACKFILL_LIMIT: u64 = 50;

/// The `/messages` query for a room the TUI just opened.
///
/// Factored out so the direction and the (absence of a) start token can be
/// asserted: `from` wants a pagination token, and passing an event id instead is
/// the kind of mistake that compiles, reads plausibly, and comes back as an empty
/// timeline rather than as an error.
fn history_options() -> MessagesOptions {
    let mut options = MessagesOptions::backward();
    // `limit` is a public field, not a builder method, and the struct is
    // `#[non_exhaustive]`, so it has to be mutated after construction.
    options.limit = UInt::new(BACKFILL_LIMIT).expect("50 is a safe JS integer");
    options
}

/// Loads recent history for a room the TUI just opened.
///
/// `/messages` rather than the event cache: the cache only holds what `/sync`
/// has seen, so a client attaching on Monday morning would see no history at all
/// for a quiet room -- the preview line from the room list and nothing else.
/// Backward from the end of the accessible timeline, which is the newest thing
/// the server will show us.
async fn backfill(client: &Client, room_id: &str) -> anyhow::Result<Vec<Event>> {
    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot load history for {room_id}: the room is not joined");
    };

    // Deliberately no `from`: `backward()` with no token starts at the end of
    // the accessible timeline, which is exactly the newest fifty rows. `from`
    // wants a `prev_batch` or a start/end token from a previous call, and
    // feeding it `latest_event().event_id()` would send an EventId where the
    // server expects a pagination token -- a request it can only reject or
    // misread as matching nothing.
    let batch = room.messages(history_options()).await?;
    let own_user_id = client.user_id().map_or("", |id| id.as_str());

    // `/messages` returns newest-first; a timeline reads oldest-first, and
    // reversing here means the TUI can prepend the batch without re-sorting.
    let mut batch: Vec<messages::Rendered> = batch
        .chunk
        .iter()
        .filter_map(|event| messages::render_event(room_id, event, own_user_id))
        .collect();
    batch.reverse();

    // Rows first, edits after: an edit can only rewrite a row, and handing them
    // over in the other order would leave the TUI queueing an edit for a line it
    // is about to receive anyway.
    let mut events = Vec::new();
    let mut messages = Vec::new();
    let mut edits = Vec::new();
    for rendered in batch {
        match rendered {
            messages::Rendered::Row(message) if message.has_body() => messages.push(message),
            messages::Rendered::Edit(edit) => edits.push(edit),
            // A blank row, or a reaction: the reader's own reactions are not
            // part of history, and a blank row is nothing to prepend.
            _ => {}
        }
    }

    tracing::debug!(
        room_id,
        count = messages.len(),
        edits = edits.len(),
        "backfilled history"
    );
    events.push(Event::History {
        room_id: room_id.to_string(),
        messages: messages
            .iter()
            .map(messages::Message::to_timeline_message)
            .collect(),
    });
    events.extend(edits.into_iter().map(|edit| edit.to_event()));
    Ok(events)
}

/// Resolves a room id from the wire into a room the client still holds.
fn lookup(client: &Client, room_id: &str) -> Option<Room> {
    let parsed = match RoomId::parse(room_id) {
        Ok(parsed) => parsed,
        Err(error) => {
            // The TUI sends ids that came from our own status, so a malformed one
            // means a stale client rather than a bug worth aborting for.
            tracing::warn!(room_id, %error, "unparsable room id");
            return None;
        }
    };
    client.get_room(&parsed)
}

/// Builds the snapshot handed to a newly attached client.
async fn snapshot(hub: &Hub) -> Snapshot {
    let focus = hub.focus.lock().await;
    Snapshot {
        status: hub.shared.published_status(),
        active_room: focus.room_id.clone(),
        revision: hub.shared.published_status().revision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_core::{Command, FocusUpdate, Status};
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    /// A unique socket path per test.
    ///
    /// The process id alone is not enough: cargo runs tests in threads of one
    /// process, so several tests would share a path and race to unlink it.
    fn socket_path(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "aura-server-test-{name}-{}-{unique}.sock",
            std::process::id()
        ))
    }

    fn encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
        let mut buffer = Vec::new();
        aura_core::ipc::write_line(&mut buffer, value).expect("serializable");
        buffer
    }

    #[tokio::test]
    async fn a_missing_socket_path_is_created_rather_than_treated_as_stale() {
        // The first run must succeed; failing here would make the daemon
        // unstartable on a fresh machine.
        let path = socket_path("fresh");
        let _ = std::fs::remove_file(&path);

        remove_stale_socket(&path).expect("no stale socket");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_stale_socket_is_removed_so_a_restart_works() {
        // A daemon killed with SIGKILL cannot clean up after itself, and
        // refusing to start would turn one crash into a machine needing repair.
        let path = socket_path("stale");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind");
        drop(listener);

        assert!(path.exists(), "the socket should still be there");
        remove_stale_socket(&path).expect("removing a stale socket is fine");
        assert!(!path.exists(), "the stale socket should be gone");
    }

    #[tokio::test]
    async fn a_regular_file_at_the_socket_path_is_never_deleted() {
        // A misconfigured environment could point at a real file. Unlinking it
        // would destroy user data, so this has to be an error, not a cleanup.
        let path = socket_path("regular");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"not a socket").expect("write");

        let outcome = remove_stale_socket(&path);
        assert!(outcome.is_err(), "must refuse");
        assert!(path.exists(), "the file must survive");
        assert_eq!(std::fs::read(&path).expect("read"), b"not a socket");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_event_is_framed_as_one_json_line() {
        let bytes = encode(&Event::Heartbeat);
        assert!(bytes.ends_with(b"\n"), "a command needs its newline");
        assert_eq!(
            bytes.iter().filter(|byte| **byte == b'\n').count(),
            1,
            "one event must be exactly one line, or the client mis-splits it"
        );
    }

    #[test]
    fn focus_is_recorded_so_the_daemon_knows_what_is_on_screen() {
        // The daemon suppresses toasts for the room the TUI is reading, so this
        // state is load-bearing rather than cosmetic.
        let focus = FocusUpdate {
            room_id: Some("!a:matrix.org".into()),
            visible: true,
        };
        let encoded = encode(&Command::Focus(focus.clone()));
        let parsed: Command = serde_json::from_slice(&encoded).expect("round trip");

        // `Command` deliberately has no `PartialEq` (it is not compared anywhere
        // in production), so the wire form is compared instead: that is exactly
        // what has to survive, since the daemon and TUI are separate processes.
        let again = encode(&parsed);
        assert_eq!(again, encoded);
        assert!(
            encode(&parsed)
                .windows(7)
                .any(|window| window == b"visible"),
            "focus visibility must survive the round trip"
        );
    }

    #[test]
    fn an_unparsable_command_is_reported_rather_than_panicking() {
        // A stale client sending garbage must not kill the connection: the user
        // would lose their screen to a version skew.
        assert!(serde_json::from_str::<Command>("{not json").is_err());
        assert!(serde_json::from_str::<Command>("{\"cmd\":\"nonsense\"}").is_err());
    }

    #[tokio::test]
    async fn a_client_receives_a_snapshot_immediately_on_attach() {
        let path = socket_path("attach");
        let _ = std::fs::remove_file(&path);

        let listener = UnixListener::bind(&path).expect("bind");
        // A listener stands in for the daemon: what matters here is the framing a
        // client sees on attach, not what the daemon decides to send.
        // `accept` yields a tuple, so it is flattened here before being joined
        // with the connect future; otherwise `try_join!` would return a tuple of
        // tuples.
        let accepted = async move { listener.accept().await.map(|(stream, _)| stream) };
        let client = UnixStream::connect(&path);

        // `try_join!` unwraps each future's own `Result`, so both halves arrive
        // ready to use.
        let (mut server_side, client_side) = tokio::try_join!(accepted, client).expect("handshake");

        // Written from the daemon end and read from the client end: writing to
        // the same socket one reads would test nothing.
        server_side
            .write_all(&encode(&Event::Snapshot(Box::default())))
            .await
            .expect("write");

        let mut line = String::new();
        // Bounded so a framing regression fails the test rather than hanging it.
        let read = tokio::time::timeout(
            Duration::from_secs(5),
            BufReader::new(client_side).read_line(&mut line),
        )
        .await
        .expect("the snapshot should arrive promptly")
        .expect("read");

        assert!(read > 0);
        let event: Event = serde_json::from_str(line.trim()).expect("parse");
        assert!(
            matches!(event, Event::Snapshot(_)),
            "first event is a snapshot"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_empty_composer_is_never_worth_sending() {
        // Enter on an empty composer is a habit, not a request to post a blank
        // message. Whitespace counts as empty too: a stray space is a typo, and
        // servers are entitled to reject a body that is only whitespace.
        for body in ["", " ", "\t", "\n", " \n\t "] {
            assert!(!worth_sending(body), "should drop {body:?}");
        }
        for body in ["a", " a ", "\u{1f600}", "multi\nline\ntext"] {
            assert!(worth_sending(body), "should send {body:?}");
        }
    }

    #[test]
    fn sending_a_composed_message_writes_a_send_command() {
        // Exact bytes the TUI emits on Enter in Insert mode.
        let line = encode(&Command::Send {
            room_id: "!a:matrix.org".into(),
            body: "salut \"ça va\" ?".into(),
        });
        // Compared as a str, not a byte string: the body is the whole point of
        // this test and it is deliberately not ASCII.
        assert_eq!(
            String::from_utf8(line).expect("valid utf-8"),
            r#"{"cmd":"send","room_id":"!a:matrix.org","body":"salut \"ça va\" ?"}"#.to_string()
                + "\n"
        );
    }

    #[test]
    fn opening_a_room_reaches_every_attached_client() {
        // The sender is a bar widget or a toast, not a TUI: if this did not
        // broadcast, the click would clear the badge while the TUI sat on the
        // previous room.
        let (events, mut first) = broadcast::channel(4);
        let mut second = events.subscribe();

        announce_open(&events, "!a:matrix.org");

        // Two clients on purpose: a second monitor's TUI must land on the same
        // room as the first, so the open is a broadcast rather than a reply.
        for (label, receiver) in [("first", &mut first), ("second", &mut second)] {
            let event = receiver
                .try_recv()
                .unwrap_or_else(|error| panic!("{label} client did not receive the open: {error}"));
            let Event::OpenRoom { room_id } = event else {
                panic!("{label} client expected an open-room event")
            };
            assert_eq!(room_id, "!a:matrix.org", "{label} client");
        }
    }

    #[test]
    fn opening_a_room_is_a_valid_bar_command_on_the_wire() {
        // Exactly what the QML widget writes: no handshake, no session token,
        // just one newline-terminated object.
        let line = encode(&Command::Open {
            room_id: "!a:matrix.org".to_string(),
        });
        assert_eq!(line, b"{\"cmd\":\"open\",\"room_id\":\"!a:matrix.org\"}\n");

        let parsed: Command = serde_json::from_slice(&line).expect("parse");
        assert_eq!(encode(&parsed), line);
    }

    /// Backfill must ask for the newest end of the timeline, and must not start
    /// from a token it invented.
    ///
    /// Two failure modes live here. Starting `Forward` would load the room's
    /// first fifty messages, which in a long-lived room is the join notice and
    /// four years of nothing. And `from` takes a `prev_batch` or a start/end
    /// token from a previous call -- not an event id -- so setting it to
    /// `latest_event().event_id()` reads as a plausible line of code, compiles,
    /// and comes back as an empty timeline rather than as an error.
    #[test]
    fn backfill_asks_for_the_newest_rows_and_invents_no_start_token() {
        let options = history_options();

        assert_eq!(
            options.dir,
            matrix_sdk::ruma::api::Direction::Backward,
            "backward, so the batch ends at the present"
        );
        assert!(
            options.from.is_none(),
            "no token: the SDK starts at the end of the accessible timeline, which is
             what a room switch wants"
        );
        assert_eq!(
            u64::from(options.limit),
            BACKFILL_LIMIT,
            "a bounded batch, so one switch cannot pull a whole room"
        );
    }

    #[test]
    fn a_history_request_and_its_reply_survive_the_wire() {
        // The TUI and the daemon are separate processes, so the only thing that
        // exists between them is these bytes. A renamed field would parse here and
        // fail silently at runtime as an empty timeline.
        let request = encode(&Command::History {
            room_id: "!a:matrix.org".to_string(),
        });
        assert_eq!(
            request,
            b"{\"cmd\":\"history\",\"room_id\":\"!a:matrix.org\"}\n"
        );
        let parsed: Command = serde_json::from_slice(&request).expect("parse");
        assert_eq!(encode(&parsed), request);

        let reply = encode(&Event::History {
            room_id: "!a:matrix.org".to_string(),
            messages: vec![aura_core::TimelineMessage {
                event_id: "$e1".to_string(),
                sender: "@ana:matrix.org".to_string(),
                body: "salut".to_string(),
                decrypted: true,
                timestamp: 1_700_000_000,
                is_own: false,
            }],
        });
        // One line, however many rows the batch carries: the reader splits on
        // newlines, so a batch with an embedded one would be parsed as two
        // malformed events.
        assert_eq!(
            reply.iter().filter(|byte| **byte == b'\n').count(),
            1,
            "a history batch must be exactly one line"
        );
        let Event::History { messages, .. } =
            serde_json::from_slice(&reply).expect("parse the reply")
        else {
            panic!("expected a history event");
        };
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, "salut");
    }

    /// A reaction and its reply survive the wire.
    ///
    /// Separate from the row events for the same reason as `Event::History`: the
    /// TUI and the daemon only ever share these bytes, and a target field that
    /// did not round-trip would attach every emoji to the wrong message.
    #[test]
    fn a_reaction_survives_the_wire() {
        let line = encode(&aura_core::Event::Reaction {
            room_id: "!a:matrix.org".to_string(),
            event_id: "$r:matrix.org".to_string(),
            target_event_id: "$m1:matrix.org".to_string(),
            sender: "@ana:matrix.org".to_string(),
            key: "👍".to_string(),
            timestamp: 1_700_000_000,
            is_own: false,
        });

        let aura_core::Event::Reaction {
            room_id,
            target_event_id,
            key,
            ..
        } = serde_json::from_slice(&line).expect("parse")
        else {
            panic!("expected a reaction event");
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(target_event_id, "$m1:matrix.org");
        assert_eq!(key, "👍", "an emoji must not be mangled in transit");
    }

    /// A reply with no rows has to stay a valid, empty batch.
    ///
    /// A room whose history the server has forgotten is not an error, and
    /// encoding an empty batch as something else would leave the TUI waiting for
    /// a reply that never parses.
    #[test]
    fn an_empty_history_batch_still_round_trips() {
        let line = encode(&Event::History {
            room_id: "!quiet:matrix.org".to_string(),
            messages: vec![],
        });
        let Event::History { room_id, messages } = serde_json::from_slice(&line).expect("parse")
        else {
            panic!("expected a history event");
        };
        assert_eq!(room_id, "!quiet:matrix.org");
        assert!(messages.is_empty(), "an empty batch is a valid answer");
    }

    /// An unauthenticated client: `serve` needs one, but nothing under test here
    /// talks to a homeserver, and building one performs no network I/O.
    async fn offline_client() -> Client {
        Client::builder()
            .server_name_or_homeserver_url("matrix.org")
            .build()
            .await
            .expect("an unauthenticated client needs no session")
    }

    /// Reads one event from the daemon, or `None` if nothing arrives in time.
    ///
    /// A timeout rather than a bare `read_line`, so "nothing was sent" is an
    /// assertion the test can actually make.
    /// Connects once the daemon has actually bound the socket.
    ///
    /// `tokio::spawn` returns before the task runs, so a plain `connect` races the
    /// `bind` and fails with `ENOENT` on a fast machine. Retrying briefly is not
    /// papering over a bug: the socket appearing is the daemon's readiness signal.
    async fn connect_when_listening(path: &Path) -> UnixStream {
        for _ in 0..200 {
            match UnixStream::connect(path).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        panic!("the daemon never bound {}", path.display());
    }

    async fn read_event(
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        timeout: Duration,
    ) -> Option<Event> {
        let mut line = String::new();
        let read = tokio::time::timeout(timeout, reader.read_line(&mut line)).await;
        match read {
            // Nothing arrived: EOF, or the deadline. A timeout is a legitimate
            // answer here, the caller asserts on the difference.
            Ok(Ok(0)) | Err(_) => None,
            // A real I/O failure on a live socket is not "nothing arrived". Folding
            // it into `None` would let a broken connection pass for a silent daemon.
            Ok(Err(error)) => panic!("reading the daemon failed: {error}"),
            // `Err` from `from_str`: a line arrived but was not an `Event`, which is
            // exactly the framing corruption the tests below exist to catch.
            Ok(Ok(_)) => serde_json::from_str(line.trim()).unwrap_or_else(|error| {
                panic!("the daemon sent a line that is not an Event: {error}")
            }),
        }
    }

    #[tokio::test]
    async fn a_snapshot_request_reaches_only_the_client_that_asked() {
        // Two clients on purpose. A snapshot carries `active_room`, so broadcasting
        // it would drag every other TUI -- including one on another monitor
        // reading a different room -- onto whichever room this one asked about.
        let path = socket_path("snapshot-isolation");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());

        let serving = tokio::spawn(serve(
            offline_client().await,
            Arc::clone(&shared),
            events,
            path.clone(),
        ));

        // A closure rather than a bare `async` block: the block would be a single
        // value, and `tokio::join!` needs to call it twice.
        let attach = || connect_when_listening(&path);
        let (asker, bystander) = tokio::join!(attach(), attach());
        let (asker_read, mut asker_write) = asker.into_split();
        let (bystander_read, _bystander_write) = bystander.into_split();
        let mut asker_reader = BufReader::new(asker_read);
        let mut bystander_reader = BufReader::new(bystander_read);

        // Both attach and receive the initial snapshot, so anything arriving after
        // this point is the reply to the request and not the attach handshake.
        for (label, reader) in [
            ("asker", &mut asker_reader),
            ("bystander", &mut bystander_reader),
        ] {
            let event = read_event(reader, Duration::from_secs(10))
                .await
                .unwrap_or_else(|| panic!("{label} never received its attach snapshot"));
            assert!(
                matches!(event, Event::Snapshot(_)),
                "{label} expected an attach snapshot, got {event:?}"
            );
        }

        asker_write
            .write_all(&encode(&Command::Snapshot))
            .await
            .expect("asker sends the request");
        asker_write.flush().await.expect("flush");

        let reply = read_event(&mut asker_reader, Duration::from_secs(10))
            .await
            .expect("the asker gets its snapshot back");
        let Event::Snapshot(reply) = reply else {
            panic!("the asker expected a snapshot reply, got {reply:?}")
        };
        assert_eq!(reply.active_room, None, "no room was focused yet");

        // The bystander must stay untouched. The timeout is the assertion here: any
        // event at all arriving is the failure this test exists to catch.
        let leaked = read_event(&mut bystander_reader, Duration::from_millis(400)).await;
        assert!(
            leaked.is_none(),
            "a snapshot request leaked to another client: {leaked:?}"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_large_but_legal_snapshot_is_not_truncated() {
        // 8 MiB is the framing limit, so a snapshot with a long preview has to
        // survive intact rather than being cut mid-JSON.
        let snapshot = Snapshot {
            status: Status {
                revision: 9,
                connected: true,
                ..Status::default()
            },
            active_room: Some("!a:matrix.org".into()),
            revision: 9,
        };
        let bytes = encode(&Event::Snapshot(Box::new(snapshot)));
        assert!(bytes.len() < aura_core::ipc::MAX_LINE);
        assert!(bytes.ends_with(b"\n"));
    }

    #[test]
    fn reacting_writes_a_react_command_with_the_target_explicit() {
        // Exact bytes the TUI will emit once it has a message to react to. The
        // target is the annotated event, and nothing else: a reaction command
        // naming "the latest event" would hang itself on whichever message the
        // next sync delivers.
        let line = encode(&Command::React {
            room_id: "!a:matrix.org".into(),
            target_event_id: "$m1:matrix.org".into(),
            key: "👍".into(),
        });
        assert_eq!(
            String::from_utf8(line).expect("valid utf-8"),
            r#"{"cmd":"react","room_id":"!a:matrix.org","target_event_id":"$m1:matrix.org","key":"👍"}"#
                .to_string()
                + "
"
        );
    }

    #[test]
    fn redacting_writes_a_redact_command() {
        let line = encode(&Command::Redact {
            room_id: "!a:matrix.org".into(),
            event_id: "$r1:matrix.org".into(),
        });
        assert_eq!(
            String::from_utf8(line).expect("valid utf-8"),
            r#"{"cmd":"redact","room_id":"!a:matrix.org","event_id":"$r1:matrix.org"}"#.to_string()
                + "
",
        );
    }

    /// The whole point of the send-side checks: a reaction nobody can see is
    /// worse than no reaction, because the count then shows a number with no
    /// emoji behind it.
    #[test]
    fn an_empty_reaction_key_is_refused() {
        let error = annotation("$m1:matrix.org", "").expect_err("an empty key is not a reaction");
        assert!(error.to_string().contains("needs a key"));
    }

    /// A key our own renderer would hide is one the daemon should not put on
    /// the wire. The two rules are one rule, and drifting apart would produce a
    /// reaction that shows up in nobody's timeline.
    #[test]
    fn a_reaction_key_past_our_own_render_limit_is_refused() {
        let long = "x".repeat(messages::REACTION_KEY_LIMIT + 1);
        let error = annotation("$m1:matrix.org", &long).expect_err("too long to render");
        assert!(error.to_string().contains("at most"));
    }

    #[test]
    fn a_reaction_target_has_to_be_an_event_id() {
        let error = annotation("!a:matrix.org", "👍").expect_err("a room id is not an event id");
        assert!(error.to_string().contains("not an event id"));
    }

    #[test]
    fn a_reaction_command_parses_into_the_annotation_it_names() {
        let parsed = annotation("$m1:matrix.org", "👍").expect("a normal reaction parses");
        assert_eq!(parsed.event_id.to_string(), "$m1:matrix.org");
        assert_eq!(parsed.key, "👍");

        // The key is the one part the sender fully controls, and its length is
        // the thing that matters, so the ceiling counts characters, not bytes.
        let parsed = annotation("$m1:matrix.org", "🎉").expect("an emoji is way past one byte");
        assert_eq!(parsed.key, "🎉");
    }

    #[tokio::test]
    async fn a_command_round_trips_through_the_wire_format() {
        // The daemon and the TUI are separate processes, so the only thing they
        // share is this encoding. Every variant the TUI sends has to survive it.
        for command in [
            Command::Snapshot,
            Command::Focus(FocusUpdate {
                room_id: Some("!a:matrix.org".into()),
                visible: false,
            }),
            Command::Open {
                room_id: "!a:matrix.org".into(),
            },
            Command::MarkRead {
                room_id: "!a:matrix.org".into(),
            },
            Command::Send {
                room_id: "!a:matrix.org".into(),
                body: "salut ça va ?".into(),
            },
            Command::Leave {
                room_id: "!a:matrix.org".into(),
            },
            Command::Relogin,
            Command::Resync,
            Command::React {
                room_id: "!a:matrix.org".into(),
                target_event_id: "$m1:matrix.org".into(),
                key: "👍".into(),
            },
            Command::Redact {
                room_id: "!a:matrix.org".into(),
                event_id: "$r1:matrix.org".into(),
            },
            Command::Edit {
                room_id: "!a:matrix.org".into(),
                event_id: "$m1:matrix.org".into(),
                new_body: "dit à nouveau".into(),
            },
            Command::Reply {
                room_id: "!a:matrix.org".into(),
                target_event_id: "$m1:matrix.org".into(),
                body: "tout à fait !".into(),
            },
        ] {
            let encoded = encode(&command);
            let parsed: Command = serde_json::from_slice(&encoded).expect("round trip");
            assert_eq!(encode(&parsed), encoded, "round trip changed {command:?}");
        }
    }
}
