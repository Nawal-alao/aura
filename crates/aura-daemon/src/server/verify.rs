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
//! [accept](accept_verification) therefore wait for the SAS to exist before
//! reporting it, so an emoji set is never announced for a flow that is not there.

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
/// A hundred and twenty at [`POLL`] is a minute: long enough for a slow phone to
/// answer, short enough that a request nobody picked up does not hold a task
/// (and its listener) open forever.
const POLLS: u32 = 120;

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
    let sas = await_sas(client, &request, &user_id, &transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification did not start"))?;

    announce_started(&sas, &user_id, &transaction_id, events);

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
    // so wait for it rather than reporting a completion that has not happened.
    let sas = await_sas(client, &request, &user_id, transaction_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("verification did not start"))?;

    announce_started(&sas, &user_id, transaction_id, events);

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
pub(super) async fn confirm_verification(
    client: &Client,
    user_id: &str,
    transaction_id: &str,
    events: &broadcast::Sender<Event>,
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

    let _ = events.send(Event::VerificationDone {
        transaction_id: transaction_id.to_string(),
    });

    Ok(())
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
/// Two listeners rather than one: the emoji are shown once, at the key exchange,
/// and the flow ends separately. A single stream would have to be replayed for a
/// client that attached in between, which the emoji are not worth.
fn watch_sas(sas: SasVerification, transaction_id: String, events: broadcast::Sender<Event>) {
    let emoji_events = events.clone();
    let emoji_transaction = transaction_id.clone();
    let emoji_sas = sas.clone();
    tokio::spawn(async move {
        let mut changes = emoji_sas.changes();
        while let Some(state) = changes.next().await {
            if let SasState::KeysExchanged { .. } = state
                && emoji_sas.can_be_presented()
                && let Some(emoji) = emoji_sas.emoji()
            {
                let emoji: Vec<String> = emoji.iter().map(|e| e.symbol.to_string()).collect();
                let _ = emoji_events.send(Event::VerificationEmoji {
                    transaction_id: emoji_transaction.clone(),
                    emoji,
                });
                break;
            }
        }
    });

    tokio::spawn(async move {
        let mut changes = sas.changes();
        while let Some(state) = changes.next().await {
            match state {
                SasState::Done { .. } => {
                    let _ = events.send(Event::VerificationDone {
                        transaction_id: transaction_id.clone(),
                    });
                    break;
                }
                SasState::Cancelled(cancel_info) => {
                    let _ = events.send(Event::VerificationCancelled {
                        transaction_id: transaction_id.clone(),
                        reason: cancel_info.reason().to_string(),
                    });
                    break;
                }
                _ => {}
            }
        }
    });
}

/// Parses a user id from the wire, naming the failure rather than guessing.
fn parse_user(user_id: &str) -> anyhow::Result<OwnedUserId> {
    UserId::parse(user_id).map_err(|e| anyhow::anyhow!("invalid user id: {e}"))
}
