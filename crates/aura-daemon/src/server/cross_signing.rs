//! The daemon half of finishing the cross-signing setup.
//!
//! Restoring a session skips an identity the server asks to prove with
//! interactive auth (keys already on record), rather than let the startup be
//! held hostage by a challenge only the user can answer. That makes this the
//! second, deliberate half: the reader runs `:bootstrap`, and the daemon
//! answers `[`CrossSigningDone`](aura_core::Event::CrossSigningDone)` when the
//! identity is complete -- usually after one password-assisted round trip.
//!
//! Like the recovery key, the password is passed through to the SDK for the
//! one authenticated request and dropped; it is written neither to the store,
//! the status file nor the log. Every answer is an event rather than an error:
//! a UIA challenge or a wrong password is something the reader has to act on,
//! not a reason to drop their connection.

use aura_core::Event;
use matrix_sdk::Client;

use crate::session::bootstrap_cross_signing;

/// Bootstraps cross-signing, answering the homeserver's interactive-auth
/// challenge with `password` when the server demands one.
pub(super) async fn bootstrap(client: &Client, password: Option<&str>) -> Vec<Event> {
    match bootstrap_cross_signing(client, password, None).await {
        Ok(()) => vec![Event::CrossSigningDone {
            message: "cross-signing set up".to_string(),
        }],
        Err(error) => vec![Event::CrossSigningFailed {
            // `{:#}` keeps the cause chain: a bare `{error}` would show only
            // the "bootstrapping cross-signing" context and hide the reason the
            // homeserver gave (a wrong password, an unmet auth flow).
            reason: format!("{error:#}"),
        }],
    }
}
