//! Key backup and recovery, as the reader drives it from the command line.
//!
//! Recovery is not a conversation like verification: the reader asks, the
//! daemon answers once, and the only thing that ever comes back to keep is the
//! recovery key itself. That key is the whole point -- it is the sole way back
//! into the account's history on a new device -- so this module holds it in
//! memory just long enough to put it on screen, and never writes it anywhere.
//!
//! The verbs live here rather than in the general table because their wording
//! and their little bit of state (the key on screen) are one concern.

use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::ui::App;
use crate::ui::Effect;
use crate::ui::model::command_args;

/// The recovery key waiting to be read off the screen, if any.
///
/// `None` means there is nothing to show; the key is taken out and dropped the
/// moment the reader dismisses the overlay, so it does not linger in the process
/// after it has served its purpose.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recovery {
    key: Option<String>,
}

impl Recovery {
    /// Runs the `:recovery` verb, or returns `None` for any other.
    ///
    /// The sub-verb is the first word after `recovery`: `status`, `enable` (with
    /// an optional passphrase) or `recover` (with the key).
    pub fn command(&mut self, command: &str, line: &str) -> Option<Result<Effect, String>> {
        if command != "recovery" {
            return None;
        }
        let rest = command_args(line);
        let mut parts = rest.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or_default();
        let argument = parts.next().unwrap_or_default().trim();

        let outcome = match sub {
            "" => Err(Self::usage()),
            "status" => Ok(Effect::RecoveryStatus),
            "enable" => {
                // Nothing after `enable` means the key is the only way back;
                // anything there becomes a passphrase the user can remember.
                Ok(Effect::RecoveryEnable {
                    passphrase: (!argument.is_empty()).then(|| argument.to_string()),
                })
            }
            "recover" => {
                if argument.is_empty() {
                    Err("usage: :recovery recover <recovery key>".to_string())
                } else {
                    Ok(Effect::RecoveryRecover {
                        key: argument.to_string(),
                    })
                }
            }
            other => Err(format!(
                "unknown recovery action: {other}\n{}",
                Self::usage()
            )),
        };
        Some(outcome)
    }

    /// The line shown for a bare or mistyped `:recovery`.
    fn usage() -> String {
        "usage: :recovery status | enable [passphrase] | recover <key>".to_string()
    }

    /// The recovery key on screen, if the reader has not dismissed it yet.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }

    /// Takes the recovery key off the screen, if there is one.
    pub fn dismiss(&mut self) -> bool {
        self.key.take().is_some()
    }

    /// Reports where recovery stands.
    pub fn status(&self, enabled: bool, backup_on_server: bool) -> String {
        let storage = if enabled { "on" } else { "off" };
        let backup = if backup_on_server {
            "a backup exists on the server"
        } else {
            "no backup on the server"
        };
        format!("recovery: secret storage {storage}; {backup}")
    }

    /// Shows a freshly created key, and returns the notice beside it.
    pub fn key_ready(&mut self, key: String) -> String {
        self.key = Some(key);
        "recovery key created — store it somewhere safe".to_string()
    }

    /// Reports a finished action.
    pub fn done(&self, message: &str) -> String {
        message.to_string()
    }
    /// Reports a failed action.
    pub fn failed(&mut self, reason: &str) -> String {
        format!("recovery: {reason}")
    }
}

/// Draws the recovery key, centred over `area`, until the reader dismisses it.
///
/// A modal rather than a status line: the key is long, must be copied exactly,
/// and is shown once. Putting it where it can be scrolled away or overwritten by
/// the next notice would risk the reader losing the only copy that exists.
pub fn draw_key(frame: &mut Frame, app: &App, area: Rect) {
    let Some(key) = app.recovery.key() else {
        return;
    };
    let styles = &app.styles;

    let width = 60.min(area.width);
    // Title border, two blank lines, the key, the warning, the hint, border.
    let height = 7.min(area.height);
    let popup = Rect {
        x: area.width.saturating_sub(width) / 2,
        y: area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(" recovery key ", styles.accent))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(styles.focus_border)
        .style(styles.surface);
    frame.render_widget(block, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let lines = vec![
        Line::from(Span::styled(key.to_string(), styles.foreground)),
        Line::from(Span::styled(
            "This is the only copy. Store it somewhere safe.",
            styles.muted,
        )),
        Line::from(Span::styled("Press any key to dismiss.", styles.help_text)),
    ];
    frame.render_widget(Paragraph::new(lines).style(styles.surface), inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(recovery: &mut Recovery, line: &str) -> Result<Effect, String> {
        recovery
            .command("recovery", line)
            .expect("the recovery verb")
    }

    #[test]
    fn other_verbs_are_not_ours() {
        assert!(Recovery::default().command("join", ":join #room").is_none());
    }

    #[test]
    fn status_enable_and_recover_are_understood() {
        let mut recovery = Recovery::default();
        assert_eq!(
            run(&mut recovery, ":recovery status"),
            Ok(Effect::RecoveryStatus)
        );
        assert_eq!(
            run(&mut recovery, ":recovery enable"),
            Ok(Effect::RecoveryEnable { passphrase: None })
        );
        assert_eq!(
            run(&mut recovery, ":recovery enable mon mot de passe"),
            Ok(Effect::RecoveryEnable {
                passphrase: Some("mon mot de passe".to_string())
            })
        );
        assert_eq!(
            run(&mut recovery, ":recovery recover EsTe 12"),
            Ok(Effect::RecoveryRecover {
                key: "EsTe 12".to_string()
            })
        );
    }

    #[test]
    fn a_missing_argument_is_named_not_guessed() {
        let mut recovery = Recovery::default();
        assert!(run(&mut recovery, ":recovery").is_err());
        assert!(run(&mut recovery, ":recovery recover").is_err());
        assert!(run(&mut recovery, ":recovery nonsense").is_err());
    }

    #[test]
    fn the_key_is_shown_then_forgotten() {
        let mut recovery = Recovery::default();
        recovery.key_ready("EsTe 12".to_string());
        assert_eq!(recovery.key(), Some("EsTe 12"));
        assert!(recovery.dismiss());
        assert_eq!(recovery.key(), None);
        // Dismissing nothing is not an event.
        assert!(!recovery.dismiss());
    }
}
