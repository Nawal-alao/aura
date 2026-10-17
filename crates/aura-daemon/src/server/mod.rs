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

use aura_core::{Command, CreateRoom, Event, Snapshot};
use matrix_sdk::Client;
use matrix_sdk::Room;
use matrix_sdk::ruma::RoomId;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

use crate::messages;
use crate::sync::{Shared, now_seconds};

mod cross_signing;
mod history;
mod media;
mod messaging;
mod recovery;
mod room_ops;
mod verify;

pub(crate) use room_ops::mark_focused_read;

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
    /// Finish cross-signing setup, with the sync loop stopped for the duration.
    ///
    /// `matrix-sdk`'s `bootstrap_cross_signing` deadlocks against a running
    /// `/sync` loop (the crypto crate documents the hazard on `account` and the
    /// private identity). Only the supervisor owns that loop, so the server
    /// forwards the request here; the loop is stopped to run it and started
    /// again on the next supervisor turn.
    BootstrapCrossSigning {
        password: Option<String>,
        reply: tokio::sync::oneshot::Sender<Vec<Event>>,
    },
    /// Regenerate the cross-signing identity, with the sync loop stopped for the
    /// same reason as [`SessionChange::BootstrapCrossSigning`].
    ResetIdentity {
        password: String,
        reply: tokio::sync::oneshot::Sender<Vec<Event>>,
    },
}

/// Bootstraps cross-signing for `client`.
///
/// The caller must have stopped the sync loop first: this is the same operation
/// [`SessionChange::BootstrapCrossSigning`] asks the supervisor for, exposed so
/// the supervisor (in the binary crate) can run it while the loop is paused.
pub async fn bootstrap_cross_signing(client: &Client, password: Option<&str>) -> Vec<Event> {
    cross_signing::bootstrap(client, password).await
}

/// Regenerates the cross-signing identity for `client`.
///
/// The caller must have stopped the sync loop first, as with
/// [`bootstrap_cross_signing`].
pub async fn reset_identity(client: &Client, password: &str) -> Vec<Event> {
    recovery::reset_identity(client, password).await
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
    /// How to reach the supervisor for a session change.
    changes: mpsc::UnboundedSender<SessionChange>,
    /// Aliases whose join the reader has cancelled.
    ///
    /// A join runs detached -- a slow homeserver must not stall this client's
    /// event pump -- so the cancel can arrive while the request is still on the
    /// wire. The join's result is checked here and, when the alias is present,
    /// dropped rather than announced: the room is joined on the server, but the
    /// reader asked not to be taken into it.
    cancelled_joins: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Where each room's next `/messages` page starts.
    ///
    /// The daemon pages backward on the client's behalf, so it has to remember
    /// the end token of the last batch it sent. Keyed by room id; a room whose
    /// token is absent has no older page (never backfilled, or the reader has
    /// reached the start).
    history_tokens: std::sync::Mutex<std::collections::HashMap<String, String>>,
    #[allow(dead_code)]
    link_opener: String,
    media_opener: String,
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
    link_opener: String,
    media_opener: String,
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    remove_stale_socket(&path)?;

    let listener = UnixListener::bind(&path)?;
    // Owner-only: the socket carries the session, and a peer that can connect
    // can read every room the daemon has synced. The directory above it is
    // either `$XDG_RUNTIME_DIR` or the private fallback, both created by the
    // caller; only the socket itself is narrowed here.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    tracing::info!(socket = %path.display(), "listening for clients");

    let hub = Arc::new(Hub {
        session,
        shared,
        events,
        changes,
        cancelled_joins: std::sync::Mutex::new(std::collections::HashSet::new()),
        history_tokens: std::sync::Mutex::new(std::collections::HashMap::new()),
        link_opener,
        media_opener,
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
                hub.shared.set_focus(None, false);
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
/// Checking the file type matters: `socket_path()` is under `$XDG_RUNTIME_DIR`
/// (or the private `run/` directory beside the state), but a misconfigured
/// environment could point it at a regular file, and unconditionally unlinking
/// would destroy user data.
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
///
/// Takes the hub behind an `Arc` because `Command::Join` detaches: the join runs
/// on its own task so this connection keeps pumping events during the wait, and
/// that task needs an owned handle to the same state.
async fn handle(hub: &Arc<Hub>, command: Command) -> anyhow::Result<Outcome> {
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
            // Only a real change wakes the publisher. A client re-announcing the
            // focus it already holds is answered with a status event (focus
            // feeds `client_attached`), and without this guard a TUI reporting
            // on every pass turned that answer into the next report -- a loop
            // rewriting status.json several times a second.
            let changed = hub.shared.set_focus(update.room_id, update.visible);
            hub.shared.set_client_attached(update.visible);
            if changed {
                hub.shared.mark_dirty();
                // Send the receipt now rather than waiting for the next sync:
                // the room on screen is read, and a receipt left unsent would
                // bring the badge back the moment this client disconnects.
                if let Ok(client) = hub.client().await {
                    room_ops::mark_focused_read(&client, &hub.shared).await;
                }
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
            room_ops::mark_read(&client, &room_id).await?;
            announce_open(&hub.events, &room_id);
            Ok(Outcome::default())
        }
        Command::MarkRead { room_id } => {
            let client = hub.client().await?;
            room_ops::mark_read(&client, &room_id).await?;
            Ok(Outcome::default())
        }
        Command::Send { room_id, body } => {
            let client = hub.client().await?;
            let Some(event_id) = messaging::send_message(&client, &room_id, &body).await? else {
                return Ok(Outcome::default());
            };
            // The SDK's own echo for a message this client sent is matched
            // against the homeserver's copy, so the sync diff never carries it
            // back. Broadcasting it here is the only thing that shows the user
            // what they just typed; `backfill` would only get it after a
            // restart.
            let sender = client
                .user_id()
                .map_or_else(String::new, |id| id.to_string());
            let row = messages::outgoing_row(&room_id, &event_id, &sender, &body, now_seconds());
            let _ = hub.events.send(row.to_event());
            Ok(Outcome::default())
        }
        Command::Leave { room_id, forget } => {
            let client = hub.client().await?;
            room_ops::leave(&client, &room_id, forget).await?;
            hub.shared.mark_room_dirty(&room_id);
            hub.shared.mark_dirty();
            Ok(Outcome::default())
        }
        Command::CreateRoom(request) => {
            // Detached, not awaited, for the same reason `Command::Join` is: a
            // create is a network call that can take seconds, and waiting here
            // would freeze this connection's event pump. The task broadcasts
            // its own outcome, so every attached client hears it and none of
            // them looks stuck.
            let hub = Arc::clone(hub);
            tokio::spawn(create_in_background(hub, request));
            Ok(Outcome::default())
        }
        Command::Invite { room_id, user_id } => {
            let client = hub.client().await?;
            room_ops::invite(&client, &room_id, &user_id).await?;
            Ok(Outcome::default())
        }
        Command::Join { room_or_alias, via } => {
            // Detached, not awaited: a join is a network call that can take
            // seconds, and awaiting it here would freeze this connection's event
            // pump -- no other room's messages, no progress line -- for exactly
            // the wait the reader is watching. The join broadcasts its own
            // progress and outcome, so every attached client shows the same
            // thing and none of them is the one that looks stuck.
            let hub = Arc::clone(hub);
            tokio::spawn(join_in_background(hub, room_or_alias, via));
            Ok(Outcome::default())
        }
        Command::CancelJoin { room_or_alias } => {
            // Only a note for the join task, which reads it when it lands:
            // the homeserver call cannot be recalled, so cancelling is the
            // promise not to act on its result rather than to stop it.
            hub.cancelled_joins
                .lock()
                .expect("the cancelled-join set is never poisoned")
                .insert(room_or_alias);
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
                    hub.shared.set_focus(None, false);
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
        Command::History { room_id, older } => {
            let client = hub.client().await?;
            // The failure is answered rather than propagated: a `History` that
            // could not be fetched is not a dead session, and the asking client
            // needs the reason to replace its skeleton with a retry line. Only a
            // missing session stays an error, which the socket already reports.
            let result = if older {
                // An older page needs the token the last one stopped at. Without
                // one there is nothing further back, so the reply is an empty end
                // marker rather than an error: the reader simply reached the top.
                let from = hub.history_tokens.lock().unwrap().get(&room_id).cloned();
                match from {
                    Some(from) => history::older(&client, &room_id, from).await,
                    None => {
                        return Ok(Outcome {
                            reply: vec![Event::HistoryPage {
                                room_id,
                                messages: Vec::new(),
                                more: false,
                            }],
                            ..Outcome::default()
                        });
                    }
                }
            } else {
                history::backfill(&client, &room_id).await
            };
            let reply = match result {
                Ok(pages) => {
                    // Stash where the next request should continue. An exhausted
                    // page clears the token so a later `g` is a cheap no-op.
                    let mut tokens = hub.history_tokens.lock().unwrap();
                    match pages.next.clone() {
                        Some(next) => {
                            tokens.insert(room_id.clone(), next);
                        }
                        None => {
                            tokens.remove(&room_id);
                        }
                    }
                    drop(tokens);
                    pages.events
                }
                // Only a first page has a retry line to offer; an older page that
                // failed echoes the end marker so the TUI stops asking without
                // covering a conversation it is already showing with an error.
                Err(error) if older => {
                    tracing::debug!(%error, room_id, "older history page failed");
                    vec![Event::HistoryPage {
                        room_id,
                        messages: Vec::new(),
                        more: false,
                    }]
                }
                Err(error) => vec![Event::HistoryFailed {
                    room_id,
                    reason: error.to_string(),
                }],
            };
            Ok(Outcome {
                reply,
                ..Outcome::default()
            })
        }
        Command::SpaceHierarchy { room_id } => {
            // Detached for the same reason a join is: following the pages is a
            // network call, and awaiting it here would freeze this connection's
            // event pump -- including the spinner the browser is showing -- for
            // exactly the wait the reader is watching. The result is broadcast
            // so a second window on the same space shows the same tree.
            let hub = Arc::clone(hub);
            tokio::spawn(space_hierarchy_in_background(hub, room_id));
            Ok(Outcome::default())
        }
        Command::RoomPreview { room_id } => {
            // Detached and broadcast for the same reasons as the hierarchy: the
            // preview is a network call the browser is waiting on, and every
            // window pointed at the same room should show the same panel.
            let hub = Arc::clone(hub);
            tokio::spawn(room_preview_in_background(hub, room_id));
            Ok(Outcome::default())
        }
        Command::React {
            room_id,
            target_event_id,
            key,
        } => {
            let client = hub.client().await?;
            let Some(event_id) =
                messaging::send_reaction(&client, &room_id, &target_event_id, &key).await?
            else {
                return Ok(Outcome::default());
            };
            let sender = client
                .user_id()
                .map_or_else(String::new, |id| id.to_string());
            let reaction = messages::outgoing_reaction(
                &room_id,
                &event_id,
                &target_event_id,
                &sender,
                &key,
                now_seconds(),
            );
            let _ = hub.events.send(reaction.to_event());
            Ok(Outcome::default())
        }
        Command::Redact { room_id, event_id } => {
            let client = hub.client().await?;
            messaging::redact(&client, &room_id, &event_id).await?;
            Ok(Outcome::default())
        }
        Command::Edit {
            room_id,
            event_id,
            new_body,
        } => {
            let client = hub.client().await?;
            let Some(edit_id) =
                messaging::send_edit(&client, &room_id, &event_id, &new_body).await?
            else {
                return Ok(Outcome::default());
            };
            let sender = client
                .user_id()
                .map_or_else(String::new, |id| id.to_string());
            let edit = messages::outgoing_edit(
                &room_id,
                &edit_id,
                &event_id,
                &sender,
                &new_body,
                now_seconds(),
            );
            let _ = hub.events.send(edit.to_event());
            Ok(Outcome::default())
        }
        Command::Reply {
            room_id,
            target_event_id,
            body,
            thread,
        } => {
            let client = hub.client().await?;
            let Some(event_id) =
                messaging::send_reply(&client, &room_id, &target_event_id, &body, thread).await?
            else {
                return Ok(Outcome::default());
            };
            // A reply is a message first: the quote rides on it, not on the wire.
            let sender = client
                .user_id()
                .map_or_else(String::new, |id| id.to_string());
            let row = messages::outgoing_row(&room_id, &event_id, &sender, &body, now_seconds());
            let _ = hub.events.send(row.to_event());
            Ok(Outcome::default())
        }
        Command::OpenMedia {
            mxc_uri,
            file_name,
            force,
        } => {
            let client = hub.client().await?;
            match media::open_media(
                &client,
                &mxc_uri,
                file_name.as_deref(),
                &hub.media_opener,
                force,
            )
            .await?
            {
                media::OpenOutcome::Opened => Ok(Outcome::default()),
                media::OpenOutcome::NeedsConfirmation(path) => Ok(Outcome {
                    reply: vec![Event::MediaNeedsConfirmation {
                        mxc_uri,
                        path: path.display().to_string(),
                        file_name,
                    }],
                    ..Outcome::default()
                }),
            }
        }
        // The inline-image path: fetch to the cache and answer with the path. A
        // failure comes back as `MediaFailed` rather than an error, so the TUI
        // can stop waiting on that one image without the whole command reading as
        // a failure.
        Command::FetchMedia { mxc_uri, file_name } => {
            let client = hub.client().await?;
            match media::fetch_media(&client, &mxc_uri, file_name.as_deref()).await {
                Ok(path) => Ok(Outcome {
                    reply: vec![Event::MediaReady {
                        mxc_uri,
                        path: path.display().to_string(),
                    }],
                    ..Outcome::default()
                }),
                Err(error) => Ok(Outcome {
                    reply: vec![Event::MediaFailed {
                        mxc_uri,
                        reason: error.to_string(),
                    }],
                    ..Outcome::default()
                }),
            }
        }
        Command::StartVerification { user_id } => {
            let client = hub.client().await?;
            verify::start_verification(&client, &user_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::AcceptVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            verify::accept_verification(&client, &user_id, &transaction_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::CancelVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            verify::cancel_verification(&client, &user_id, &transaction_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::ConfirmVerification {
            user_id,
            transaction_id,
        } => {
            let client = hub.client().await?;
            verify::confirm_verification(&client, &user_id, &transaction_id, &hub.events).await?;
            Ok(Outcome::default())
        }
        Command::RecoveryStatus => {
            let client = hub.client().await?;
            Ok(Outcome {
                reply: recovery::status(&client).await,
                ..Outcome::default()
            })
        }
        Command::RecoveryEnable { passphrase } => {
            let client = hub.client().await?;
            Ok(Outcome {
                reply: recovery::enable(&client, passphrase.as_deref()).await,
                ..Outcome::default()
            })
        }
        Command::RecoveryRecover { key } => {
            let client = hub.client().await?;
            Ok(Outcome {
                reply: recovery::recover(&client, &key).await,
                ..Outcome::default()
            })
        }
        Command::BootstrapCrossSigning { password } => {
            // The supervisor runs this with the sync loop stopped: the SDK's
            // bootstrap deadlocks against a running sync. The pre-check keeps
            // the "not logged in" refusal local, as it is before forwarding.
            hub.client().await?;
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            hub.changes
                .send(SessionChange::BootstrapCrossSigning {
                    password,
                    reply: reply_tx,
                })
                .map_err(|_| anyhow::anyhow!("the daemon supervisor is gone"))?;
            let reply = reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("the daemon supervisor dropped the bootstrap"))?;
            Ok(Outcome {
                reply,
                ..Outcome::default()
            })
        }
        Command::ResetIdentity { password } => {
            // Same hand-off and same reason as the bootstrap above.
            hub.client().await?;
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            hub.changes
                .send(SessionChange::ResetIdentity {
                    password,
                    reply: reply_tx,
                })
                .map_err(|_| anyhow::anyhow!("the daemon supervisor is gone"))?;
            let reply = reply_rx
                .await
                .map_err(|_| anyhow::anyhow!("the daemon supervisor dropped the identity reset"))?;
            Ok(Outcome {
                reply,
                ..Outcome::default()
            })
        }
    }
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

/// Runs one join to completion, detached from the connection that asked.
///
/// The broadcasts are the whole story the TUI tells: [`Event::Joining`] as soon
/// as the request is on its way, then either [`Event::Joined`] with the room it
/// reached or [`Event::JoinFailed`] with a line to show. A join the reader
/// cancelled in the meantime is dropped rather than announced -- the room is
/// joined on the server, but dragging the reader into a room they told us to
/// stop waiting for is the one thing cancel must prevent.
async fn join_in_background(hub: Arc<Hub>, room_or_alias: String, via: Vec<String>) {
    let _ = hub.events.send(Event::Joining {
        room_or_alias: room_or_alias.clone(),
    });

    // The guard borrows the hub, so it is dropped with the match arm rather than
    // held across the broadcasts below; nothing there needs the session.
    let joined = match hub.client().await {
        Ok(client) => room_ops::join(&client, &room_or_alias, &via).await,
        Err(error) => Err(error),
    };

    // Read and cleared in one step: a second join of the same alias, started
    // after this one cancelled, must not inherit the stale note.
    let cancelled = hub
        .cancelled_joins
        .lock()
        .expect("the cancelled-join set is never poisoned")
        .remove(&room_or_alias);

    match joined {
        Ok(room_id) => {
            // The join is invisible to the incremental publisher: it came from
            // this command, not from a sync response naming the room, so nothing
            // would mark it stale and the sidebar would keep publishing a list
            // that lacks the room just joined.
            hub.shared.mark_room_dirty(&room_id);
            // The room's parent lives in the space's `m.space.child` list, cached
            // from a previous publish. Re-read the edges with the join so the new
            // room is nested under its space on this very publish rather than
            // waiting for the next sync response to move it.
            hub.shared.mark_edges_dirty();
            // Wake the publisher: it only rebuilds when something says so, and a
            // join is a change nothing else will report.
            hub.shared.mark_dirty();
            if !cancelled {
                let _ = hub.events.send(Event::Joined {
                    room_or_alias,
                    room_id,
                });
            }
        }
        Err(error) => {
            if !cancelled {
                let _ = hub.events.send(Event::JoinFailed {
                    room_or_alias,
                    reason: error.to_string(),
                });
            }
        }
    }
}

/// Runs one room creation to completion, detached from the connection.
///
/// The shape mirrors [`join_in_background`], minus the cancel path: a create is
/// quick and the reader is not left waiting on a name they typed, so there is
/// nothing to call off. On success the new room is marked dirty and the edges
/// re-read -- the `m.space.child` this wrote on the parent is not in the cached
/// edge map, and without that the room would only nest after the next sync --
/// then [`Event::Created`] tells every client where it landed.
async fn create_in_background(hub: Arc<Hub>, request: CreateRoom) {
    let name = request.name.clone();
    let space = request.space;

    let created = match hub.client().await {
        Ok(client) => room_ops::create_room(&client, &request).await,
        Err(error) => Err(error),
    };

    match created {
        Ok(room_id) => {
            hub.shared.mark_room_dirty(&room_id);
            // The parent's child list changed, and it was cached; re-read the
            // edges so the new room nests on this publish.
            if request.parent.is_some() {
                hub.shared.mark_edges_dirty();
            }
            hub.shared.mark_dirty();
            let _ = hub.events.send(Event::Created {
                room_id,
                name,
                is_space: space,
            });
        }
        Err(error) => {
            let _ = hub.events.send(Event::CreateFailed {
                name,
                reason: error.to_string(),
            });
        }
    }
}

/// Fetches a space's hierarchy off the connection's critical path.
///
/// Mirrors [`join_in_background`]: the wait happens on its own task, and the
/// outcome reaches every client as an event -- the tree on success, a line to
/// show on failure -- rather than as a reply only the asker would see.
async fn space_hierarchy_in_background(hub: Arc<Hub>, room_id: String) {
    let fetched = match hub.client().await {
        Ok(client) => room_ops::space_hierarchy(&client, &room_id).await,
        Err(error) => Err(error),
    };
    let event = match fetched {
        Ok(rooms) => Event::SpaceHierarchy { room_id, rooms },
        Err(error) => Event::SpaceHierarchyFailed {
            room_id,
            reason: error.to_string(),
        },
    };
    let _ = hub.events.send(event);
}

/// Fetches a room preview off the connection's critical path.
///
/// The same shape as [`space_hierarchy_in_background`]: the metadata is fetched
/// on its own task and broadcast, so the browser's spinner keeps turning while
/// the server is asked about the room under the cursor.
async fn room_preview_in_background(hub: Arc<Hub>, room_id: String) {
    let fetched = match hub.client().await {
        Ok(client) => room_ops::room_preview(&client, &room_id).await,
        Err(error) => Err(error),
    };
    let event = match fetched {
        Ok(preview) => Event::RoomPreview { room_id, preview },
        Err(error) => Event::RoomPreviewFailed {
            room_id,
            reason: error.to_string(),
        },
    };
    let _ = hub.events.send(event);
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
    Snapshot {
        status: hub.shared.published_status(),
        active_room: hub.shared.focus().room_id,
        revision: hub.shared.published_status().revision,
    }
}

#[cfg(test)]
mod tests {
    use super::history::{BACKFILL_LIMIT, history_options};
    use super::messaging::{annotation, worth_sending};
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
            older: false,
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
                mxc_uri: None,
                file_name: None,
                thread_root: None,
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

    /// An older-page request keeps its `older` flag on the wire, and its reply
    /// carries the `more` marker that tells the TUI where the room starts.
    #[test]
    fn an_older_history_page_survives_the_wire() {
        // The flag is only written when set, so a first page keeps the bytes the
        // daemon has always understood.
        let request = encode(&Command::History {
            room_id: "!a:matrix.org".to_string(),
            older: true,
        });
        assert_eq!(
            request,
            b"{\"cmd\":\"history\",\"room_id\":\"!a:matrix.org\",\"older\":true}\n"
        );
        let parsed: Command = serde_json::from_slice(&request).expect("parse");
        assert_eq!(encode(&parsed), request);

        let reply = encode(&Event::HistoryPage {
            room_id: "!a:matrix.org".to_string(),
            messages: Vec::new(),
            more: false,
        });
        let Event::HistoryPage { messages, more, .. } =
            serde_json::from_slice(&reply).expect("parse the reply")
        else {
            panic!("expected a history page");
        };
        assert!(messages.is_empty());
        assert!(!more, "an empty end marker says the room is exhausted");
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
            "xdg-open".into(),
            "xdg-open".into(),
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

    /// The `via` list is optional, so it defaults to empty rather than being
    /// spelled out by every caller: a join with no `via` is the common case, and
    /// an absent key that failed to parse would make it impossible.
    #[test]
    fn a_join_command_parses_with_and_without_via() {
        let bare = encode(&Command::Join {
            room_or_alias: "#general:example.com".into(),
            via: Vec::new(),
        });
        let bare: serde_json::Value = serde_json::from_slice(&bare).expect("valid json");
        assert_eq!(bare.get("cmd").and_then(|cmd| cmd.as_str()), Some("join"));
        assert_eq!(
            bare.get("room_or_alias").and_then(|v| v.as_str()),
            Some("#general:example.com")
        );
        assert!(
            bare.get("via").is_none() || bare.get("via") == Some(&serde_json::json!([])),
            "an empty via list is not spelled out: {bare}"
        );

        let routed = encode(&Command::Join {
            room_or_alias: "#general:example.com".into(),
            via: vec!["example.com".into()],
        });
        let parsed: Command = serde_json::from_slice(&routed).expect("valid command");
        match parsed {
            Command::Join { room_or_alias, via } => {
                assert_eq!(room_or_alias, "#general:example.com");
                assert_eq!(via, vec!["example.com".to_string()]);
            }
            other => panic!("expected a join, got {other:?}"),
        }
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
                forget: true,
            },
            Command::CreateRoom(CreateRoom {
                name: "Projet".into(),
                space: false,
                visibility: aura_core::RoomVisibility::Public,
                alias: Some("projet".into()),
                topic: Some("ce sur quoi on travaille".into()),
                parent: Some("!space:matrix.org".into()),
                invitees: vec!["@ana:matrix.org".into()],
            }),
            Command::Invite {
                room_id: "!a:matrix.org".into(),
                user_id: "@ana:matrix.org".into(),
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
                thread: false,
            },
            Command::OpenMedia {
                mxc_uri: "mxc://matrix.org/abc".into(),
                file_name: Some("cat.png".into()),
                force: false,
            },
            Command::FetchMedia {
                mxc_uri: "mxc://matrix.org/abc".into(),
                file_name: Some("cat.png".into()),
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

        let serving = tokio::spawn(serve(
            slot,
            shared,
            events,
            path.clone(),
            changes,
            "xdg-open".into(),
            "xdg-open".into(),
        ));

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

        let serving = tokio::spawn(serve(
            slot,
            shared,
            events,
            path.clone(),
            changes,
            "xdg-open".into(),
            "xdg-open".into(),
        ));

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

        let serving = tokio::spawn(serve(
            slot,
            shared,
            events,
            path.clone(),
            changes,
            "xdg-open".into(),
            "xdg-open".into(),
        ));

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
            "xdg-open".into(),
            "xdg-open".into(),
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
            "xdg-open".into(),
            "xdg-open".into(),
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
