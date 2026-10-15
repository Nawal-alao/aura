//! The daemon half of key backup and recovery.
//!
//! End-to-end encryption puts the account's history behind a set of secrets --
//! the cross-signing keys and the key-backup key -- that live on the homeserver
//! encrypted under one recovery key. A new device that never sees that key can
//! read new messages but not the ones that came before it. This module owns the
//! two ways back in: creating the recovery key, and unlocking the account with
//! one.
//!
//! Every function answers with events rather than errors: a failure here is
//! something the reader has to act on (a wrong key, a backup that already
//! exists), not a reason to drop their connection. Only a missing session is an
//! error, and that is the server's [`NotLoggedIn`](super::NotLoggedIn) path.
//!
//! The recovery key is passed through and never kept: it is not written to the
//! store, the status file or the log, so the only copy is the one the reader
//! writes down.

use aura_core::Event;
use matrix_sdk::Client;
use matrix_sdk::encryption::CrossSigningResetAuthType;
use matrix_sdk::encryption::recovery::RecoveryState;
use matrix_sdk::ruma::api::client::uiaa;

/// Reports where key backup and recovery stand.
pub(super) async fn status(client: &Client) -> Vec<Event> {
    let enabled = matches!(
        client.encryption().recovery().state(),
        RecoveryState::Enabled
    );

    // Best effort: an offline daemon still knows whether *it* holds the secrets,
    // and a status check is not worth failing over a round trip that cannot be
    // made. A `false` here reads as "no backup known", which is the safe default
    // for the one decision the reader makes from it.
    let backup_on_server = client
        .encryption()
        .backups()
        .exists_on_server()
        .await
        .unwrap_or(false);

    vec![Event::RecoveryStatus {
        enabled,
        backup_on_server,
    }]
}

/// Creates a recovery key, and the server-side key backup if there is none.
pub(super) async fn enable(client: &Client, passphrase: Option<&str>) -> Vec<Event> {
    let recovery = client.encryption().recovery();
    let mut enable = recovery.enable();
    if let Some(passphrase) = passphrase {
        enable = enable.with_passphrase(passphrase);
    }

    match enable.await {
        Ok(key) => vec![
            // The key travels first so the client shows it even if the follow-up
            // notice is missed or the connection drops on the next line.
            Event::RecoveryKey { key },
            Event::RecoveryDone {
                message: "recovery enabled".to_string(),
            },
        ],
        Err(error) => vec![Event::RecoveryFailed {
            reason: enable_failure(&error),
        }],
    }
}

/// Unlocks the account's secrets with a recovery key or passphrase.
pub(super) async fn recover(client: &Client, key: &str) -> Vec<Event> {
    let recovery = client.encryption().recovery();
    match recovery.recover(key).await {
        Ok(()) => vec![Event::RecoveryDone {
            message: "recovery complete".to_string(),
        }],
        Err(error) => vec![Event::RecoveryFailed {
            reason: format!("could not recover: {error}"),
        }],
    }
}

/// Turns the one expected setup failure into advice instead of an error string.
///
/// "A backup already exists" is not a bug: it means this account is already set
/// up elsewhere, and the way forward is [`RecoveryRecover`](aura_core::Command::RecoveryRecover),
/// not calling enable again. Spelling that out saves the reader from a message
/// that reads like a crash.
fn enable_failure(error: &matrix_sdk::encryption::recovery::RecoveryError) -> String {
    use matrix_sdk::encryption::recovery::RecoveryError;
    match error {
        RecoveryError::BackupExistsOnServer => {
            "a key backup already exists on the server; use :recovery recover <key>".to_string()
        }
        other => format!("could not enable recovery: {other}"),
    }
}

/// Regenerates the cross-signing identity, proving it with `password`.
///
/// [`Recovery::reset_identity`] starts by deleting the server-side key backup
/// and marking secret storage disabled -- the keys on record are gone either
/// way -- then uploads a fresh set of cross-signing keys. That upload is what
/// needs the password: the homeserver answers with an interactive-auth
/// challenge naming a flow the reader has to complete. The fresh identity's
/// private keys land back in the account's secret store, under the recovery
/// key that already exists, and a new backup is created. Other sessions of the
/// account must be verified again, which is the price of repairing an identity
/// the server no longer holds.
pub(super) async fn reset_identity(client: &Client, password: &str) -> Vec<Event> {
    let recovery = client.encryption().recovery();
    let handle = match recovery.reset_identity().await {
        Ok(handle) => handle,
        Err(error) => {
            return vec![Event::CrossSigningFailed {
                reason: format!("could not reset identity: {error}"),
            }];
        }
    };

    // No interactive auth demanded -- nothing left to do, the reset and the
    // backup re-enable are already done.
    let Some(handle) = handle else {
        return vec![Event::CrossSigningDone {
            message: "identity reset, cross-signing uploaded".to_string(),
        }];
    };

    let auth = match handle.auth_type() {
        CrossSigningResetAuthType::Uiaa(response) => {
            let Some(user) = client.user_id() else {
                return vec![Event::CrossSigningFailed {
                    reason: "no user id while answering the interactive-auth challenge".to_string(),
                }];
            };
            let mut password = uiaa::Password::new(
                uiaa::MatrixUserIdentifier::from(user.to_owned()).into(),
                password.to_string(),
            );
            password.session = response.session.clone();
            uiaa::AuthData::Password(password)
        }
        // An OAuth-issued appointment would need a browser the TUI does not have.
        CrossSigningResetAuthType::OAuth(_) => {
            return vec![Event::CrossSigningFailed {
                reason: "the homeserver wants OAuth approval; reset the identity from a
                        client that can open a browser"
                    .to_string(),
            }];
        }
    };

    match handle.reset(Some(auth)).await {
        Ok(()) => vec![Event::CrossSigningDone {
            message: "identity reset, cross-signing uploaded".to_string(),
        }],
        Err(error) => vec![Event::CrossSigningFailed {
            reason: format!("could not finish the identity reset: {error}"),
        }],
    }
}
