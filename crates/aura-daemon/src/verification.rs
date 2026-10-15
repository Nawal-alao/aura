//! Noticing device-verification requests that other devices send us.
//!
//! A request to verify arrives as a to-device event (`m.key.verification.request`),
//! and the SDK hands the sync loop every to-device event it processed. Nothing
//! else in the daemon looks at that list, so this is the one place that turns a
//! request into the [`Event::VerificationNeeded`] broadcast a client can act on:
//! the initiator's user id and the transaction id that later names the flow.
//!
//! The flow itself lives in [`crate::server::verify`]; this module only notices
//! that one has been asked for, so the acceptor has something to accept.

use aura_core::Event;
use matrix_sdk::deserialized_responses::ProcessedToDeviceEvent;
use matrix_sdk::ruma::events::AnyToDeviceEvent;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::sync::SyncResponse;
use tokio::sync::broadcast;

/// Broadcasts a [`Event::VerificationNeeded`] for every request in `response`.
pub fn announce(response: &SyncResponse, events: &broadcast::Sender<Event>) {
    if !response.to_device.is_empty() {
        tracing::info!(count = response.to_device.len(), "to-device events in sync");
        for event in &response.to_device {
            match event {
                ProcessedToDeviceEvent::PlainText(raw) => {
                    tracing::info!(kind = "plain", ty = ?event_type(raw), "to-device event")
                }
                ProcessedToDeviceEvent::Decrypted { raw, .. } => {
                    tracing::info!(kind = "decrypted", ty = ?event_type(raw), "to-device event")
                }
                ProcessedToDeviceEvent::UnableToDecrypt { utd_info, .. } => {
                    tracing::info!(kind = "utd", reason = ?utd_info, "to-device event")
                }
                ProcessedToDeviceEvent::Invalid(_) => {
                    tracing::info!(kind = "invalid", "to-device event")
                }
            }
        }
    }
    for (user_id, transaction_id) in requests(response) {
        tracing::info!(%user_id, %transaction_id, "announcing verification request");
        let _ = events.send(Event::VerificationNeeded {
            user_id,
            transaction_id,
        });
    }
    // A cancellation can arrive for a request that never became a flow -- the
    // other side declining, above all. Forwarding it is what lets a client clear
    // a notice it is still showing; without it the notice would sit there until
    // something else replaced it.
    for (transaction_id, reason) in cancellations(response) {
        tracing::info!(%transaction_id, %reason, "forwarding verification cancellation");
        let _ = events.send(Event::VerificationCancelled {
            transaction_id,
            reason,
        });
    }
}

/// The `type` field of a raw to-device event, for diagnostics.
fn event_type(raw: &Raw<AnyToDeviceEvent>) -> Option<String> {
    raw.get_field::<String>("type").ok().flatten()
}

/// The `(user_id, transaction_id)` of every verification request in `response`.
fn requests(response: &SyncResponse) -> Vec<(String, String)> {
    response
        .to_device
        .iter()
        .filter_map(raw_event)
        .filter_map(request)
        .collect()
}

/// The `(transaction_id, reason)` of every cancel in `response`.
fn cancellations(response: &SyncResponse) -> Vec<(String, String)> {
    response
        .to_device
        .iter()
        .filter_map(raw_event)
        .filter_map(cancellation)
        .collect()
}

/// The flow id and reason of a to-device event, if it is a verification cancel.
fn cancellation(raw: &Raw<AnyToDeviceEvent>) -> Option<(String, String)> {
    let AnyToDeviceEvent::KeyVerificationCancel(cancel) = raw.deserialize().ok()? else {
        return None;
    };
    Some((
        cancel.content.transaction_id.to_string(),
        cancel.content.reason.clone(),
    ))
}

/// The raw event behind a processed to-device event, when there is one.
///
/// A to-device event that could not be decrypted carries no usable content, so
/// it is dropped rather than guessed at.
fn raw_event(event: &ProcessedToDeviceEvent) -> Option<&Raw<AnyToDeviceEvent>> {
    match event {
        ProcessedToDeviceEvent::PlainText(raw) | ProcessedToDeviceEvent::Decrypted { raw, .. } => {
            Some(raw)
        }
        _ => None,
    }
}

/// The sender and flow id of a to-device event, if it is a verification request.
///
/// The sender is not part of the content: it lives on the event wrapper, which
/// is why this reads both halves before deciding.
fn request(raw: &Raw<AnyToDeviceEvent>) -> Option<(String, String)> {
    let AnyToDeviceEvent::KeyVerificationRequest(request) = raw.deserialize().ok()? else {
        return None;
    };
    Some((
        request.sender.to_string(),
        request.content.transaction_id.to_string(),
    ))
}
