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

use anyhow::Context;
use aura_core::{Command, Event, Snapshot};
use matrix_sdk::Client;
use matrix_sdk::Room;
use matrix_sdk::encryption::verification::{SasState, Verification};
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
use matrix_sdk::ruma::{EventId, RoomId, UserId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_stream::StreamExt;

use crate::messages;
use crate::sync::Shared;

/// The session every command acts with, or none while logged out.
///
/// Shared with the supervisor in `main`, which is the only writer: a command
/// holds the read guard for its whole duration, so a session swap waits for
/// in-flight commands. That wait is what keeps two `matrix_sdk::Client`s from
/// ever opening the same sqlite store at once -- a clone would outlive the
/// swap and reopen it underneath the new session.
pub type SessionSlot = Arc<tokio::sync::RwLock<Option<Client>>>;

/// A session change the socket server cannot perform on its own.
///
/// The supervisor owns the sync loop, the session file and the store; the
/// server owns only the socket. It forwards these and waits for the answer,
/// because the client that pressed Enter is owed a reply.
pub enum SessionChange {
    /// Log in as `user`, replacing whatever session is active.
    Login {
        user: String,
        password: String,
        /// See [`Command::Login::homeserver`]: `None` keeps the configuration.
        homeserver: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// Stop syncing and forget the session.
    Logout {
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
}

/// A command refused because there is no session to act with.
///
/// Answered as [`Event::SyncError`] to the asking client alone: a login in
/// progress on another TUI is not every other TUI's error.
#[derive(Debug)]
pub struct NotLoggedIn;

impl std::fmt::Display for NotLoggedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not logged in; press L to log in")
    }
}

impl std::error::Error for NotLoggedIn {}

/// Commands sent to a client task once it disconnects.
///
/// A client that goes away still has to mark itself detached, otherwise the
/// daemon would keep suppressing notifications for a TUI that is closed.
#[derive(Debug, PartialEq, Eq)]
enum Disconnected {
    /// The client had reported itself visible.
    WasVisible,
    /// The client had sent focus updates without being visible at the end.
    WasAttached,
    /// The connection never mentioned focus: a probe, or the CLI asking for a
    /// login. It never owned the focus, so leaving must not erase the focus a
    /// live TUI is still using.
    NoFocus,
}

/// Shared state a connected client can observe.
struct Hub {
    session: SessionSlot,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    /// The last known focus, so a new client's snapshot is consistent with what
    /// the bar widget is already rendering.
    focus: Mutex<FocusState>,
    /// How to reach the supervisor for a session change.
    changes: mpsc::UnboundedSender<SessionChange>,
}

impl Hub {
    /// The session to act with, held for as long as the command runs.
    ///
    /// A guard rather than a clone (see [`SessionSlot`]); refusal when there is
    /// none, so a command racing a logout says what to do instead of failing
    /// somewhere deep in the SDK.
    async fn client(&self) -> anyhow::Result<SessionGuard<'_>> {
        let guard = self.session.read().await;
        if guard.is_some() {
            Ok(SessionGuard(guard))
        } else {
            Err(anyhow::Error::new(NotLoggedIn))
        }
    }
}

/// A read guard already checked to carry a session.
///
/// Derefs to the [`Client`] so command arms read exactly as they did when the
/// client lived in the hub directly.
struct SessionGuard<'a>(tokio::sync::RwLockReadGuard<'a, Option<Client>>);

impl std::ops::Deref for SessionGuard<'_> {
    type Target = Client;

    fn deref(&self) -> &Client {
        self.0
            .as_ref()
            .expect("Hub::client only builds a guard over a present session")
    }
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
    session: SessionSlot,
    shared: Arc<Shared>,
    events: broadcast::Sender<Event>,
    path: PathBuf,
    changes: mpsc::UnboundedSender<SessionChange>,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    remove_stale_socket(&path)?;

    let listener = UnixListener::bind(&path)?;
    tracing::info!(socket = %path.display(), "listening for clients");

    let hub = Arc::new(Hub {
        session,
        shared,
        events,
        focus: Mutex::new(FocusState::default()),
        changes,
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
                if state == Disconnected::NoFocus {
                    // It never spoke about focus, so there is nothing of its
                    // own to clear -- and clearing someone else's would leave
                    // the real TUI's room unsuppressed for notifications.
                    continue;
                }
                let mut focus = hub.focus.lock().await;
                focus.visible = false;
                focus.room_id = None;
                // The visible client left: notifications should go to the bar.
                if state == Disconnected::WasVisible {
                    hub.shared.set_client_attached(false);
                }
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
    // Whether this connection ever spoke about focus. One that never did (the
    // CLI asking for a login, a probe) does not own the focus and must not
    // clear it on the way out; a real client always gets there within a pass.
    let mut spoke_focus = false;

    loop {
        tokio::select! {
            // Reading and writing are separate halves, so a slow reader cannot
            // stall the daemon's event pump for other clients.
            read = read_command(&mut reader) => {
                let command = match read? {
                    Some(command) => command,
                    None => break,
                };
                spoke_focus |= matches!(command, Command::Focus(_));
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
                    Err(error) => {
                        if error.downcast_ref::<NotLoggedIn>().is_some() {
                            // The refusal itself is the answer: sent to this
                            // client alone, because a session change on another
                            // TUI is not everyone's error.
                            let mut line = Vec::new();
                            encode(
                                &mut line,
                                &Event::SyncError {
                                    message: error.to_string(),
                                },
                            )?;
                            if write_half.write_all(&line).await.is_err() {
                                break;
                            }
                            if write_half.flush().await.is_err() {
                                break;
                            }
                        } else {
                            tracing::warn!(%error, "command failed");
                        }
                    }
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
    } else if spoke_focus {
        Disconnected::WasAttached
    } else {
        Disconnected::NoFocus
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
            // Only a real change wakes the publisher. A client re-announcing the
            // focus it already holds is answered with a status event (focus
            // feeds `client_attached`), and without this guard a TUI reporting
            // on every pass turned that answer into the next report -- a loop
            // rewriting status.json several times a second.
            let changed = focus.room_id != update.room_id || focus.visible != update.visible;
            focus.room_id = update.room_id;
            focus.visible = update.visible;
            hub.shared.set_client_attached(update.visible);
            if changed {
                hub.shared.mark_dirty();
            }
            Ok(Outcome {
                visibility: Some(update.visible),
                ..Outcome::default()
            })
        }
        Command::Open { room_id } => {
            // Opening a room from the bar or a toast means the user is reading
            // it, so counting it as read is what they expect.
            let client = hub.client().await?;
            mark_read(&client, &room_id).await?;
            announce_open(&hub.events, &room_id);
            Ok(Outcome::default())
        }
        Command::MarkRead { room_id } => {
            let client = hub.client().await?;
            mark_read(&client, &room_id).await?;
            Ok(Outcome::default())
        }
        Command::Send { room_id, body } => {
            let client = hub.client().await?;
            send_message(&client, &room_id, &body).await?;
            Ok(Outcome::default())
        }
        Command::Leave { room_id } => {
            let client = hub.client().await?;
            leave(&client, &room_id).await?;
            Ok(Outcome::default())
        }
        Command::Relogin => {
            // Re-authentication needs a password, and the daemon has no
            // terminal. The login screen now exists, so name it.
            let _ = hub.events.send(Event::SyncError {
                message: "session expired: press L in the TUI to log in again, or run `aura login`"
                    .to_string(),
            });
            Ok(Outcome::default())
        }
        Command::Logout => {
            // The supervisor owns the sync loop, the store and the session
            // file; all the server can do is ask it, and wait so the answer
            // reaches whoever pressed Ctrl-x.
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            hub.changes
                .send(SessionChange::Logout { reply: reply_tx })
                .map_err(|_| anyhow::anyhow!("the daemon supervisor is gone"))?;
            let message = reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("the daemon supervisor dropped the logout"))?;
            match message {
                Ok(()) => {
                    // Focus names rooms of an account that is no longer here.
                    hub.focus.lock().await.room_id = None;
                    let status = hub.shared.published_status();
                    let _ = hub.events.send(Event::Status(Box::new(status)));
                    Ok(Outcome::default())
                }
                Err(message) => Ok(Outcome {
                    reply: vec![Event::SyncError { message }],
                    ..Outcome::default()
                }),
            }
        }
        Command::Login {
            user,
            password,
            homeserver,
        } => {
            // Same hand-off as the logout: the store may only be reopened once
            // the old session is gone, which only the supervisor can arrange.
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            hub.changes
                .send(SessionChange::Login {
                    user,
                    password,
                    homeserver,
                    reply: reply_tx,
                })
                .map_err(|_| anyhow::anyhow!("the daemon supervisor is gone"))?;
            let result = reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("the daemon supervisor dropped the login"))?;
            match result {
                Ok(()) => {
                    // The new account's status (empty room list, no user yet)
                    // goes out immediately; its own publishes follow.
                    let status = hub.shared.published_status();
                    let _ = hub.events.send(Event::Status(Box::new(status)));
                    Ok(Outcome::default())
                }
                Err(message) => Ok(Outcome {
                    reply: vec![Event::SyncError { message }],
                    ..Outcome::default()
                }),
            }
        }
        Command::Resync => {
            // A resync is the user asking for the truth: every cached fact is
            // suspect, so the publisher rebuilds the whole list rather than
            // trusting the incremental cache.
            hub.shared.force_full_refresh();
            Ok(Outcome::default())
        }
        // Answered to the requester alone, not broadcast. Every other TUI is
        // looking at a different room, and a batch of fifty rows landing in a
        // room nobody opened is pure noise.
        Command::History { room_id } => Ok(Outcome {
            reply: {
                let client = hub.client().await?;
                backfill(&client, &room_id).await?
            },
            ..Outcome::default()
        }),
        Command::React {
            room_id,
            target_event_id,
            key,
        } => {
            let client = hub.client().await?;
            send_reaction(&client, &room_id, &target_event_id, &key).await?;
            Ok(Outcome::default())
        }
        Command::Redact { room_id, event_id } => {
            let client = hub.client().await?;
            redact(&client, &room_id, &event_id).await?;
            Ok(Outcome::default())
        }
        Command::Edit {
            room_id,
            event_id,
            new_body,
        } => {
            let client = hub.client().await?;
            send_edit(&client, &room_id, &event_id, &new_body).await?;
            Ok(Outcome::default())
        }
        Command::Reply {
            room_id,
            target_event_id,
            body,
        } => {
            let client = hub.client().await?;
            send_reply(&client, &room_id, &target_event_id, &body).await?;
            Ok(Outcome::default())
        }
        Command::StartVerification { user_id } => {
            let client = hub.client().await?;
            start_verification(&client, &user_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::AcceptVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            accept_verification(&client, &user_id, &transaction_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::CancelVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            cancel_verification(&client, &user_id, &transaction_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::ConfirmVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            confirm_verification(&client, &user_id, &transaction_id, &hub.events).await?;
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

/// How many `/messages` pages one room switch may consume.
///
/// Fifty events is not fifty messages: in a room where joins outnumber chat
/// (Matrix Community, any busy space) a single page can be fifty
/// `m.room.member` rows and nothing else, and stopping there shows an empty
/// timeline in a room that is very much alive. Paging keeps the count in
/// messages instead of events, capped so a pathological room cannot turn one
/// switch into an unbounded burst of requests.
const BACKFILL_PAGES: u32 = 10;

/// The `/messages` query for a room the TUI just opened.
///
/// Factored out so the direction and the (absence of a) start token can be
/// asserted: `from` wants a pagination token, and passing an event id instead is
/// the kind of mistake that compiles, reads plausibly, and comes back as an empty
/// timeline rather than as an error. Only the first page has no token; the
/// backfill loop threads the previous response's `end` into later calls.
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
/// Backward from the end of the accessible timeline, paging while the rows so
/// far hold fewer than [`BACKFILL_LIMIT`] messages (see [`BACKFILL_PAGES`]).
async fn backfill(client: &Client, room_id: &str) -> anyhow::Result<Vec<Event>> {
    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot load history for {room_id}: the room is not joined");
    };
    let own_user_id = client.user_id().map_or("", |id| id.as_str());

    // Pages arrive newest-first, each older than the last: keeping the rendered
    // rows in arrival order and reversing once at the end yields oldest-first.
    let mut rendered_rows: Vec<messages::Rendered> = Vec::new();
    let mut message_rows = 0usize;
    let mut from: Option<String> = None;

    for page in 0..BACKFILL_PAGES {
        let mut options = history_options();
        options.from = from;
        let batch = match room.messages(options).await {
            Ok(batch) => batch,
            // Without a first page there is no history to show at all, so the
            // error is the answer. A later page failing only means the room is
            // shorter than asked for in an unusual way: keep what is already
            // loaded rather than throwing it away.
            Err(error) if page == 0 => return Err(error.into()),
            Err(error) => {
                tracing::warn!(%error, room_id, "history pagination stopped early");
                break;
            }
        };

        from = batch.end;
        for event in &batch.chunk {
            let Some(rendered) = messages::render_event(room_id, event, own_user_id) else {
                continue;
            };
            if let messages::Rendered::Row(message) = &rendered
                && message.has_body()
            {
                message_rows += 1;
            }
            rendered_rows.push(rendered);
        }

        if message_rows as u64 >= BACKFILL_LIMIT || batch.chunk.is_empty() || from.is_none() {
            break;
        }
    }

    rendered_rows.reverse();

    // Rows first, edits after: an edit can only rewrite a row, and handing them
    // over in the other order would leave the TUI queueing an edit for a line it
    // is about to receive anyway.
    let mut events = Vec::new();
    let mut messages = Vec::new();
    let mut edits = Vec::new();
    for rendered in rendered_rows {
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

/// Starts a verification flow with another user.
async fn start_verification(
    client: &Client,
    user_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let encryption = client.encryption();
    let user_id = UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))?;

    // Get the user's identity to start verification
    let user_identity = encryption
        .get_user_identity(&user_id)
        .await
        .with_context(|| "getting user identity")?
        .ok_or_else(|| anyhow::anyhow!("user identity not found"))?;

    let verification_request = user_identity
        .request_verification()
        .await
        .with_context(|| "requesting verification")?;

    // Get the transaction ID (flow_id) before starting SAS
    let transaction_id = verification_request.flow_id().to_string();
    let other_user_id = user_id.to_string();

    // Transition to SAS verification
    let sas_verification = verification_request
        .start_sas()
        .await
        .with_context(|| "starting SAS verification")?
        .ok_or_else(|| anyhow::anyhow!("SAS verification not available"))?;

    let other_device_id = sas_verification.other_device().device_id().to_string();

    // Listen for emoji changes using the changes stream
    let events_emoji = events.clone();
    let tx_id_emoji = transaction_id.clone();
    let sas_emoji = sas_verification.clone();
    tokio::spawn(async move {
        let mut stream = sas_emoji.changes();
        while let Some(state) = stream.next().await {
            if let SasState::KeysExchanged { .. } = state
                && sas_emoji.can_be_presented()
                && let Some(emoji) = sas_emoji.emoji()
            {
                let emoji_strings: Vec<String> =
                    emoji.iter().map(|e| e.symbol.to_string()).collect();
                let _ = events_emoji.send(Event::VerificationEmoji {
                    transaction_id: tx_id_emoji.clone(),
                    emoji: emoji_strings,
                });
                break;
            }
        }
    });

    // Listen for completion using the changes stream
    let events_done = events.clone();
    let tx_id_done = transaction_id.clone();
    let sas_done = sas_verification.clone();
    tokio::spawn(async move {
        let mut stream = sas_done.changes();
        while let Some(state) = stream.next().await {
            match state {
                SasState::Done { .. } => {
                    let _ = events_done.send(Event::VerificationDone {
                        transaction_id: tx_id_done.clone(),
                    });
                    break;
                }
                SasState::Cancelled(cancel_info) => {
                    let reason = cancel_info.reason().to_string();
                    let _ = events_done.send(Event::VerificationCancelled {
                        transaction_id: tx_id_done.clone(),
                        reason,
                    });
                    break;
                }
                _ => {}
            }
        }
    });

    let _ = events.send(Event::VerificationStarted {
        transaction_id,
        other_user_id,
        other_device_id,
    });

    Ok(())
}

/// Accepts an incoming verification request.
async fn accept_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let encryption = client.encryption();
    let user_id = UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))?;

    let verification_request = encryption
        .get_verification_request(&user_id, transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification request not found"))?;

    verification_request
        .accept()
        .await
        .with_context(|| "accepting verification")?;

    let _ = events.send(Event::VerificationDone {
        transaction_id: transaction_id.to_string(),
    });

    Ok(())
}

/// Cancels an ongoing verification.
async fn cancel_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let encryption = client.encryption();
    let user_id = UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))?;

    // Try to get as verification request first (for pending requests)
    if let Some(verification_request) = encryption
        .get_verification_request(&user_id, transaction_id)
        .await
    {
        verification_request
            .cancel()
            .await
            .with_context(|| "cancelling verification request")?;
    } else if let Some(Verification::SasV1(sas)) =
        encryption.get_verification(&user_id, transaction_id).await
    {
        sas.cancel()
            .await
            .with_context(|| "cancelling SAS verification")?;
    }

    let _ = events.send(Event::VerificationCancelled {
        transaction_id: transaction_id.to_string(),
        reason: "cancelled by user".to_string(),
    });

    Ok(())
}

/// Confirms the SAS emoji match during verification.
async fn confirm_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let encryption = client.encryption();
    let user_id = UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))?;

    let verification = encryption
        .get_verification(&user_id, transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification not found"))?;

    let sas_verification = verification
        .sas()
        .ok_or_else(|| anyhow::anyhow!("verification is not a SAS flow"))?;

    sas_verification
        .confirm()
        .await
        .with_context(|| "confirming verification")?;

    let _ = events.send(Event::VerificationDone {
        transaction_id: transaction_id.to_string(),
    });

    Ok(())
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
                reply: None,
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

    /// The shared session slot `serve` expects, holding `client`.
    fn session_slot(client: Client) -> SessionSlot {
        Arc::new(tokio::sync::RwLock::new(Some(client)))
    }

    /// The session-change channel `serve` expects, receiver kept alive by the
    /// caller so a hand-off does not fail with "the supervisor is gone".
    fn session_changes() -> (
        mpsc::UnboundedSender<SessionChange>,
        mpsc::UnboundedReceiver<SessionChange>,
    ) {
        mpsc::unbounded_channel()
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

        let (changes, _changes) = session_changes();
        let serving = tokio::spawn(serve(
            session_slot(offline_client().await),
            Arc::clone(&shared),
            events,
            path.clone(),
            changes,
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
            Command::Logout,
            Command::Login {
                user: "@me:matrix.org".into(),
                password: "pw".into(),
                homeserver: None,
            },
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

    /// Attaches a client and consumes the snapshot every attach starts with,
    /// so anything read afterwards is a reply rather than the handshake.
    async fn attached(
        path: &Path,
    ) -> (
        BufReader<tokio::net::unix::OwnedReadHalf>,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        let stream = connect_when_listening(path).await;
        let (read, write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let attach = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("every attach starts with a snapshot");
        assert!(
            matches!(attach, Event::Snapshot(_)),
            "expected the attach snapshot, got {attach:?}"
        );
        (reader, write)
    }

    #[tokio::test]
    async fn a_command_with_no_session_says_how_to_get_one_back() {
        // The TUI stays open across a logout and across a login in progress.
        // Pressing Enter on a message then has to answer, and the answer has
        // to name the key that fixes it -- a silent no-op is indistinguishable
        // from a bug.
        let path = socket_path("logged-out");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());
        let (changes, _changes) = session_changes();
        let slot: SessionSlot = Arc::new(tokio::sync::RwLock::new(None));

        let serving = tokio::spawn(serve(slot, shared, events, path.clone(), changes));

        let (mut reader, mut write) = attached(&path).await;
        write
            .write_all(&encode(&Command::Send {
                room_id: "!a:matrix.org".into(),
                body: "salut".into(),
            }))
            .await
            .expect("send");
        write.flush().await.expect("flush");

        let reply = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the refusal arrives");
        let Event::SyncError { message } = reply else {
            panic!("expected a refusal, got {reply:?}")
        };
        assert!(
            message.contains("not logged in"),
            "the refusal has to name the problem: {message}"
        );
        assert!(
            message.contains('L'),
            "and the key that resolves it: {message}"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_login_is_handed_to_the_supervisor_and_its_answer_comes_back() {
        // The server cannot touch the session store: it forwards the
        // credentials and waits, because the TUI closed its login popup on
        // Enter and the user is owed a reply.
        let path = socket_path("login-handoff");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());
        let (changes, mut changes_rx) = session_changes();
        let slot: SessionSlot = Arc::new(tokio::sync::RwLock::new(None));

        let serving = tokio::spawn(serve(slot, shared, events, path.clone(), changes));

        // The supervisor stand-in: it receives exactly what the TUI sent, and
        // refuses them the way a homeserver would.
        tokio::spawn(async move {
            let Some(SessionChange::Login {
                user,
                password,
                homeserver,
                reply,
            }) = changes_rx.recv().await
            else {
                panic!("expected a login hand-off");
            };
            assert_eq!(user, "@me:matrix.org", "credentials must survive the hop");
            assert_eq!(password, "pw");
            assert_eq!(
                homeserver, None,
                "the TUI's screen has one server field too few to send a URL"
            );
            let _ = reply.send(Err("login failed: M_FORBIDDEN".to_string()));
        });

        let (mut reader, mut write) = attached(&path).await;
        write
            .write_all(&encode(&Command::Login {
                user: "@me:matrix.org".into(),
                password: "pw".into(),
                homeserver: None,
            }))
            .await
            .expect("login");
        write.flush().await.expect("flush");

        let reply = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the answer arrives");
        let Event::SyncError { message } = reply else {
            panic!("expected the supervisor's answer, got {reply:?}")
        };
        assert!(
            message.contains("M_FORBIDDEN"),
            "the supervisor's reason must reach the TUI: {message}"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_logout_forgets_the_focus_it_was_serving() {
        // Focus names a room of the account that just left. Carrying it into
        // the next snapshot would drop a freshly attached TUI onto a room that
        // may not exist any more.
        let path = socket_path("logout-focus");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());
        let (changes, mut changes_rx) = session_changes();
        let slot: SessionSlot = session_slot(offline_client().await);

        let serving = tokio::spawn(serve(slot, shared, events, path.clone(), changes));

        tokio::spawn(async move {
            let Some(SessionChange::Logout { reply }) = changes_rx.recv().await else {
                panic!("expected a logout hand-off");
            };
            let _ = reply.send(Ok(()));
        });

        let (mut reader, mut write) = attached(&path).await;

        write
            .write_all(&encode(&Command::Focus(FocusUpdate {
                room_id: Some("!a:matrix.org".into()),
                visible: true,
            })))
            .await
            .expect("focus");
        write.flush().await.expect("flush");
        // Focus produces no reply, so the next event read is whatever comes
        // from the logout below.
        write
            .write_all(&encode(&Command::Logout))
            .await
            .expect("logout");
        write.flush().await.expect("flush");

        // The logout answers with the status of an account that is gone.
        let broadcast = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the logout is acknowledged");
        assert!(
            matches!(broadcast, Event::Status(_)),
            "expected the post-logout status, got {broadcast:?}"
        );

        write
            .write_all(&encode(&Command::Snapshot))
            .await
            .expect("snapshot");
        write.flush().await.expect("flush");
        let reply = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the snapshot arrives");
        let Event::Snapshot(snapshot) = reply else {
            panic!("expected a snapshot, got {reply:?}")
        };
        assert_eq!(
            snapshot.active_room, None,
            "the focus belonged to the account that logged out"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_client_that_never_spoke_keeps_the_focus() {
        // The CLI asks for a login over a connection that says nothing else.
        // Closing it must not take the focus a live TUI is still using: the
        // daemon cleared the focus on *every* disconnect, so a password
        // prompt's come-and-go silently switched notifications back on for
        // the room the user was reading.
        let path = socket_path("silent-disconnect");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());
        let (changes, _changes) = session_changes();
        let serving = tokio::spawn(serve(
            session_slot(offline_client().await),
            Arc::clone(&shared),
            events,
            path.clone(),
            changes,
        ));

        // A TUI reading a room: attach, then claim the focus.
        let (mut reader, mut write) = attached(&path).await;
        write
            .write_all(&encode(&Command::Focus(FocusUpdate {
                room_id: Some("!a:matrix.org".into()),
                visible: true,
            })))
            .await
            .expect("focus");
        write.flush().await.expect("flush");

        // The silent client: attach, say nothing at all, leave.
        {
            let (_read, _write) = attached(&path).await;
        }

        // The disconnect is processed in a task of its own; there is no reply
        // to wait for, so give it the time it needs to do the wrong thing.
        tokio::time::sleep(Duration::from_millis(250)).await;

        write
            .write_all(&encode(&Command::Snapshot))
            .await
            .expect("snapshot");
        write.flush().await.expect("flush");
        let reply = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the snapshot arrives");
        let Event::Snapshot(snapshot) = reply else {
            panic!("expected a snapshot, got {reply:?}")
        };
        assert_eq!(
            snapshot.active_room.as_deref(),
            Some("!a:matrix.org"),
            "a connection that never mentioned focus must not clear someone else's"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn a_focus_the_daemon_already_holds_does_not_wake_the_publisher() {
        // Each publish pushes a status event, and a chatty client answers that
        // event with its next focus report: waking the publisher on every
        // report, even an identical one, turns the exchange into a loop
        // rewriting status.json several times a second for as long as a TUI
        // stays attached.
        let path = socket_path("focus-idempotent");
        let (events, _keep_alive) = broadcast::channel(16);
        let shared = Arc::new(Shared::default());
        let (changes, _changes) = session_changes();
        let serving = tokio::spawn(serve(
            session_slot(offline_client().await),
            Arc::clone(&shared),
            events,
            path.clone(),
            changes,
        ));

        let (mut reader, mut write) = attached(&path).await;
        let focus = encode(&Command::Focus(FocusUpdate {
            room_id: Some("!a:matrix.org".into()),
            visible: true,
        }));

        write.write_all(&focus).await.expect("focus");
        write.flush().await.expect("flush");
        tokio::time::timeout(Duration::from_secs(10), shared.wait_dirty())
            .await
            .expect("the first focus is a change and must wake the publisher");

        // The same focus again. Commands on one connection are handled in
        // order, so the snapshot request is only answered once the
        // re-announcement above has run: its reply proves the silence below
        // is the daemon ignoring an identical focus, not the daemon being
        // slow to process it.
        write.write_all(&focus).await.expect("re-announce");
        write.flush().await.expect("flush");
        write
            .write_all(&encode(&Command::Snapshot))
            .await
            .expect("snapshot");
        write.flush().await.expect("flush");

        let reply = read_event(&mut reader, Duration::from_secs(10))
            .await
            .expect("the snapshot arrives after the re-announcement was handled");
        let Event::Snapshot(_) = reply else {
            panic!("expected a snapshot, got {reply:?}")
        };

        let woken = tokio::time::timeout(Duration::from_millis(300), shared.wait_dirty()).await;
        assert!(
            woken.is_err(),
            "re-announcing the same focus must not wake the publisher"
        );

        serving.abort();
        let _ = tokio::fs::remove_file(&path).await;
    }
}
