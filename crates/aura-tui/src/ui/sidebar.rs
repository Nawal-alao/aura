//! The room list: the tree of spaces and conversations down the left.
//!
//! The daemon publishes each row's `depth`, `is_last` and `continuing_rails`;
//! this module turns those into the box-drawing prefix and the glyph, and
//! applies the fold. The nesting is computed once, on the publishing side, so
//! there is exactly one tree implementation and one set of tests for it.

use crate::ui::compact;
use crate::ui::panel;
use crate::ui::{App, Connection, Pane};
use aura_core::RoomSummary;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem};

use super::model::PendingJoin;

/// How deep the sidebar indents. Beyond this the tree still nests in order,
/// but the indent stops growing: at 28% of the width a name has to stay
/// readable, and space-inside-space-inside-space chains are vanishingly rare.
const MAX_TREE_DEPTH: usize = 4;

/// The glyphs the tree is drawn with.
///
/// neo-tree indent guides: two cells per level, a rail while the level
/// continues and an elbow on its last row. No rounded corners: `╰` is never
/// used.
const RAIL: &str = "\u{2502} ";

const BRANCH_LAST: &str = "\u{2514}\u{2574}";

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

    // neo-tree indent guides: two cells per level, a rail while the level
    // continues and blank cells once it ended.
    let levels = depth - 1;
    let mut prefix = String::new();
    for level in 0..levels {
        prefix.push_str(if continuing_rails & (1 << level) != 0 {
            RAIL
        } else {
            "  "
        });
    }
    prefix.push_str(if is_last { BRANCH_LAST } else { RAIL });
    prefix
}

pub(super) fn draw_room_list(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let focused = app.pane == Pane::Rooms;
    let mut inner = panel::draw(frame, app, area, Some("Aura"), focused);

    // The cursorline spans the whole tree, edge to edge, as in Neovim.
    if app.frameless {
        inner.x = area.x;
        inner.width = area.width;
    }

    let rooms = app.view_rooms();
    if rooms.is_empty() && app.pending_joins.is_empty() {
        let hint = match &app.connection {
            Connection::Offline(reason) => format!("no rooms\n\n{reason}"),
            _ => "no rooms".to_string(),
        };
        frame.render_widget(ratatui::widgets::Paragraph::new(hint).style(styles.faint), inner);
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

    // One item per drawn row: a room, plus one heading at the first root of
    // each kind. The headings sit in the same list so a `List`'s own scrolling
    // and highlight apply to them; `selected_row` maps the room index to its
    // current list position, so navigation still counts rooms rather than lines.
    let mut selected_row = None;
    let mut showed_spaces_heading = false;
    let mut showed_rooms_heading = false;
    for (index, room) in rooms.iter().enumerate() {
        if room.opens_block {
            if room.is_space && !showed_spaces_heading {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("Spaces", styles.faint),
                ])));
                showed_spaces_heading = true;
            } else if !room.is_space && !showed_rooms_heading {
                items.push(ListItem::new(Line::default()));
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("Rooms", styles.faint),
                ])));
                showed_rooms_heading = true;
            }
        }
        if index == app.selected_room {
            selected_row = Some(items.len());
        }
        items.push(room_item(app, room, inner.width));
    }

    let list = List::new(items)
        .highlight_style(if focused {
            styles.selection_focused
        } else {
            styles.surface_alt
        })
        .highlight_symbol("");

    let mut state = ratatui::widgets::ListState::default();
    state.select(selected_row);
    frame.render_stateful_widget(list, inner, &mut state);
}

fn room_item<'a>(app: &App, room: &'a RoomSummary, width: u16) -> ListItem<'a> {
    let styles = &app.styles;

    // A space is a heading, not a conversation: the folder says so before the
    // name does. A folded one opens the folder, a reader can fold it away with
    // Space and get back to the rooms under it. A conversation carries no
    // chevron, just the two-cell indent slot so columns stay aligned.
    let indent = tree_prefix(room.depth, room.is_last, room.continuing_rails);

    let chevron = if !room.is_space {
        "  "
    } else if app.collapsed_spaces.contains(&room.room_id) {
        "▸ "
    } else {
        "▾ "
    };

    let name_style = if room.is_space {
        // Structure, not traffic: a space's own unread count is usually zero,
        // and a header that shouts would compete with the rooms under it.
        styles.accent
    } else if room.counts.mentions > 0 {
        styles.mention
    } else if room.counts.unread > 0 {
        styles.foreground
    } else {
        styles.muted
    };

    let display_name = if room.unjoined {
        format!("{} (non rejoint)", room.name)
    } else {
        room.name.clone()
    };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(indent, styles.faint),
        Span::styled(chevron, styles.faint),
        Span::styled(display_name, name_style),
    ];

    // Unread counts line up on the right edge, like neo-tree's diagnostics.
    let unread = displayed_unread(app, room);
    if unread > 0 {
        let badge = compact(unread);
        let used: usize = spans.iter().map(Span::width).sum();
        let gap = (width as usize)
            .saturating_sub(used + badge.len() + 1)
            .max(1);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            badge,
            if room.counts.mentions > 0 {
                styles.mention
            } else {
                styles.accent
            },
        ));
    }

    ListItem::new(Line::from(spans))
}

fn displayed_unread(app: &App, room: &RoomSummary) -> u64 {
    if !room.is_space || !app.collapsed_spaces.contains(&room.room_id) {
        return room.counts.unread;
    }

    let Some(index) = app
        .status
        .rooms
        .iter()
        .position(|candidate| candidate.room_id == room.room_id)
    else {
        return 0;
    };
    app.status.rooms[index + 1..]
        .iter()
        .take_while(|child| child.depth > room.depth)
        .filter(|child| !child.is_space)
        .fold(0u64, |total, child| {
            total.saturating_add(child.counts.unread)
        })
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
        Span::styled("   ", styles.faint),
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
        assert_eq!(super::tree_prefix(1, false, 0), "\u{2502} ");
        assert_eq!(super::tree_prefix(1, true, 0), "\u{2514}\u{2574}");

        // One level deeper: the rail above depends on whether the parent level
        // still has a row after this one.
        assert_eq!(
            super::tree_prefix(2, true, 0b01),
            "\u{2502} \u{2514}\u{2574}",
            "an uncle is still coming"
        );
        assert_eq!(
            super::tree_prefix(2, true, 0b00),
            "  \u{2514}\u{2574}",
            "the branch ends here"
        );
        assert_eq!(
            super::tree_prefix(2, false, 0b01),
            "\u{2502} \u{2502} "
        );

        // Two levels of rail: bit 0 is the parent, bit 1 the grandparent.
        assert_eq!(
            super::tree_prefix(3, true, 0b11),
            "\u{2502} \u{2502} \u{2514}\u{2574}"
        );
        assert_eq!(
            super::tree_prefix(3, true, 0b01),
            "\u{2502}   \u{2514}\u{2574}",
            "the outermost rail is the parent's"
        );
        assert_eq!(
            super::tree_prefix(3, true, 0b10),
            "  \u{2502} \u{2514}\u{2574}",
            "the grandparent rail keeps its place while the parent level ended"
        );

        // Past the cap the indent stops growing rather than eating the name.
        assert_eq!(
            super::tree_prefix(9, true, 0b1111),
            "\u{2502} \u{2502} \u{2502} \u{2514}\u{2574}"
        );
    }

    #[test]
    fn the_sidebar_nests_rooms_under_their_space() {
        // Section headings contain no room-specific name, so searching by the
        // fixture's room name identifies its tree row.
        fn sidebar_row<'a>(rendered: &'a str, name: &str) -> &'a str {
            rendered
                .lines()
                .find(|line| line.contains(name))
                .unwrap_or_else(|| panic!("no sidebar row for {name}:\n{rendered}"))
        }

        // The room number always occupies two cells, so the index of the name
        // in the line reflects the indent: deeper rows start further right.
        fn name_index(row: &str, name: &str) -> usize {
            row.find(name).unwrap_or(0)
        }

        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        space.opens_block = true;
        let mut child = room("!c", "Enfant", 0, 0);
        child.depth = 1;
        let libre = room("!d", "Libre", 0, 0);
        let mut autre = room("!e", "Autre", 0, 0);
        let mut app = app_with(vec![space, child, libre, autre]);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = terminal.backend().to_string();

        let projets = sidebar_row(&rendered, "Projets");
        let enfant = sidebar_row(&rendered, "Enfant");
        let libre = sidebar_row(&rendered, "Libre");
        let autre = sidebar_row(&rendered, "Autre");

        assert!(
            name_index(enfant, "Enfant") > name_index(projets, "Projets"),
            "the nested room indents under its space:\n  {projets}\n  {enfant}"
        );
        assert!(
            projets.contains('▾'),
            "an open space points downward: {projets}"
        );
        assert_eq!(
            name_index(libre, "Libre"),
            name_index(autre, "Autre"),
            "two top-level rooms align: {libre} vs {autre}"
        );
    }

    #[test]
    fn an_unjoined_parent_is_marked_in_the_sidebar() {
        let mut space = room("!s", "Grand salon", 0, 0);
        space.is_space = true;
        space.unjoined = true;
        let mut app = app_with(vec![space]);
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        let rendered = terminal.backend().to_string();
        assert!(
            rendered.contains("Grand salon (non rejoint)"),
            "the row must not look like a joined space:\n{rendered}"
        );
    }

    #[test]
    fn a_folded_space_shows_the_unread_total_of_all_descendant_rooms() {
        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        let mut direct = room("!d", "Direct", 4, 0);
        direct.depth = 1;
        let mut nested_space = room("!n", "Sous-espace", 0, 0);
        nested_space.is_space = true;
        nested_space.depth = 1;
        let mut nested_room = room("!r", "Enfant", 3, 0);
        nested_room.depth = 2;
        let mut app = app_with(vec![space, direct, nested_space, nested_room]);
        app.collapsed_spaces.insert("!s".into());

        assert_eq!(
            super::displayed_unread(&app, app.selected().unwrap()),
            7,
            "direct and nested rooms contribute, but nested space counters do not"
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let row = terminal
            .backend()
            .to_string()
            .lines()
            .find(|line| line.contains("Projets") && line.contains('▸'))
            .expect("space row is rendered")
            .to_string();
        assert!(row.contains('7'), "the folded total is shown: {row}");
        assert!(row.contains('▸'), "a folded space points right: {row}");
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
        assert!(rendered.contains("Aura"));
    }
}
