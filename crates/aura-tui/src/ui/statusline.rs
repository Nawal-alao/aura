//! The Neovim-style chrome of the frameless layout: a bufferline of opened
//! rooms on top and a lualine at the bottom.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::keymap::Mode;
use crate::ui::{App, Connection, Pane, compact};

/// How many rooms stay open as tabs.
const MAX_BUFFERS: usize = 6;

/// Records the open room as a tab once the reader is actually in it, so that
/// walking the tree with `j`/`k` does not open one per row.
pub(super) fn track(app: &mut App) {
    if app.pane == Pane::Rooms {
        return;
    }
    let Some(id) = app
        .selected()
        .filter(|room| !room.is_space)
        .map(|room| room.room_id.clone())
    else {
        return;
    };
    if !app.buffers.contains(&id) {
        if app.buffers.len() == MAX_BUFFERS {
            app.buffers.remove(0);
        }
        app.buffers.push(id);
    }
}

pub(super) fn draw_bufferline(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let current = app
        .selected()
        .filter(|room| !room.is_space)
        .map(|room| room.room_id.as_str());
    let mut ids: Vec<&str> = app.buffers.iter().map(String::as_str).collect();
    if let Some(id) = current
        && !ids.contains(&id)
    {
        ids.push(id);
    }

    let mut spans = Vec::new();
    let mut used = 0;
    let mut active_end = 0;
    for id in ids {
        let Some(room) = app.status.rooms.iter().find(|room| room.room_id == id) else {
            continue;
        };
        let active = Some(id) == current;
        let tab = if active { styles.background } else { styles.surface };
        let marker = if active { "\u{258e}" } else { " " };
        let name = if active {
            tab.patch(styles.accent)
        } else {
            tab.patch(styles.muted)
        };
        let dot = if room.counts.unread > 0 { " \u{25cf}" } else { "" };
        let parts = [
            Span::styled(marker, tab.patch(styles.accent)),
            Span::styled(format!(" {}", room.name), name),
            Span::styled(format!("{dot}  "), tab.patch(styles.accent)),
        ];
        used += parts.iter().map(Span::width).sum::<usize>();
        if active {
            active_end = used;
        }
        spans.extend(parts);
    }
    // Scroll sideways so the active tab is never cut off.
    let scroll = active_end.saturating_sub(area.width as usize) as u16;
    frame.render_widget(
        Paragraph::new(Line::from(spans))
            .style(styles.surface)
            .scroll((0, scroll)),
        area,
    );
}

pub(super) fn draw_lualine(frame: &mut Frame, app: &App, area: Rect) {
    let (a, b, c) = app.styles.lualine(app.mode);
    let arrow = |from: ratatui::style::Style, to: ratatui::style::Style| {
        let mut style = to;
        style.fg = from.bg;
        style
    };

    let room = app.selected();
    let location = room.map(|room| room.name.clone()).unwrap_or_default();
    let mut left = vec![
        Span::styled(format!(" {} ", app.mode.label()), a),
        Span::styled("\u{e0b0}", arrow(a, b)),
    ];
    let totals = &app.status.totals;
    if totals.unread > 0 {
        left.push(Span::styled(format!(" \u{f0e0} {} ", compact(totals.unread)), b));
    }
    left.push(Span::styled("\u{e0b0}", arrow(b, c)));
    if let Some(room) = room {
        let lock = if room.encrypted { "\u{f023} " } else { "" };
        left.push(Span::styled(format!(" {lock}{location} "), c));
    }

    let state = match &app.connection {
        Connection::Live => "connected".to_string(),
        Connection::Syncing => "syncing…".to_string(),
        Connection::Connecting => "connecting…".to_string(),
        Connection::Offline(reason) => format!("offline: {reason}"),
        Connection::Preview => "preview".to_string(),
    };
    let hint = match app.mode {
        Mode::Insert => "enter send  esc normal",
        Mode::Command => "enter run  esc cancel",
        _ => "? help  : command",
    };
    let position = format!(
        " {}/{} ",
        app.selected_room + 1,
        app.status.rooms.len().max(1)
    );
    let right = vec![
        Span::styled(format!("{hint}   {state} "), c),
        Span::styled("\u{e0b2}", arrow(b, c)),
        Span::styled(
            match app.status.user_id.as_str() {
                "" => " aura ".to_string(),
                id => format!(" {id} "),
            },
            b,
        ),
        Span::styled("\u{e0b2}", arrow(a, b)),
        Span::styled(position, a),
    ];

    let width: usize = right.iter().map(Span::width).sum();
    frame.render_widget(Paragraph::new(Line::from(left)).style(c), area);
    // A narrow window keeps the mode and the room rather than the right side.
    if (area.width as usize) > width + 30 {
        let right_area = Rect {
            x: area.x + area.width - width as u16,
            width: width as u16,
            ..area
        };
        frame.render_widget(Paragraph::new(Line::from(right)), right_area);
    }
}
