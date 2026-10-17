//! The room info pane: what the sidebar only has space to show a name for.
//!
//! Toggled with `A` and docked to the right of the timeline. It draws only what
//! the daemon already publishes in [`RoomSummary`] -- no extra sync, no request
//! the reader did not ask for -- so it can never disagree with the row it is
//! describing.

use aura_core::{RoomKind, RoomSummary};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::style::Styles;
use crate::ui::App;
use crate::ui::panel::{self, Fill};

/// Width the pane claims when open. Fixed rather than proportional: the fields
/// are short, and a wider window should give the extra room to the messages.
///
/// Wide enough for a truncated room id (both ends visible) plus the label
/// column, which the id and the join rule were the tightest fit for.
pub(super) const WIDTH: u16 = 38;

/// The label column, so every value starts at the same offset.
const LABEL_COLUMNS: usize = 10;

/// Columns a value may occupy before it is elided: the pane's inner width minus
/// the label column and the spaces that pad it.
fn value_columns() -> usize {
    (WIDTH as usize)
        .saturating_sub(2)
        .saturating_sub(LABEL_COLUMNS + 2)
}

pub(super) fn draw_room_info(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    // The room info pane is never the active pane (it has no keyboard focus of
    // its own), so its chrome is always drawn unfocused.
    let inner = panel::draw(frame, app, area, "room info", false, Fill::Surface);

    let Some(room) = app.selected() else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("select a room", styles.faint))),
            inner,
        );
        return;
    };

    let lines = fields(room, now(), styles);
    frame.render_widget(
        Paragraph::new(lines)
            .style(styles.surface)
            .wrap(Wrap { trim: true }),
        inner,
    );
}

/// One `label  value` row, the label quiet and the value plain.
fn field(label: &str, value: &str, styles: &Styles) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<LABEL_COLUMNS$} "), styles.muted),
        Span::styled(value.to_string(), styles.foreground),
    ])
}

fn fields(room: &RoomSummary, now: u64, styles: &Styles) -> Vec<Line<'static>> {
    let mut lines = vec![
        field("name", &room.name, styles),
        field("id", &short_id(&room.room_id, value_columns()), styles),
        field("type", kind_label(room), styles),
        field(
            "members",
            &if room.members == 0 {
                "?".to_string()
            } else {
                room.members.to_string()
            },
            styles,
        ),
        field(
            "encrypted",
            if room.encrypted { "yes" } else { "no" },
            styles,
        ),
    ];
    if !room.spaces.is_empty() {
        lines.push(field("space", &room.spaces.join(", "), styles));
    }
    if !room.join_rule.is_empty() {
        lines.push(field("access", &room.join_rule, styles));
    }
    if !room.topic.is_empty() {
        for (index, chunk) in wrap(&room.topic, value_columns()).into_iter().enumerate() {
            // Only the first line carries the label; the rest hang under the
            // value column so a long topic reads as one field, not as several.
            let label = if index == 0 { "topic" } else { "" };
            lines.push(field(label, &chunk, styles));
        }
    }
    lines.extend([
        field("activity", &age(now, room.last_activity), styles),
        field("unread", &room.counts.unread.to_string(), styles),
    ]);
    if room.counts.mentions > 0 {
        lines.push(field("mentions", &room.counts.mentions.to_string(), styles));
    }
    if room.notification_count > 0 {
        lines.push(field(
            "notified",
            &room.notification_count.to_string(),
            styles,
        ));
    }
    if room.counts.pending_echo > 0 {
        lines.push(field(
            "sending",
            &room.counts.pending_echo.to_string(),
            styles,
        ));
    }
    lines
}

/// Elides a room id in the middle so both ends stay readable.
///
/// `#room:server` and `!opaque:server` share their tail (`:server`) and differ
/// at the head, so a plain tail truncation would hide the part that identifies
/// the room. Keeping one character of the middle as an ellipsis is what lets a
/// reader recognise the id without the pane growing a horizontal scroll.
fn short_id(id: &str, width: usize) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= width || width < 2 {
        return id.to_string();
    }
    let keep = width - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(chars[chars.len() - tail..].iter());
    out
}

/// Splits `text` on word boundaries into lines of at most `width` columns.
///
/// The pane wraps for itself (see [`draw_room_info`]), but a topic that wraps
/// at the paragraph level restarts at column zero and loses the label gutter.
/// Pre-wrapping here keeps every continuation line under the value column.
fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let extra = if current.is_empty() { 0 } else { 1 };
        if current.chars().count() + word.chars().count() + extra > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        // A single word longer than the column is hard-broken rather than
        // allowed to overflow into the pane's border.
        if word.chars().count() > width {
            for (index, character) in word.chars().enumerate() {
                if index > 0 && index % width == 0 {
                    lines.push(std::mem::take(&mut current));
                }
                current.push(character);
            }
        } else {
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// How a room is described. A space is called out first: it matters more than
/// whether the underlying room is a group or a direct conversation.
fn kind_label(room: &RoomSummary) -> &'static str {
    if room.is_space {
        return "space";
    }
    match room.kind {
        RoomKind::Direct => "direct",
        RoomKind::Group => "group",
        RoomKind::LowPriority => "low priority",
    }
}

/// A coarse "how long ago", from unix seconds. Coarse on purpose: a reader
/// asking "is this stale?" reads a bracket, not a stopwatch.
fn age(now: u64, then: u64) -> String {
    match now.saturating_sub(then) {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", (now - then) / 60),
        3_600..=86_399 => format!("{}h ago", (now - then) / 3600),
        _ => format!("{}d ago", (now - then) / 86_400),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_util::{app_with, buffer_text, room};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn age_reads_in_the_largest_sensible_unit() {
        assert_eq!(super::age(1_000, 1_000), "just now");
        assert_eq!(super::age(1_000, 1_000 - 59), "just now");
        assert_eq!(super::age(1_000, 1_000 - 60), "1m ago");
        assert_eq!(super::age(10_000, 10_000 - 90), "1m ago");
        assert_eq!(super::age(10_000, 10_000 - 7_200), "2h ago");
        assert_eq!(super::age(200_000, 200_000 - 172_800), "2d ago");
        // A clock that has gone backwards must not panic or print nonsense.
        assert_eq!(super::age(1_000, 2_000), "just now");
    }

    #[test]
    fn a_long_id_keeps_both_ends() {
        let id = "!abcedfghijklmnop:matrix.example.org";
        let short = super::short_id(id, 24);
        assert!(short.chars().count() <= 24, "{short} is too wide");
        assert!(short.contains('…'), "the elision is marked: {short}");
        assert!(short.starts_with("!abc"), "the head survives: {short}");
        assert!(
            short.ends_with("example.org"),
            "and so does the server: {short}"
        );
        // An id that fits is left alone.
        assert_eq!(super::short_id("!a:matrix.org", 24), "!a:matrix.org");
    }

    #[test]
    fn a_topic_wraps_under_the_value_column() {
        let wrapped = super::wrap("hello there this is a longer topic", 12);
        assert!(wrapped.len() > 1, "it wraps: {wrapped:?}");
        assert!(
            wrapped.iter().all(|line| line.chars().count() <= 12),
            "no line overflows: {wrapped:?}"
        );
        assert_eq!(
            wrapped.concat().replace(' ', ""),
            "hellotherethisisalongertopic"
        );
    }

    #[test]
    fn the_pane_reports_topic_members_and_encryption() {
        let mut selected = room("!a:matrix.org", "Ana", 0, 0);
        selected.members = 12;
        selected.encrypted = true;
        selected.join_rule = "invite".to_string();
        selected.topic = "Une salle pour les projets Rust".to_string();
        let mut app = app_with(vec![selected]);
        app.show_room_info = true;
        let area = Rect::new(0, 0, 40, 24);
        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        terminal
            .draw(|frame| super::draw_room_info(frame, &app, area))
            .unwrap();
        let rendered = buffer_text(&terminal);
        for needle in [
            "members",
            "12",
            "encrypted",
            "yes",
            "access",
            "invite",
            "topic",
        ] {
            assert!(rendered.contains(needle), "missing {needle:?}: {rendered}");
        }
    }

    #[test]
    fn the_pane_names_the_space_a_room_sits_under() {
        let mut selected = room("!a:matrix.org", "Ana", 0, 0);
        selected.spaces = vec!["Café".to_string(), "Projets".to_string()];
        let mut app = app_with(vec![selected]);
        app.show_room_info = true;
        let area = Rect::new(0, 0, 40, 24);
        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        terminal
            .draw(|frame| super::draw_room_info(frame, &app, area))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("space"),
            "the field is labelled: {rendered}"
        );
        assert!(
            rendered.contains("Café"),
            "the parent space is named: {rendered}"
        );
        assert!(
            rendered.contains("Projets"),
            "and so is the second one: {rendered}"
        );
    }

    #[test]
    fn the_pane_names_the_selected_room() {
        let mut selected = room("!a:matrix.org", "Ana", 3, 1);
        selected.kind = RoomKind::Direct;
        let mut app = app_with(vec![selected]);
        app.show_room_info = true;
        let area = Rect::new(0, 0, 40, 20);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|frame| super::draw_room_info(frame, &app, area))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("room info"),
            "the pane is titled: {rendered}"
        );
        assert!(
            rendered.contains("Ana"),
            "the room's name is shown: {rendered}"
        );
        assert!(rendered.contains("!a:matrix.org"), "and its id: {rendered}");
    }

    /// The pane describes the room the sidebar has highlighted, not the room
    /// that happens to be open. It is a sidebar companion: `A` with the room
    /// list focused is the gesture for "tell me about this row", and describing
    /// whichever timeline is open instead would answer a question nobody asked.
    #[test]
    fn the_pane_follows_the_highlighted_room_not_the_open_one() {
        let mut app = app_with(vec![
            room("!open:matrix.org", "Open", 0, 0),
            room("!other:matrix.org", "Other", 5, 2),
        ]);
        app.show_room_info = true;
        // The timeline is open and focused, with the second row highlighted.
        app.pane = crate::ui::Pane::Timeline;
        app.selected_room = 1;

        let area = Rect::new(0, 0, 40, 20);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        terminal
            .draw(|frame| super::draw_room_info(frame, &app, area))
            .unwrap();
        let rendered = buffer_text(&terminal);

        assert!(
            rendered.contains("Other"),
            "the highlighted room is described: {rendered}"
        );
        assert!(
            rendered.contains("!other:matrix.org"),
            "by its own id, not the open room's: {rendered}"
        );
        assert!(
            !rendered.contains("Open"),
            "the open room is not what the pane is for: {rendered}"
        );
    }
}
