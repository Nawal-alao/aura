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
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::style::Styles;
use crate::ui::App;

/// Width the pane claims when open. Fixed rather than proportional: the fields
/// are short, and a wider window should give the extra room to the messages.
pub(super) const WIDTH: u16 = 34;

/// The label column, so every value starts at the same offset.
const LABEL_COLUMNS: usize = 10;

pub(super) fn draw_room_info(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(styles.normal_border)
        .title(Span::styled(" room info ", styles.muted))
        .style(styles.surface);
    let inner = block.inner(area);
    frame.render_widget(block, area);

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
        field("id", &room.room_id, styles),
        field("type", kind_label(room), styles),
        field("activity", &age(now, room.last_activity), styles),
        field("unread", &room.counts.unread.to_string(), styles),
    ];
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
