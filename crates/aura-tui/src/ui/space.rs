//! The space hierarchy browser overlay.
//!
//! `S` on a space opens this: the rooms the daemon found in the space, indented
//! by nesting depth, with the rooms the reader is already in marked and the ones
//! they can still join dimmed. It is a modal popup over the timeline -- `j`/`k`
//! walk it, Enter opens a joined room, Esc closes -- with a single line of
//! feedback while the daemon walks the space, and the failure reason in its place
//! when the walk comes back empty-handed.

use aura_core::state::SpaceRoom;
use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::style::Styles;
use crate::ui::App;
use crate::ui::model::{PreviewPane, SpaceBrowser};

/// How wide the popup may grow, in columns. Wider than the theme picker because
/// a room line carries a name and a member count, but still a popup rather than
/// a pane: the room list is what the reader keeps looking at around it.
const MAX_WIDTH: u16 = 72;

/// Draws the browser over the body, if the reader opened one.
pub(super) fn draw_space_browser(frame: &mut Frame, app: &App, area: Rect) {
    let Some(browser) = app.space_browser.as_ref() else {
        return;
    };
    let styles = &app.styles;

    let width = area.width.saturating_sub(4).clamp(20, MAX_WIDTH);
    let height = area.height.saturating_sub(2).max(3);
    let popup = centered(area, width, height);

    // A preview reuses the popup: the room's own name heads it while it is up,
    // and the tree's name heads the list.
    let title = browser
        .preview
        .as_ref()
        .map_or(&browser.name, |pane| &pane.name);

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(styles.focus_border)
        .title(Span::styled(format!(" {title} "), styles.accent))
        .style(styles.surface);
    frame.render_widget(block, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    if inner.height == 0 {
        return;
    }

    // The bottom row of the popup is the key legend; the body gets what is left,
    // so a long list scrolls under a legend that never scrolls away.
    let body_height = inner.height.saturating_sub(1) as usize;
    let lines = match &browser.preview {
        Some(pane) => preview_lines(pane, inner.width, styles),
        None => body_lines(browser, inner.width, body_height, styles),
    };
    frame.render_widget(Paragraph::new(lines).style(styles.surface), inner);

    let legend_area = Rect {
        x: inner.x,
        y: inner.bottom().saturating_sub(1),
        width: inner.width,
        height: 1,
    };
    let legend = if browser.preview.is_some() {
        Line::from(vec![
            Span::styled("J", styles.help_key),
            Span::styled(": join   ", styles.help_text),
            Span::styled("Esc", styles.help_key),
            Span::styled(": back", styles.help_text),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", styles.help_key),
            Span::styled(": open   ", styles.help_text),
            Span::styled("Esc", styles.help_key),
            Span::styled(": close", styles.help_text),
        ])
    };
    frame.render_widget(Paragraph::new(legend).style(styles.surface), legend_area);
}

/// The lines a preview shows: the wait, the failure, or the room's details.
///
/// The metadata is what the server will say about a room before the reader is in
/// it. History is reported, not fetched -- the SDK has no unjoined-message call
/// -- so the panel ends with what it can honestly say: that reading still takes
/// a join, whatever the visibility is.
fn preview_lines(pane: &PreviewPane, width: u16, styles: &Styles) -> Vec<Line<'static>> {
    if pane.is_loading() {
        return vec![Line::from(Span::styled("loading room…", styles.muted))];
    }
    if let Some(error) = &pane.error {
        return vec![Line::from(Span::styled(error.clone(), styles.danger))];
    }
    let Some(preview) = &pane.preview else {
        return Vec::new();
    };

    let mut lines = Vec::new();
    let members = if preview.num_joined_members == 1 {
        "1 member".to_string()
    } else {
        format!("{} members", preview.num_joined_members)
    };
    let mut summary = members;
    if !preview.join_rule.is_empty() {
        summary.push_str(&format!(" · {}", preview.join_rule));
    }
    if preview.is_space {
        summary.push_str(" · space");
    }
    lines.push(Line::from(Span::styled(summary, styles.accent)));

    if let Some(alias) = &preview.canonical_alias {
        lines.push(Line::from(Span::styled(alias.clone(), styles.muted)));
    }

    if let Some(topic) = &preview.topic {
        lines.push(Line::from(""));
        for line in wrap(topic, width) {
            lines.push(Line::from(Span::styled(line, styles.foreground)));
        }
    }

    lines.push(Line::from(""));
    let note = if preview.world_readable {
        "history is public — join to read it here"
    } else {
        "history is members-only"
    };
    lines.push(Line::from(Span::styled(note, styles.muted)));
    lines
}

/// Greedy word wrap to `width` columns, so a long topic stays inside the popup.
fn wrap(text: &str, width: u16) -> Vec<String> {
    let width = width.max(1) as usize;
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let extra = if current.is_empty() {
            word.len()
        } else {
            word.len() + 1
        };
        if !current.is_empty() && current.len() + extra > width {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// The lines above the legend: the loading word, the failure, or the list.
fn body_lines(
    browser: &SpaceBrowser,
    width: u16,
    height: usize,
    styles: &Styles,
) -> Vec<Line<'static>> {
    if browser.loading {
        return vec![Line::from(Span::styled("loading rooms…", styles.muted))];
    }
    if let Some(error) = &browser.error {
        return vec![Line::from(Span::styled(error.clone(), styles.danger))];
    }
    if browser.rooms.is_empty() {
        return vec![Line::from(Span::styled(
            "this space has no rooms to show",
            styles.muted,
        ))];
    }

    // Window the list on the cursor: a space longer than the popup scrolls so
    // the highlighted row is always on screen.
    let offset = if height == 0 || browser.selected < height {
        0
    } else {
        browser.selected + 1 - height
    };
    browser
        .rooms
        .iter()
        .enumerate()
        .skip(offset)
        .take(height.max(1))
        .map(|(index, room)| room_line(room, index == browser.selected, width, styles))
        .collect()
}

/// One room: its indent, its marker, its name, and what fits after it.
///
/// A joined room is drawn in the foreground and a joinable one dimmed, so the
/// reader can tell at a glance where they already are. The marker is the same
/// distinction in one cell: a dot for a room they hold, a `+` for one to add.
fn room_line(room: &SpaceRoom, selected: bool, width: u16, styles: &Styles) -> Line<'static> {
    let text_style = if selected {
        styles.selection
    } else if room.joined {
        styles.foreground
    } else {
        styles.muted
    };
    let meta_style = if selected {
        styles.selection
    } else {
        styles.muted
    };

    let mut spans = vec![Span::styled(
        format!(
            "{}{} {}",
            "  ".repeat(room.depth as usize),
            if room.joined { "•" } else { "+" },
            room.name
        ),
        text_style,
    )];

    // What is left after the name, minus the gap in front of it; the member
    // count is the more useful of the two, so it is kept and the topic clipped.
    let mut used = spans[0].content.width() as u16;
    if room.num_joined_members > 0 {
        let members = format!("  {} members", room.num_joined_members);
        used += members.width() as u16;
        spans.push(Span::styled(members, meta_style));
    }
    if let Some(topic) = &room.topic {
        let room_left = width.saturating_sub(used).saturating_sub(2);
        if room_left >= 8 {
            let topic = truncate(topic, room_left as usize);
            spans.push(Span::styled(format!("  {topic}"), meta_style));
        }
    }

    Line::from(spans)
}

/// Clips `text` to `max` display columns, marking the cut with an ellipsis.
fn truncate(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + width > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

/// A rectangle of the given size, centred in `area`.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}
