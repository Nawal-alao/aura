//! Device verification, as the reader drives it from the command line.
//!
//! Verification is a conversation spread over several round trips: a request
//! goes out (or arrives), emoji appear, and someone confirms or cancels. None of
//! that fits in a single keypress, so the reader steers it with `:` commands and
//! the daemon answers through [`Event`](aura_core::Event)s. This module owns that
//! little state machine and the wording of every notice, so the command line and
//! the event loop only forward what happened instead of reasoning about it.

use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::ui::App;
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

/// What the verification window should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationView {
    pub other_user_id: String,
    pub other_device_id: String,
    /// The 7 SAS emoji, each as "symbol name" (or symbol only).
    pub emoji: Vec<String>,
    /// Whether our side has confirmed and we're waiting for the other device.
    pub waiting_other: bool,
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
    /// The window content for the active/waiting flow.
    view: Option<VerificationView>,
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
        self.view = None;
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
        if let Some(view) = &mut self.view {
            view.waiting_other = true;
        }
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
        self.view = None;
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
        self.view = Some(VerificationView {
            other_user_id: other_user_id.to_string(),
            other_device_id: other_device_id.to_string(),
            emoji: Vec::new(),
            waiting_other: false,
        });
        format!("verification started with {other_user_id} ({other_device_id})")
    }

    /// Shows the emoji, but only for the flow actually on screen.
    pub fn emoji(&mut self, transaction_id: &str, emoji: &[String]) -> Option<String> {
        if !self.for_flow(transaction_id) {
            return None;
        }
        if let Some(view) = &mut self.view {
            view.emoji = emoji.to_vec();
        }
        Some(format!("verify emojis: {}", emoji.join(" ")))
    }

    /// The verification window content, when a flow is active.
    pub fn view(&self) -> Option<&VerificationView> {
        self.view.as_ref()
    }

    /// Reports a completed flow and clears it.
    pub fn done(&mut self, transaction_id: &str) -> Option<String> {
        let cleared = self.clear(transaction_id);
        if cleared {
            self.view = None;
        }
        cleared.then(|| "verification completed".to_string())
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
        if clear || self.view.is_some() {
            // if we cleared active or it was related, drop view
        }
        if clear {
            self.view = None;
        }
        clear.then(|| format!("verification cancelled: {reason}"))
    }

    /// Whether `transaction_id` names the flow currently under way.
    fn for_flow(&self, transaction_id: &str) -> bool {
        self.active
            .as_ref()
            .is_some_and(|flow| flow.transaction_id == transaction_id)
    }

    /// True when there is a flow window to show.
    pub fn is_active(&self) -> bool {
        self.view.is_some()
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

/// Draws the verification window while a flow is active.
pub fn draw_verification(frame: &mut Frame, app: &App, area: Rect) {
    let Some(view) = app.verification.view() else {
        return;
    };
    let styles = &app.styles;

    let width = 72.min(area.width.saturating_sub(4)).max(30);
    let height = 12.min(area.height.saturating_sub(2)).max(9);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(" verification ", styles.accent))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(styles.focus_border)
        .style(styles.surface);
    frame.render_widget(block, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        format!("With {} ({})", view.other_user_id, view.other_device_id),
        styles.foreground,
    )));
    lines.push(Line::from(Span::raw("")));
    if view.emoji.is_empty() {
        lines.push(Line::from(Span::styled(
            "Waiting for the emoji…",
            styles.muted,
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Compare these emojis on both devices:",
            styles.muted,
        )));
        // Show emojis in one line and names in another.
        let symbols = view
            .emoji
            .iter()
            .map(|e| e.split_whitespace().next().unwrap_or(e))
            .collect::<Vec<_>>()
            .join("   ");
        let names = view
            .emoji
            .iter()
            .map(|e| {
                let mut parts = e.split_whitespace();
                let _sym = parts.next();
                parts.collect::<Vec<_>>().join(" ")
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(Line::from(Span::styled(symbols, styles.foreground)));
        lines.push(Line::from(Span::styled(names, styles.help_text)));
    }
    lines.push(Line::from(Span::raw("")));
    if view.waiting_other {
        lines.push(Line::from(Span::styled(
            "Waiting for the other device…",
            styles.muted,
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "They match: type :confirm",
            styles.own,
        )));
    }
    lines.push(Line::from(Span::styled(
        "Cancel: type :cancel",
        styles.help_text,
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .style(styles.surface)
            .wrap(Wrap { trim: false }),
        inner,
    );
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
        assert!(verification.view().unwrap().waiting_other);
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
    fn emoji_are_stored_for_the_active_flow() {
        let mut verification = Verification::default();
        verification.started("flow-1", "@bob:example.com", "DEVICE");
        let emoji = vec!["🐶 Dog".to_string(), "🐱 Cat".to_string()];
        let line = verification.emoji("flow-1", &emoji).expect("emoji");
        assert!(line.contains("🐶 Dog"));
        let view = verification.view().expect("view");
        assert_eq!(view.emoji.len(), 2);
        assert_eq!(view.other_user_id, "@bob:example.com");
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
        assert!(verification.view().is_none());
    }
}
