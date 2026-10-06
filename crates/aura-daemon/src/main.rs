//! Daemon entry point.
//!
//! All the logic lives in the library so `aura login` and `aura doctor` can share
//! it; this binary only wires the pieces together and owns process lifetime.

// The per-command async handlers nest several SDK futures (send, edit, reply,
// backfill) inside one per-connection future, and rustc's layout query overflows
// the default depth limit on that stack.
#![recursion_limit = "256"]

use anyhow::Context;
use aura_daemon::sync::Shared;
use aura_daemon::{server, session, sync};
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "aura_daemon=info,aura_core=info".into()),
        )
        .init();

    let options = session::Options::from_env().context("loading Aura configuration")?;
    tracing::info!(homeserver = %options.config.homeserver, "starting aura-daemon");

    // Publish a disconnected status before touching the network, so the bar
    // widget has something valid to read while the session is being restored.
    let status = session::publish_initial(&options)?;
    tracing::info!(connected = status.connected, "initial status published");

    let client = session::build_client(&options).await?;

    // The daemon never prompts: it has no terminal to prompt on. A missing or
    // rejected session is reported and the daemon exits, leaving `status.json`
    // readable so the TUI can tell the user what to do about it.
    if !session::restore(&client, &options.state.session).await? {
        anyhow::bail!(
            "no usable session; run `aura login` first (expected session at {})",
            options.state.session.display()
        );
    }

    // The socket comes up before the first sync so a TUI launched right now can
    // attach and get a snapshot, rather than being refused until the session has
    // completed its first `/sync`.
    let shared = Arc::new(Shared::default());
    let (event_tx, _event_rx) = sync::event_channel();

    let socket_task = tokio::spawn({
        let shared = Arc::clone(&shared);
        let client = client.clone();
        let socket = options.socket.clone();
        let event_tx = event_tx.clone();
        async move { server::serve(client, shared, event_tx, socket).await }
    });

    let result = sync::run(
        Arc::clone(&shared),
        client,
        options.state.status.clone(),
        event_tx.clone(),
    )
    .await;

    socket_task.abort();

    if let Err(error) = &result {
        // Publish before reporting: the bar reads the file, not the exit code, so
        // a failure that leaves `connected: true` behind would look like a healthy
        // account until the user noticed stale counts.
        session::publish_disconnected(&options, &format!("{error:#}"));
    }

    result.context("sync loop stopped")
}
