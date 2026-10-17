//! Daemon entry point.
//!
//! All the logic lives in the library so `aura login` and `aura doctor` can share
//! it; this binary only wires the pieces together and owns process lifetime.
//!
//! # Supervision
//!
//! There is exactly one session in the daemon and one sync loop for it, and
//! they can both be replaced at runtime: the TUI's login screen and `Ctrl-x`
//! ask for that through the socket server. Those changes touch the session
//! store, so they cannot happen in a connection task -- two clients opening the
//! same sqlite store is what `matrix-sdk` cannot tolerate. The server forwards
//! the request here, and this loop is the only writer of the slot they share.
//!
//! Starting with no session at all is the normal state of a fresh machine: the
//! lock below says whether a daemon already exists, the login screen brings the
//! first session, and a rejected token degrades to "logged out" rather than
//! killing the supervisor the login screen depends on.

// The per-command async handlers nest several SDK futures (send, edit, reply,
// backfill) inside one per-connection future, and rustc's layout query overflows
// the default depth limit on that stack.
#![recursion_limit = "256"]

use anyhow::Context;
use aura_core::Event;
use aura_daemon::sync::Shared;
use aura_daemon::{instance, server, session, sync};
use matrix_sdk::Client;
use std::sync::Arc;
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;

/// The sync loop, as the supervisor tracks it.
///
/// `None` while logged out: there is no session to sync with, and the
/// supervisor parks instead of spinning.
type SyncTask = JoinHandle<anyhow::Result<()>>;

/// What woke the supervisor.
enum Wake {
    /// A login or logout arrived from the socket.
    Change(Option<server::SessionChange>),
    /// The sync loop finished on its own, which is fatal.
    Sync(anyhow::Result<()>),
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "aura_daemon=info,aura_core=info".into()),
        )
        .init();

    let mut options = session::Options::from_env().context("loading Aura configuration")?;
    tracing::info!(homeserver = %options.config.homeserver, "starting aura-daemon");

    // First act, before anything is opened: a second daemon must be refused
    // here, while the only cost of losing the race is a few milliseconds of
    // work. `aura login` on a daemonless machine takes the same lock, so the
    // store can never belong to two processes.
    let _instance = instance::acquire(&options.socket)?;

    // A session saved against a non-configured homeserver travels with its
    // URL: the client must be built for the server that issued the token,
    // before anything asks that token to be restored.
    let mut saved =
        session::load_session(&options.state.session).context("reading the saved session")?;
    if let Some(session) = saved.as_mut()
        && let Some(homeserver) = session.homeserver.take()
    {
        options.config.homeserver = homeserver;
    }

    // Create the shared state and event channel early, so the session build
    // can report fine-grained steps (encryption prep, key loading) to any
    // attached TUIs. The publisher is spawned later inside `sync::run`.
    let shared = Arc::new(Shared::default());
    let (event_tx, _event_rx) = sync::event_channel();

    // Publish a disconnected status before touching the network, so the bar
    // widget has something valid to read while the session is being restored.
    let status = session::publish_initial(&options)?;
    tracing::info!(connected = status.connected, "initial status published");

    // No session is a state the daemon lives in, not an error: the TUI's login
    // screen is what brings the first one. Only a session that exists and is
    // rejected is worth saying out loud, and even that keeps the supervisor
    // alive so a re-login can happen over the socket.
    let (client, refusal) = match saved {
        None => (None, "not logged in; press L to log in"),
        Some(_) => {
            let client = session::build_client(&options, Some(Arc::clone(&shared))).await?;
            if session::restore(&client, &options.state.session, Some(Arc::clone(&shared))).await? {
                (Some(client), "")
            } else {
                // Dropping the client closes the store again; the file stays
                // where it is, for `aura doctor` to report.
                (None, "the saved session was rejected; press L to log in")
            }
        }
    };

    // Seed the in-memory status from the file so the first sync publish
    // carries forward previews and activity from the previous run.
    shared.seed_from_file(&options.state.status);

    // One slot, shared with the socket server: commands hold the read guard
    // while they run, so taking the write lock here waits for in-flight
    // commands and the old client is gone before the store is opened again.
    let slot: server::SessionSlot = Arc::new(RwLock::new(client));
    if slot.read().await.is_none() {
        // Memory and file together: a sessionless daemon must look like one to
        // the bar and to `aura status`, not like a healthy account with no
        // rooms yet.
        let status = shared.record_logged_out(refusal);
        if let Err(error) = session::publish(&options, &status) {
            tracing::warn!(%error, "could not publish the sessionless status");
        }
    }
    let (change_tx, mut changes) = mpsc::unbounded_channel::<server::SessionChange>();

    let socket_task = tokio::spawn({
        let shared = Arc::clone(&shared);
        let slot = Arc::clone(&slot);
        let event_tx = event_tx.clone();
        let socket = options.socket.clone();
        let link_opener = options.config.link_opener.clone();
        let media_opener = options.config.media_opener.clone();
        async move {
            server::serve(
                slot,
                shared,
                event_tx,
                socket,
                change_tx,
                link_opener,
                media_opener,
            )
            .await
        }
    });

    let mut syncing: Option<SyncTask> = None;
    let result: anyhow::Result<()> = loop {
        // (Re)start as soon as there is a session to sync with: a login makes
        // one available, a logout takes it away.
        if syncing.is_none()
            && let Some(client) = slot.read().await.as_ref().cloned()
        {
            syncing = Some(tokio::spawn(sync::run(
                Arc::clone(&shared),
                client,
                options.state.status.clone(),
                event_tx.clone(),
                options.config.clone(),
            )));
        }

        let wake = tokio::select! {
            change = changes.recv() => Wake::Change(change),
            stopped = wait_for_sync(&mut syncing) => Wake::Sync(stopped),
        };

        match wake {
            // The server holds the only sender; losing it means the socket is
            // gone and nothing can drive a session change any more.
            Wake::Change(None) => break Err(anyhow::anyhow!("the socket server stopped")),
            Wake::Change(Some(change)) => {
                apply_change(
                    change,
                    &mut options,
                    Arc::clone(&shared),
                    &slot,
                    &mut syncing,
                )
                .await;
            }
            // A finished sync loop is fatal, exactly as it always was: only
            // this supervisor stops a loop, and that is not an error path.
            Wake::Sync(finished) => break finished,
        }
    };

    socket_task.abort();
    stop_sync(&mut syncing).await;

    if let Err(error) = &result {
        // Publish before reporting: the bar reads the file, not the exit code, so
        // a failure that leaves `connected: true` behind would look like a healthy
        // account until the user noticed stale counts.
        session::publish_disconnected(&options, &format!("{error:#}"));
    }

    result.context("sync loop stopped")
}

/// Waits for the running sync loop to finish.
///
/// Never resolves while there is no loop: a logged-out daemon parks here until
/// a session change arrives instead of spinning on a task that is not there.
async fn wait_for_sync(syncing: &mut Option<SyncTask>) -> anyhow::Result<()> {
    let Some(task) = syncing.as_mut() else {
        return std::future::pending::<anyhow::Result<()>>().await;
    };
    let outcome = task.await;
    // Taken out so nothing ever awaits a finished handle a second time.
    *syncing = None;
    match outcome {
        Ok(result) => result,
        Err(error) => Err(anyhow::anyhow!("sync task failed: {error}")),
    }
}

/// Stops the sync loop and, with it, the publisher it spawned.
///
/// Aborting drops the task at its next await point, which drops its clone of
/// the client; awaiting the handle is what waits for that drop, so the store is
/// closed before a login opens it again.
async fn stop_sync(syncing: &mut Option<SyncTask>) {
    if let Some(task) = syncing.take() {
        task.abort();
        // Cancellation is the expected outcome, so there is no error to report.
        let _ = task.await;
    }
}

/// Performs a session change from the socket, always answering the server.
///
/// The reply goes back even when the change fails: the TUI closes its login
/// popup on Enter, so silence would leave the user staring at a screen that
/// looks like it ignored them.
async fn apply_change(
    change: server::SessionChange,
    options: &mut session::Options,
    shared: Arc<Shared>,
    slot: &server::SessionSlot,
    syncing: &mut Option<SyncTask>,
) {
    match change {
        server::SessionChange::Login {
            user,
            password,
            homeserver,
            reply,
        } => {
            // The store belongs to one client at a time. Taking the slot
            // waits for in-flight commands to drop their guards, stopping
            // the loop drops its own clones -- and only then is the store
            // free for the build below.
            let previous = slot.write().await.take();
            stop_sync(syncing).await;
            drop(previous);

            // A login may aim elsewhere (`aura login --homeserver`); on a
            // scoped copy, so the supervisor's own configuration only follows
            // it once the credentials actually worked.
            let mut login_options = options.clone();
            if let Some(homeserver) = homeserver {
                login_options.config.homeserver = homeserver;
            }

            match session::login_fresh(&login_options, &user, &password, Some(Arc::clone(&shared)))
                .await
            {
                Ok(client) => {
                    // Where the session now lives is where recovery and the
                    // next start must look for it.
                    options.config.homeserver = login_options.config.homeserver;
                    // The old account's rooms and ordering must not bleed
                    // into the new one's first publish.
                    shared.reset_for_session();
                    // Memory and file together: the bar widget reads the
                    // file, and it must not keep showing the previous
                    // account's rooms until the new sync lands.
                    let status = shared.published_status();
                    if let Err(error) = session::publish(options, &status) {
                        tracing::warn!(%error, "could not publish the reset status");
                    }
                    *slot.write().await = Some(client);
                    let _ = reply.send(Ok(()));
                }
                Err(error) => {
                    tracing::warn!(%error, "login refused");
                    let message = format!("login failed: {error:#}");
                    // The session file is only ever written on success, so
                    // the account that was logged in is still there to
                    // come back to -- and if it is not, the daemon just
                    // stays logged out instead of dying.
                    if let Some(previous) = recover(options).await {
                        *slot.write().await = Some(previous);
                    } else {
                        // `build_client` reported "preparing encryption" before
                        // the credentials were even sent. With no session to
                        // fall back on, that left the shared status frozen at
                        // that step (phase Syncing, no rooms), so the TUI kept
                        // its welcome screen on "preparing encryption…" long
                        // after the login was refused. Retype the status to the
                        // logged-out state the attempt really ended in.
                        let status = shared.record_logged_out(&message);
                        if let Err(error) = session::publish(options, &status) {
                            tracing::warn!(%error, "could not publish the logged-out status");
                        }
                    }
                    let _ = reply.send(Err(message));
                }
            }
        }
        server::SessionChange::Logout { reply } => {
            let previous = slot.write().await.take();
            stop_sync(syncing).await;
            drop(previous);

            // Forgetting the tokens is the whole of the logout, here and
            // in `aura logout`: the homeserver keeps the device, and
            // revoking it server-side would be a different promise.
            if let Err(error) = session::forget_session(&options.state.session) {
                tracing::warn!(%error, "could not remove the session file");
            }
            let status = shared.record_logged_out("logged out; press L to log in");
            if let Err(error) = session::publish(options, &status) {
                // The in-memory status is still right, and the next login
                // republishes; only the bar widget reads this file.
                tracing::warn!(%error, "could not publish the logged-out status");
            }
            let _ = reply.send(Ok(()));
        }
        server::SessionChange::BootstrapCrossSigning { password, reply } => {
            // `matrix-sdk` deadlocks this against a running `/sync` loop, so
            // the loop is stopped for the duration; leaving `syncing` at `None`
            // is what lets the supervisor start it again on its next turn. The
            // read guard only keeps a logout from swapping the session out from
            // under the operation.
            stop_sync(syncing).await;
            let guard = slot.read().await;
            let events = match guard.as_ref() {
                Some(client) => server::bootstrap_cross_signing(client, password.as_deref()).await,
                None => cross_signing_not_logged_in(),
            };
            drop(guard);
            let _ = reply.send(events);
        }
        server::SessionChange::ResetIdentity { password, reply } => {
            // Same hand-off and same reason as the bootstrap above.
            stop_sync(syncing).await;
            let guard = slot.read().await;
            let events = match guard.as_ref() {
                Some(client) => server::reset_identity(client, &password).await,
                None => cross_signing_not_logged_in(),
            };
            drop(guard);
            let _ = reply.send(events);
        }
    }
}

/// The answer a cross-signing change gets when the session vanished before the
/// supervisor could run it.
fn cross_signing_not_logged_in() -> Vec<Event> {
    vec![Event::CrossSigningFailed {
        reason: "not logged in; press L to log in".to_string(),
    }]
}

/// The session that was active before a failed login, if it still works.
async fn recover(options: &session::Options) -> Option<Client> {
    let client = session::build_client(options, None).await.ok()?;
    match session::restore(&client, &options.state.session, None).await {
        Ok(true) => Some(client),
        Ok(false) => {
            tracing::warn!("the previous session could not be restored");
            None
        }
        Err(error) => {
            tracing::warn!(%error, "recovering the previous session failed");
            None
        }
    }
}
