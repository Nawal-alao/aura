//! The daemon half of device verification.
//!
//! Verification is a SAS flow: both sides compare a set of emoji and confirm the
//! match. The SDK drives the cryptography, but the decisions -- start, accept,
//! confirm, cancel -- arrive as IPC commands, and the states the SDK reports
//! have to be turned back into events a client can show. This module owns that
//! translation, so the command dispatch stays one line per verb.
//!
//! Two of the verbs only send a message on the reader's behalf; the flow itself
//! runs once both sides have agreed. Both [start](start_verification) and
//! [accept](accept_verification) therefore watch for the SAS in the background
//! and report it only once it exists, so an emoji set is never announced for a
//! flow that is not there -- and the command never blocks on a slow sync.

use std::time::Duration;

use anyhow::Context;
use aura_core::Event;
use matrix_sdk::Client;
use matrix_sdk::encryption::verification::{
    SasState, SasVerification, Verification, VerificationRequest,
};
use matrix_sdk::ruma::{OwnedUserId, UserId};
use tokio::sync::broadcast;
use tokio_stream::StreamExt;

/// How long to wait between looks for the SAS a request becomes.
const POLL: Duration = Duration::from_millis(500);

/// How many polls before a request is declared stuck.
///
/// The wait runs in the background, so its length is not a cost the reader pays
/// on the command line. Six hundred at [`POLL`] is five minutes: a `/sync`
/// response can take tens of seconds to process on a busy account, and the SAS
/// only appears once a later sync carries the other side's answer, so the budget
/// has to span several of those. It still ends, so a request nobody ever picks up
/// does not hold its task and listener open forever.
const POLLS: u32 = 600;

/// Starts a verification flow with another user.
pub(super) async fn start_verification(
    client: &Client,
    user_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let user_id = parse_user(user_id)?;

    let identity = client
        .encryption()
        .get_user_identity(&user_id)
        .await
        .with_context(|| "getting user identity")?
        .ok_or_else(|| anyhow::anyhow!("user identity not found"))?;

    let request = identity
        .request_verification()
        .await
        .with_context(|| "requesting verification")?;

    let transaction_id = request.flow_id().to_string();
    watch_for_sas(
        client.clone(),
        request,
        user_id,
        transaction_id,
        events.clone(),
    );

    Ok(())
}

/// Accepts an incoming verification request.
pub(super) async fn accept_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let user_id = parse_user(user_id)?;

    let request = client
        .encryption()
        .get_verification_request(&user_id, transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification request not found"))?;

    request
        .accept()
        .await
        .with_context(|| "accepting verification")?;

    // Accepting only says yes. The SAS flow starts once both sides have agreed,
    // so watch for it in the background rather than reporting a completion that
    // has not happened.
    watch_for_sas(
        client.clone(),
        request,
        user_id,
        transaction_id.to_string(),
        events.clone(),
    );

    Ok(())
}

/// Cancels an ongoing verification.
pub(super) async fn cancel_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let user_id = parse_user(user_id)?;
    let encryption = client.encryption();

    // A flow can be cancelled before or after it becomes a SAS, and the two live
    // under different lookups.
    if let Some(request) = encryption
        .get_verification_request(&user_id, transaction_id)
        .await
    {
        request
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
///
/// This only confirms our side. The flow is done when the other side confirms too;
/// `watch_sas` emits [`Event::VerificationDone`] once the SAS reaches the real
/// `Done` state.
pub(super) async fn confirm_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    _events: &broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    let user_id = parse_user(user_id)?;

    let verification = client
        .encryption()
        .get_verification(&user_id, transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification not found"))?;

    let sas = verification
        .sas()
        .ok_or_else(|| anyhow::anyhow!("verification is not a SAS flow"))?;

    sas.confirm()
        .await
        .with_context(|| "confirming verification")?;

    Ok(())
}

/// Waits for the SAS in the background, then announces it (or a failure).
///
/// The wait is deliberately off the command path. A `/sync` response can take
/// tens of seconds to process on a busy account, and the SAS only exists once a
/// later sync has carried the other side's answer, so waiting inline would both
/// freeze the client's socket loop and give up on a flow that was merely slow.
/// The reader has the command acknowledged at once and learns the outcome from
/// events when it is actually there.
fn watch_for_sas(
    client: Client,
    request: VerificationRequest,
    user_id: OwnedUserId,
    transaction_id: String,
    events: broadcast::Sender<Event>,
) {
    tokio::spawn(async move {
        match await_sas(&client, &request, &user_id, &transaction_id).await {
            Some(sas) => announce_started(&sas, &user_id, &transaction_id, &events),
            None => {
                let _ = events.send(Event::VerificationCancelled {
                    transaction_id,
                    reason: "no answer from the other device".to_string(),
                });
            }
        }
    });
}

/// Waits for the request to turn into a SAS flow, however it gets there.
///
/// Either side may call `start_sas` once both have agreed, so this looks for the
/// flow the other side may have started as well as starting it here. Waiting on
/// both makes the accept path work whether the initiator starts the flow or
/// leaves it to us.
async fn await_sas(
    client: &Client,
    request: &VerificationRequest,
    user_id: &UserId,
    transaction_id: &str,
) -> Option<SasVerification> {
    for _ in 0..POLLS {
        if let Some(Verification::SasV1(sas)) = client
            .encryption()
            .get_verification(user_id, transaction_id)
            .await
        {
            return Some(sas);
        }
        if request.is_ready()
            && let Ok(Some(sas)) = request.start_sas().await
        {
            return Some(sas);
        }
        tokio::time::sleep(POLL).await;
    }
    None
}

/// Tells the clients the flow has started, and forwards what happens next.
fn announce_started(
    sas: &SasVerification,
    user_id: &UserId,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
) {
    let other_device_id = sas.other_device().device_id().to_string();
    let _ = events.send(Event::VerificationStarted {
        transaction_id: transaction_id.to_string(),
        other_user_id: user_id.to_string(),
        other_device_id,
    });
    watch_sas(sas.clone(), transaction_id.to_string(), events.clone());
}

/// Forwards a started SAS flow's emoji and outcome to the clients.
///
/// A single task so we can read the current state first, then follow changes.
/// This avoids missing the emoji or the terminal state when we subscribe late
/// (the other device may already have advanced the flow).
fn watch_sas(sas: SasVerification, transaction_id: String, events: broadcast::Sender<Event>) {
    tokio::spawn(async move {
        let mut emoji_sent = false;

        // Read the current state before subscribing so we don't miss a state
        // that was already reached (e.g. emojis already available).
        handle_state(sas.state(), &sas, &transaction_id, &events, &mut emoji_sent).await;

        let mut changes = sas.changes();
        while let Some(state) = changes.next().await {
            let done = handle_state(state, &sas, &transaction_id, &events, &mut emoji_sent).await;
            if done {
                break;
            }
        }
    });
}

/// Handles one SAS state. Returns `true` when the flow is terminal.
async fn handle_state(
    state: SasState,
    sas: &SasVerification,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
    emoji_sent: &mut bool,
) -> bool {
    match state {
        // The other device started the SAS and is waiting for us to accept.
        // Accepting is idempotent-ish at this layer; if we already accepted,
        // the SDK will just move on.
        SasState::Started { .. } => {
            if !sas.we_started() {
                let _ = sas.accept().await;
            }
            false
        }
        SasState::KeysExchanged { .. } => {
            if !*emoji_sent && sas.can_be_presented() {
                if let Some(emoji) = sas.emoji() {
                    let emoji: Vec<String> = emoji.iter().map(|e| e.symbol.to_string()).collect();
                    let _ = events.send(Event::VerificationEmoji {
                        transaction_id: transaction_id.to_string(),
                        emoji,
                    });
                    *emoji_sent = true;
                }
            }
            // Also emit emoji if it became presentable later; can_be_presented()
            // may flip after the state was first seen.
            if !*emoji_sent && sas.can_be_presented() {
                if let Some(emoji) = sas.emoji() {
                    let emoji: Vec<String> = emoji.iter().map(|e| e.symbol.to_string()).collect();
                    let _ = events.send(Event::VerificationEmoji {
                        transaction_id: transaction_id.to_string(),
                        emoji,
                    });
                    *emoji_sent = true;
                }
            }
            false
        }
        SasState::Done { .. } => {
            // Only report done when the SAS is actually done.
            if sas.is_done() {
                let _ = events.send(Event::VerificationDone {
                    transaction_id: transaction_id.to_string(),
                });
                true
            } else {
                false
            }
        }
        SasState::Cancelled(cancel_info) => {
            let _ = events.send(Event::VerificationCancelled {
                transaction_id: transaction_id.to_string(),
                reason: cancel_info.reason().to_string(),
            });
            true
        }
        _ => false,
    }
}

/// Parses a user id from the wire, naming the failure rather than guessing.
fn parse_user(user_id: &str) -> anyhow::Result<OwnedUserId> {
    UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))
}
