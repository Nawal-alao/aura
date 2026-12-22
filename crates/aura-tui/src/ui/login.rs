//! The login overlay.
//!
//! Its own module because reconnecting is a mode of its own: the draw
//! pass stops showing rooms, the timeline and the composer behind it, and
//! the whole frame becomes two fields and a masked password.

use crate::ui::App;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFocus {
    User,
    Pass,
}

/// Where a reader with no Matrix account can create one.
/// For the default matrix.org homeserver this points at Element's registration.
/// For a custom homeserver we open the homeserver root (it usually exposes its
/// own registration flow); this never blocks login.
pub fn signup_url(homeserver: &str) -> String {
    let hs = homeserver.trim().trim_end_matches('/');
    let host = hs
        .strip_prefix("https://")
        .or_else(|| hs.strip_prefix("http://"))
        .unwrap_or(hs)
        .split('/')
        .next()
        .unwrap_or("matrix.org");
    if host == "matrix.org" || host.ends_with(".matrix.org") {
        "https://app.element.io/#/register".to_string()
    } else if hs.starts_with("http://") || hs.starts_with("https://") {
        hs.to_string()
    } else {
        "https://app.element.io/#/register".to_string()
    }
}

/// Returns the horizontally scrolled slice of `text` and the cursor's column
/// within a field of `max_width` terminal cells.
fn visible_field(text: &str, cursor_byte: usize, max_width: u16) -> (String, u16) {
    let width = max_width as usize;
    if width == 0 {
        return (String::new(), 0);
    }
    let usable = width.saturating_sub(1);
    let caret = cursor_byte.min(text.len());
    let mut cursor_col = 0usize;
    let mut chars: Vec<(usize, char, usize)> = Vec::new();
    for (idx, ch) in text.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if idx < caret {
            cursor_col += w;
        }
        chars.push((idx, ch, w));
    }
    let scroll = cursor_col.saturating_sub(usable);
    let mut skipped = 0usize;
    let mut shown = String::new();
    let mut shown_w = 0usize;
    let mut rel_cursor = 0usize;
    for (idx, ch, w) in chars {
        if skipped < scroll {
            skipped += w;
            continue;
        }
        if shown_w + w > width {
            break;
        }
        if idx < caret {
            rel_cursor += w;
        }
        shown.push(ch);
        shown_w += w;
    }
    (shown, rel_cursor.min(usable) as u16)
}

pub fn draw_login(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let popup_area = Rect {
        x: (area.width / 2).saturating_sub(34),
        y: (area.height / 2).saturating_sub(5),
        width: 68.min(area.width),
        height: 11.min(area.height),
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
    let (user_shown, user_col) =
        visible_field(app.login_user.as_str(), app.login_user_cursor, user_rect.width);
    frame.render_widget(
        Paragraph::new(user_shown).style(user_style),
        user_rect,
    );
    if app.login_focus == LoginFocus::User && user_rect.width > 0 {
        frame.set_cursor_position(ratatui::layout::Position {
            x: user_rect.x + user_col,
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
    let masked_cursor = app.login_pass[..app.login_pass_cursor.min(app.login_pass.len())]
        .chars()
        .count();
    let (pass_shown, pass_col) = visible_field(&masked, masked_cursor, pass_rect.width);
    frame.render_widget(Paragraph::new(pass_shown).style(pass_style), pass_rect);
    if app.login_focus == LoginFocus::Pass && pass_rect.width > 0 {
        frame.set_cursor_position(ratatui::layout::Position {
            x: pass_rect.x + pass_col,
            y: pass_rect.y,
        });
    }
    let help = "Tab/Shift-Tab: switch  Enter: login  Esc: cancel";
    frame.render_widget(Paragraph::new(help).style(styles.help_text), layout[2]);
    let signup = match aura_core::i18n::system_lang() {
        aura_core::i18n::Lang::Fr => "Pas de compte Matrix ? Ctrl+O : créer un compte (ouvre le navigateur)",
        _ => "No Matrix account? Ctrl+O: create one (opens browser)",
    };
    frame.render_widget(Paragraph::new(signup).style(styles.help_text), layout[3]);
}

#[cfg(test)]
mod tests {
    use super::{LoginFocus, signup_url};
    use crate::keymap::Mode;
    use crate::ui::App;
    use aura_core::Status;
    use aura_theme::Theme;

    #[test]
    fn visible_field_scrolls_and_clamps_cursor() {
        let long = "abcdefghijklmnopqrstuvwxyz";
        let (shown, col) = super::visible_field(long, long.len(), 10);
        assert_eq!(shown.len(), 9, "scroll keeps the tail visible inside width");
        assert_eq!(col, 9, "cursor stays clamped inside the field");
        assert!(shown.ends_with('z'));

        let (mid, mid_col) = super::visible_field(long, 3, 10);
        assert_eq!(mid_col, 3);
        assert!(mid.starts_with('a'));
    }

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

    #[test]
    fn signup_follows_the_configured_homeserver() {
        // A reader on matrix.org is sent to Element; a reader on their own
        // server is sent to that server, where registration actually lives.
        assert_eq!(
            signup_url("https://matrix.org"),
            "https://app.element.io/#/register"
        );
        assert_eq!(
            signup_url("https://matrix-client.matrix.org/"),
            "https://app.element.io/#/register"
        );
        assert_eq!(
            signup_url("https://chat.example.com"),
            "https://chat.example.com"
        );
        assert_eq!(
            signup_url("matrix.org"),
            "https://app.element.io/#/register"
        );
    }
}
