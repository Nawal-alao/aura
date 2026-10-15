//! The room list: the tree of spaces and conversations down the left.
//!
//! The daemon publishes each row's `depth`, `is_last` and `continuing_rails`;
//! this module turns those into the box-drawing prefix and the glyph, and
//! applies the fold. The nesting is computed once, on the publishing side, so
//! there is exactly one tree implementation and one set of tests for it.

use crate::ui::compact;
use crate::ui::panel::{self, Fill};
use crate::ui::{App, Connection, Pane};
use aura_core::{RoomKind, RoomSummary};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, Paragraph};

use super::model::PendingJoin;

/// How deep the sidebar indents. Beyond this the tree still nests in order,
/// but the indent stops growing: at 28% of the width a name has to stay
/// readable, and space-inside-space-inside-space chains are vanishingly rare.
const MAX_TREE_DEPTH: usize = 4;

/// The glyphs the tree is drawn with.
///
/// Box-drawing rather than ASCII: at a terminal's cell resolution a plain `|__`
/// dissolves into noise, while `│` and `╰─` stay legible at two columns wide
/// and read as a branch at a glance. The vertical rail (`│`) marks a level
/// where another row follows; `╰─` closes the last branch of a level and
/// `├─` continues past it.
const RAIL: &str = "\u{2502}";

const BRANCH: &str = "\u{251c}\u{2500} ";

const BRANCH_LAST: &str = "\u{2570}\u{2500} ";

/// The prefix that puts a room at the right level of the tree.
///
/// `depth` counts levels below the top; `is_last` closes the branch;
/// `continuing_rails` carries, one bit per ancestor level, whether that level
/// still has a row coming. Only the levels above the last depend on the rails:
/// the row's own junction is drawn from `is_last` alone.
fn tree_prefix(depth: u8, is_last: bool, continuing_rails: u8) -> String {
    let depth = (depth as usize).min(MAX_TREE_DEPTH);
    if depth == 0 {
        return String::new();
    }

    // One rail segment per ancestor level, then the junction. A level whose
    // ancestor had another row after it keeps its vertical stroke; the ones
    // that ended stay blank, which is what makes the branch look like it
    // stops rather than continue behind the rows below it.
    let levels = depth.saturating_sub(1);
    let mut prefix = String::with_capacity(levels * RAIL.len() + BRANCH.len());
    for level in 0..levels {
        if continuing_rails & (1 << level) != 0 {
            prefix.push_str(RAIL);
        } else {
            prefix.push(' ');
        }
    }
    prefix.push_str(if is_last { BRANCH_LAST } else { BRANCH });
    prefix
}

/// Vim-style room numbers: the first nine rooms get a jump target.
///
/// They stay in one column no matter how deep the row nests, so the digits never
/// wander as the tree grows -- including on a section heading, whose row is a
/// placeholder the reader should not mistake for a room.
fn vim_number(index: usize) -> &'static str {
    match index {
        0..=8 => ["1 ", "2 ", "3 ", "4 ", "5 ", "6 ", "7 ", "8 ", "9 "][index],
        _ => "  ",
    }
}

pub(super) fn draw_room_list(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let focused = app.pane == Pane::Rooms;
    let inner = panel::draw(frame, app, area, "rooms", focused, Fill::Surface);

    let rooms = app.view_rooms();
    if rooms.is_empty() && app.pending_joins.is_empty() {
        let hint = match &app.connection {
            Connection::Offline(reason) => format!("no rooms\n\n{reason}"),
            _ => "no rooms".to_string(),
        };
        frame.render_widget(Paragraph::new(hint).style(styles.faint), inner);
        return;
    }

    // Joins in flight sit above the list, not sorted into it: a room the reader
    // just asked for has no id yet and no activity to be ordered by, and the top
    // is where a new row is expected to appear. They are drawn as items so the
    // block scrolls around them, but never carry the highlight -- `j`/`k` still
    // walk rooms, and the cursor indexes rooms rather than lines.
    let mut items: Vec<ListItem> = Vec::with_capacity(rooms.len() + app.pending_joins.len());
    for join in &app.pending_joins {
        items.push(joining_row(app, join));
    }

    // One item per drawn row: a room, plus a heading in front of every row that
    // opens a section. The headings sit in the same list so a `List`'s own
    // scrolling and highlight apply to them; the row's own position in `items`
    // is what the highlight points at, so the cursor and the vim digits keep
    // counting rooms rather than lines.
    let mut selected_row = None;
    for (index, room) in rooms.iter().enumerate() {
        if room.opens_block {
            let label = if room.is_space { "[Spaces]" } else { "[Rooms]" };
            items.push(ListItem::new(Line::from(vec![
                Span::raw(" "),
                Span::styled(label, styles.faint),
            ])));
        }
        if index == app.selected_room {
            selected_row = Some(items.len());
        }
        items.push(room_item(app, index, room));
    }

    let list = List::new(items)
        .highlight_style(if focused {
            styles.selection_focused
        } else {
            styles.selection
        })
        .highlight_symbol("");

    let mut state = ratatui::widgets::ListState::default();
    state.select(selected_row);
    frame.render_stateful_widget(list, inner, &mut state);
}

fn room_item<'a>(app: &App, index: usize, room: &'a RoomSummary) -> ListItem<'a> {
    let styles = &app.styles;

    let number = vim_number(index);

    // A space is a heading, not a conversation: the folder says so before the
    // name does. A folded one opens the folder, a reader can fold it away with
    // Space and get back to the rooms under it. Everything else falls back to
    // the kind glyph.
    let glyph = if room.is_space {
        if app.collapsed_spaces.contains(&room.room_id) {
            "\u{f07b}"
        } else {
            "\u{f07c}"
        }
    } else {
        match room.kind {
            RoomKind::Direct => "\u{f1013}",
            RoomKind::Group => "\u{f10b6}",
            RoomKind::LowPriority => "\u{f1012}",
        }
    };

    // The daemon published `depth`; the sidebar only draws it, so the tree
    // has exactly one implementation (and one set of tests).
    let indent = tree_prefix(room.depth, room.is_last, room.continuing_rails);

    let name_style = if room.is_space {
        // Structure, not traffic: a space's own unread count is usually zero,
        // and a header that shouts would compete with the rooms under it.
        styles.foreground
    } else if room.counts.mentions > 0 {
        styles.mention
    } else if room.counts.unread > 0 {
        styles.foreground
    } else {
        styles.muted
    };

    let mut spans = vec![
        Span::styled(number, styles.faint),
        Span::styled(indent, styles.muted),
        Span::styled(format!("{glyph} "), styles.muted),
        Span::styled(room.name.clone(), name_style),
    ];

    if room.counts.unread > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!(" {}", compact(room.counts.unread)),
            if room.counts.mentions > 0 {
                styles.badge
            } else {
                styles.muted
            },
        ));
    }

    ListItem::new(Line::from(spans))
}

/// The row a join in flight occupies.
///
/// Dimmed and indented like a top-level room, with the spinner where a
/// conversation's glyph would be. Dimmed because it is not yet a room the reader
/// can open: there is no id behind the name until the homeserver answers.
fn joining_row(app: &App, join: &PendingJoin) -> ListItem<'static> {
    let styles = &app.styles;
    let glyph = if app.animations {
        crate::ui::spinner::frame(join.elapsed(), app.spinner_unicode)
    } else {
        crate::ui::spinner::still(app.spinner_unicode)
    };
    ListItem::new(Line::from(vec![
        Span::styled("  ", styles.faint),
        Span::styled(format!("{glyph} "), styles.accent),
        Span::styled(format!("joining {}", join.room_or_alias), styles.faint),
    ]))
}

#[cfg(test)]
mod tests {
    use crate::ui::test_util::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// The rail and the junctions, which is what turns a flat list into a tree
    /// you can read at a glance. A level whose ancestor still has a row coming
    /// keeps its vertical stroke, so a nested row never detaches from its
    /// branch; the last branch of a level is closed rather than continued.
    #[test]
    fn the_tree_prefix_joins_branches_and_rails() {
        // A top-level row has nothing above it, so nothing to draw.
        assert_eq!(super::tree_prefix(0, true, 0), "");
        assert_eq!(super::tree_prefix(0, false, 0), "");

        // The first level below a root: no ancestor, just the junction.
        assert_eq!(super::tree_prefix(1, false, 0), "\u{251c}\u{2500} ");
        assert_eq!(super::tree_prefix(1, true, 0), "\u{2570}\u{2500} ");

        // One level deeper: the rail above depends on whether the parent level
        // still has a row after this one.
        assert_eq!(
            super::tree_prefix(2, true, 0b01),
            "\u{2502}\u{2570}\u{2500} ",
            "an uncle is still coming"
        );
        assert_eq!(
            super::tree_prefix(2, true, 0b00),
            " \u{2570}\u{2500} ",
            "the branch ends here"
        );
        assert_eq!(
            super::tree_prefix(2, false, 0b01),
            "\u{2502}\u{251c}\u{2500} "
        );

        // Two levels of rail: bit 0 is the parent, bit 1 the grandparent.
        assert_eq!(
            super::tree_prefix(3, true, 0b11),
            "\u{2502}\u{2502}\u{2570}\u{2500} "
        );
        assert_eq!(
            super::tree_prefix(3, true, 0b01),
            "\u{2502} \u{2570}\u{2500} ",
            "the outermost rail is the parent's"
        );
        assert_eq!(
            super::tree_prefix(3, true, 0b10),
            " \u{2502}\u{2570}\u{2500} "
        );

        // Past the cap the indent stops growing rather than eating the name.
        assert_eq!(
            super::tree_prefix(9, true, 0b1111),
            "\u{2502}\u{2502}\u{2502}\u{2570}\u{2500} "
        );
    }

    #[test]
    fn the_sidebar_nests_rooms_under_their_space() {
        // Only room rows carry a kind/folder glyph, so a line with a glyph
        // and a room name is a sidebar row -- the header and the timeline
        // title reuse the names but never draw the glyphs.
        fn sidebar_row<'a>(rendered: &'a str, name: &str) -> &'a str {
            rendered
                .lines()
                .find(|line| {
                    line.contains(name) && line.contains(['\u{f07b}', '\u{f07c}', '\u{f1013}'])
                })
                .unwrap_or_else(|| panic!("no sidebar row for {name}:\n{rendered}"))
        }

        // Measure up to the glyph, not to the name: the folder and the
        // conversation glyphs have different widths, so the name column
        // would differ even at the same depth. Everything before the glyph
        // (border, number, indent) is glyph-width independent.
        fn indent_before_glyph(row: &str) -> usize {
            row.find(['\u{f07b}', '\u{f07c}', '\u{f1013}', '\u{f10b6}'])
                .expect("the row carries its glyph")
        }

        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c", "Enfant", 0, 0);
        child.depth = 1;
        let mut app = app_with(vec![space, child, room("!d", "Libre", 0, 0)]);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = terminal.backend().to_string();

        let projets = sidebar_row(&rendered, "Projets");
        let enfant = sidebar_row(&rendered, "Enfant");
        let libre = sidebar_row(&rendered, "Libre");

        assert!(
            projets.contains('\u{f07c}'),
            "the space wears an open folder, not a conversation glyph: {projets}"
        );
        assert!(
            indent_before_glyph(enfant) > indent_before_glyph(projets),
            "the nested room indents before its glyph:\n  {projets}\n  {enfant}"
        );
        assert_eq!(
            indent_before_glyph(libre),
            indent_before_glyph(projets),
            "two top-level rows align: {libre} vs {projets}"
        );
    }

    #[test]
    fn draws_the_room_list_and_marks_unread_rooms() {
        let mut app = app_with(vec![room("!a", "Ana", 3, 1), room("!b", "Quartier", 2, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let rendered = terminal.backend().to_string();
        assert!(rendered.contains("Ana"), "room name should render");
        assert!(rendered.contains("Quartier"));
        // Both badge and hint bar are exercised.
        assert!(rendered.contains("rooms"));
    }
}
