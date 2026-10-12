//! The login overlay.
//!
//! Its own module because reconnecting is a mode of its own: the draw
//! pass stops showing rooms, the timeline and the composer behind it, and
//! the whole frame becomes two fields and a masked password.

use crate::ui::App;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFocus {
    User,
    Pass,
}

pub fn draw_login(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let popup_area = Rect {
        x: (area.width / 2).saturating_sub(30),
        y: (area.height / 2).saturating_sub(4),
        width: 60.min(area.width),
        height: 9.min(area.height),
    };
    let block = Block::default()
        .title(" login ")
        .borders(Borders::ALL)
        .style(styles.surface);
    frame.render_widget(Clear, popup_area);
    frame.render_widget(block, popup_area);
    let inner = popup_area.inner(Margin {
        vertical: 1,
        horizontal: 2,
    });
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
        ])
        .split(inner);
    // User label
    frame.render_widget(Paragraph::new("Matrix ID (@user:server):"), layout[0]);
    let user_rect = Rect {
        x: layout[0].x,
        y: layout[0].y + 1,
        width: layout[0].width,
        height: 1,
    };
    let user_style = if app.login_focus == LoginFocus::User {
        styles.surface_alt
    } else {
        styles.foreground
    };
    frame.render_widget(
        Paragraph::new(app.login_user.as_str()).style(user_style),
        user_rect,
    );
    if app.login_focus == LoginFocus::User {
        frame.set_cursor_position(ratatui::layout::Position {
            x: user_rect.x + UnicodeWidthStr::width(app.login_user.as_str()) as u16,
            y: user_rect.y,
        });
    }
    // Pass label
    frame.render_widget(Paragraph::new("Password:"), layout[1]);
    let pass_rect = Rect {
        x: layout[1].x,
        y: layout[1].y + 1,
        width: layout[1].width,
        height: 1,
    };
    let pass_style = if app.login_focus == LoginFocus::Pass {
        styles.surface_alt
    } else {
        styles.foreground
    };
    let masked: String = "*".repeat(app.login_pass.chars().count());
    frame.render_widget(Paragraph::new(masked.as_str()).style(pass_style), pass_rect);
    if app.login_focus == LoginFocus::Pass {
        frame.set_cursor_position(ratatui::layout::Position {
            x: pass_rect.x + (app.login_pass.chars().count() as u16),
            y: pass_rect.y,
        });
    }
    let help = "Tab/Shift-Tab: switch  Enter: login  Esc: cancel";
    frame.render_widget(Paragraph::new(help).style(styles.help_text), layout[2]);
}

#[cfg(test)]
mod tests {
    use super::LoginFocus;
    use crate::keymap::Mode;
    use crate::ui::App;
    use aura_core::Status;
    use aura_theme::Theme;

    #[test]
    fn the_login_screen_prefills_the_account_and_forgets_the_password() {
        // Every way in shares one door: after a logout or a rejected session
        // the last username is the likely next one, while the password of the
        // attempt that just failed has no business surviving it.
        let mut app = App::new(
            Theme::default(),
            Status {
                user_id: "@me:matrix.org".to_string(),
                ..Status::default()
            },
        );
        app.login_pass = "stale".to_string();
        app.login_pass_cursor = 5;
        app.login_focus = LoginFocus::Pass;

        app.open_login_screen();

        assert_eq!(app.mode, Mode::Login);
        assert_eq!(app.login_user, "@me:matrix.org");
        assert!(
            app.login_pass.is_empty(),
            "the password of the failed attempt must not survive it"
        );
        assert_eq!(
            app.login_user_cursor,
            app.login_user.len(),
            "the prefilled account is counted at its end, in bytes"
        );
        assert_eq!(
            app.login_pass_cursor, 0,
            "and the emptied one takes its cursor down with it"
        );
        assert_eq!(app.login_focus, LoginFocus::User, "back to the top");
        assert!(app.dirty, "the screen has changed");
    }

    #[test]
    fn the_login_screen_keeps_a_username_already_typed() {
        // Opening the screen twice -- Escape and L again -- must not throw
        // away what was half-typed the first time.
        let mut app = App::new(
            Theme::default(),
            Status {
                user_id: "@me:matrix.org".to_string(),
                ..Status::default()
            },
        );
        app.login_user = "@elsewhere:matrix.org".to_string();
        app.login_user_cursor = app.login_user.len();

        app.open_login_screen();

        assert_eq!(
            app.login_user, "@elsewhere:matrix.org",
            "a typed username beats the prefilled one"
        );
        assert_eq!(
            app.login_user_cursor,
            app.login_user.len(),
            "still a byte index into the same text"
        );
    }
}
