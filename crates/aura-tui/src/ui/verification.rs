//! Device verification, as the reader drives it from the command line.
//!
//! Verification is a conversation spread over several round trips: a request
//! goes out (or arrives), emoji appear, and someone confirms or cancels. None of
//! that fits in a single keypress, so the reader steers it with `:` commands and
//! the daemon answers through [`Event`](aura_core::Event)s. This module owns that
//! little state machine and the wording of every notice, so the command line and
//! the event loop only forward what happened instead of reasoning about it.

use crate::ui::Effect;
use crate::ui::model::command_args;

/// The pair of ids that name one verification between two users.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Exchange {
    /// The other user's id.
    user_id: String,
    /// The flow id the request was sent with; the daemon calls it a transaction.
    transaction_id: String,
}

/// One verification this client is taking part in.
///
/// Two states are worth telling apart: a request that has arrived but not been
/// answered (`incoming`), and a flow that is under way (`active`). Only the
/// second has emoji to confirm, and only the first has something to accept.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Verification {
    /// A request waiting for `:accept`.
    incoming: Option<Exchange>,
    /// A flow that has started, whether we asked for it or accepted it.
    active: Option<Exchange>,
}

impl Verification {
    /// Runs one of the `:` commands this module answers for.
    ///
    /// Returns `None` for any other verb, so [`App`](crate::ui::App) can fall
    /// through to the rest of the command table without knowing these names.
    /// A usage or precondition problem comes back as `Err`, carrying the line to
    /// show: the module keeps that wording so the two lists cannot drift.
    pub fn command(&mut self, verb: &str, line: &str) -> Option<Result<Effect, String>> {
        let outcome = match verb {
            "verify" => self.start(line),
            "accept" => self.accept(),
            "confirm" => self.confirm(),
            "cancel" => self.cancel(),
            _ => return None,
        };
        Some(outcome)
    }

    /// `:verify <user>` opens a request to the named user's other devices.
    fn start(&mut self, line: &str) -> Result<Effect, String> {
        let user_id = command_args(line);
        if user_id.is_empty() {
            return Err("usage: :verify @user:server".to_string());
        }
        // A fresh request supersedes anything still on screen: one status line
        // cannot tell two verifications apart, and the old ids would shadow it.
        self.incoming = None;
        self.active = None;
        Ok(Effect::StartVerification(user_id))
    }

    /// `:accept` answers the request that is waiting, if there is one.
    fn accept(&mut self) -> Result<Effect, String> {
        let Some(exchange) = self.incoming.take() else {
            return Err("no verification to accept".to_string());
        };
        Ok(Effect::AcceptVerification {
            user_id: exchange.user_id,
            transaction_id: exchange.transaction_id,
        })
    }

    /// `:confirm` agrees that the emoji matched.
    fn confirm(&mut self) -> Result<Effect, String> {
        let Some(exchange) = self.active.as_ref() else {
            return Err("no verification to confirm".to_string());
        };
        Ok(Effect::ConfirmVerification {
            user_id: exchange.user_id.clone(),
            transaction_id: exchange.transaction_id.clone(),
        })
    }

    /// `:cancel` drops whatever is in flight: a waiting request or a live flow.
    fn cancel(&mut self) -> Result<Effect, String> {
        let exchange = self.active.take().or_else(|| self.incoming.take());
        let Some(exchange) = exchange else {
            return Err("no verification to cancel".to_string());
        };
        Ok(Effect::CancelVerification {
            user_id: exchange.user_id,
            transaction_id: exchange.transaction_id,
        })
    }

    /// Records a request that arrived, and returns the line to show.
    pub fn requested(&mut self, user_id: &str, transaction_id: &str) -> String {
        self.incoming = Some(Exchange {
            user_id: user_id.to_string(),
            transaction_id: transaction_id.to_string(),
        });
        format!("verification requested by {user_id} — :accept to answer")
    }

    /// Records that a flow has started, and returns the line to show.
    ///
    /// An accepted request and the flow it became share their transaction id, so
    /// this is also where a waiting request stops being "waiting".
    pub fn started(
        &mut self,
        transaction_id: &str,
        other_user_id: &str,
        other_device_id: &str,
    ) -> String {
        if self
            .incoming
            .as_ref()
            .is_some_and(|request| request.transaction_id == transaction_id)
        {
            self.incoming = None;
        }
        self.active = Some(Exchange {
            user_id: other_user_id.to_string(),
            transaction_id: transaction_id.to_string(),
        });
        format!("verification started with {other_user_id} ({other_device_id})")
    }

    /// Shows the emoji, but only for the flow actually on screen.
    pub fn emoji(&self, transaction_id: &str, emoji: &[String]) -> Option<String> {
        self.for_flow(transaction_id)
            .then(|| format!("verify emojis: {}", emoji.join(" ")))
    }

    /// Reports a completed flow and clears it.
    pub fn done(&mut self, transaction_id: &str) -> Option<String> {
        self.clear(transaction_id)
            .then(|| "verification completed".to_string())
    }

    /// Reports a cancelled or failed flow and clears whatever was in flight.
    pub fn cancelled(&mut self, transaction_id: &str, reason: &str) -> Option<String> {
        // A cancellation can arrive before the flow ever started -- the other
        // side declining a request, say -- so a waiting request is cleared too.
        let clear = self.clear(transaction_id);
        if let Some(incoming) = &self.incoming
            && incoming.transaction_id == transaction_id
        {
            self.incoming = None;
        }
        clear.then(|| format!("verification cancelled: {reason}"))
    }

    /// Whether `transaction_id` names the flow currently under way.
    fn for_flow(&self, transaction_id: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|flow| flow.transaction_id == transaction_id)
    }

    /// Drops the active flow when `transaction_id` names it.
    fn clear(&mut self, transaction_id: &str) -> bool {
        if self.for_flow(transaction_id) {
            self.active = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effect(result: Option<Result<Effect, String>>) -> Result<Effect, String> {
        result.expect("a verification verb")
    }

    #[test]
    fn other_verbs_are_not_ours() {
        let mut verification = Verification::default();
        assert!(verification.command("join", ":join #room").is_none());
    }

    #[test]
    fn verify_names_the_user_and_rejects_an_empty_one() {
        let mut verification = Verification::default();
        assert_eq!(
            effect(verification.command("verify", ":verify @bob:example.com")),
            Ok(Effect::StartVerification("@bob:example.com".to_string()))
        );
        assert_eq!(
            effect(verification.command("verify", ":verify")),
            Err("usage: :verify @user:server".to_string())
        );
    }

    #[test]
    fn accept_answers_a_waiting_request_once() {
        let mut verification = Verification::default();
        verification.requested("@bob:example.com", "flow-1");
        assert_eq!(
            effect(verification.command("accept", ":accept")),
            Ok(Effect::AcceptVerification {
                user_id: "@bob:example.com".to_string(),
                transaction_id: "flow-1".to_string(),
            })
        );
        // The second attempt has nothing left to answer.
        assert!(effect(verification.command("accept", ":accept")).is_err());
    }

    #[test]
    fn confirm_needs_a_flow_that_has_started() {
        let mut verification = Verification::default();
        assert!(effect(verification.command("confirm", ":confirm")).is_err());
        verification.started("flow-1", "@bob:example.com", "DEVICE");
        assert_eq!(
            effect(verification.command("confirm", ":confirm")),
            Ok(Effect::ConfirmVerification {
                user_id: "@bob:example.com".to_string(),
                transaction_id: "flow-1".to_string(),
            })
        );
    }

    #[test]
    fn starting_a_flow_retires_the_waiting_request() {
        let mut verification = Verification::default();
        verification.requested("@bob:example.com", "flow-1");
        verification.started("flow-1", "@bob:example.com", "DEVICE");
        // Accepting now would be accepting something already answered.
        assert!(effect(verification.command("accept", ":accept")).is_err());
    }

    #[test]
    fn cancel_takes_the_waiting_request_or_the_live_flow() {
        let mut verification = Verification::default();
        assert!(effect(verification.command("cancel", ":cancel")).is_err());

        verification.requested("@bob:example.com", "flow-1");
        assert_eq!(
            effect(verification.command("cancel", ":cancel")),
            Ok(Effect::CancelVerification {
                user_id: "@bob:example.com".to_string(),
                transaction_id: "flow-1".to_string(),
            })
        );

        verification.started("flow-2", "@carol:example.com", "PHONE");
        assert_eq!(
            effect(verification.command("cancel", ":cancel")),
            Ok(Effect::CancelVerification {
                user_id: "@carol:example.com".to_string(),
                transaction_id: "flow-2".to_string(),
            })
        );
    }

    #[test]
    fn emoji_and_outcomes_only_answer_the_live_flow() {
        let mut verification = Verification::default();
        assert!(verification.emoji("flow-1", &["🐶".to_string()]).is_none());

        verification.started("flow-1", "@bob:example.com", "DEVICE");
        assert!(verification.emoji("other", &[]).is_none());
        assert_eq!(
            verification.emoji("flow-1", &["🐶".to_string(), "🐱".to_string()]),
            Some("verify emojis: 🐶 🐱".to_string())
        );

        assert_eq!(
            verification.done("flow-1"),
            Some("verification completed".to_string())
        );
        // Cleared: the same flow cannot complete twice.
        assert!(verification.done("flow-1").is_none());
    }

    #[test]
    fn a_cancellation_clears_a_request_that_never_started() {
        let mut verification = Verification::default();
        verification.requested("@bob:example.com", "flow-1");
        assert_eq!(verification.cancelled("flow-1", "no longer needed"), None);
        assert!(verification.incoming.is_none());
    }
}
