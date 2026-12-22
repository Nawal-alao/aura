//! The hint bar and the keymap popup.
//!
//! Both answer "what can I press", one in a line at the bottom and one over
//! the whole frame. They share `render_key`, since the bar and the popup must
//! spell a key the same way or the help contradicts the bar it sits over.

use crate::style::Styles;
use crate::ui::{App, Tone};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

/// Width of the key column in the help popup.
const HELP_KEY_COLUMN: usize = 12;

/// How far a binding is indented under its section header.
const HELP_INDENT: usize = 2;

/// The key as a user would write it, for the help popup and `aura keymap`.
pub fn render_key(key: &crate::keymap::Key) -> String {
    match key {
        // A bare space would render as an empty cell, which reads as "no key"
        // rather than "press space".
        crate::keymap::Key::Char(' ') => "space".to_string(),
        crate::keymap::Key::Char(c) => c.to_string(),
        crate::keymap::Key::Named(name) => name.clone(),
        crate::keymap::Key::Modified { modifier, key } => format!("{modifier}-{key}"),
    }
}

/// Lays the palette out as one flat list: a `key  description` row per action,
/// with the highlighted row marked and its category shown quietly at the end.
///
/// One line per action, no section headers: the popup doubles as a command
/// palette, and a header a filter could hide would only be in the way. The
/// category survives as a trailing tag so the grouping is still legible.
fn palette_lines(
    entries: &[crate::ui::HelpEntry],
    selected: usize,
    styles: &Styles,
) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return vec![Line::from(Span::styled(
            format!("{:indent$}no matching command", "", indent = HELP_INDENT),
            styles.muted,
        ))];
    }

    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let chosen = index == selected;
            let marker = if chosen { "▸" } else { " " };
            let key_style = if chosen {
                styles.accent
            } else {
                styles.help_key
            };
            let text_style = if chosen {
                styles.selection_focused
            } else {
                styles.help_text
            };
            // The category and the mode(s) survive as trailing tags so the
            // grouping and the "where does this key work" are both legible
            // without a header a filter could hide.
            let tag = format!(
                "  · {} · {}",
                entry.action.category().label(),
                mode_tag(&entry.modes)
            );
            Line::from(vec![
                Span::styled(format!(" {marker} "), key_style),
                Span::styled(
                    format!("{:<key$}", render_key(&entry.key), key = HELP_KEY_COLUMN),
                    key_style,
                ),
                Span::styled(entry.action.describe().to_string(), text_style),
                Span::styled(tag, styles.faint),
            ])
        })
        .collect()
}

/// The modes an entry answers in, lowercased to match the hint bar's mode
/// label, joined when a key is live in more than one.
fn mode_tag(modes: &[crate::keymap::Mode]) -> String {
    modes
        .iter()
        .map(|mode| mode.label().to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

pub(super) fn draw_help(frame: &mut Frame, app: &mut App, area: Rect) {
    let styles = app.styles;
    let entries = app.help_matches();
    let content = entries.len().max(1) as u16;

    let width = super::popup_width(area);
    // The border eats two rows; keep a margin so the popup never touches the
    // window edges, and cap the height so a longer keymap scrolls rather than
    // growing the popup.
    let max_height = super::popup_max_height(area);
    let height = (content + 2).min(max_height);

    // The popup shows fewer rows than it has when the list is longer than the
    // window, so it scrolls to keep the highlighted row on screen. The bounds
    // are remembered so the selection keys clamp against the real list.
    let view = height.saturating_sub(2);
    let max_scroll = content.saturating_sub(view);
    let selected = app.help_selected.min(entries.len().saturating_sub(1));
    app.help_selected = selected;
    let scroll = if (selected as u16) < app.help_scroll {
        selected as u16
    } else if selected as u16 >= app.help_scroll + view {
        (selected as u16 + 1).saturating_sub(view)
    } else {
        app.help_scroll
    };
    let scroll = scroll.min(max_scroll);
    app.help_scroll = scroll;
    app.help_max_scroll = max_scroll;

    let popup = super::centered_rect(area, width, height);

    let title = if app.help_filter_mode {
        format!(" filter: {}▏· enter run · esc clear ", app.help_filter)
    } else {
        format!(
            " {} mode · / filter · enter run · ? close ",
            app.mode_label()
        )
    };

    // Clear so the popup does not show the room list through its own background,
    // and give the paragraph the surface itself so every row of text sits on an
    // opaque fill even where the border alone would not carry one.
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(palette_lines(&entries, selected, &styles))
            .style(styles.surface)
            .scroll((scroll, 0))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(ratatui::widgets::BorderType::Rounded)
                    .border_style(styles.focus_border)
                    .title(Span::styled(title, styles.accent))
                    .style(styles.surface),
            ),
        popup,
    );
}

pub(super) fn draw_hint_bar(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let mode = app.mode;

    // The hints, most useful first. They are offered in order rather than all at
    // once, so that a narrow window loses the ones nobody needed anyway.
    let mut hints: Vec<(&str, &str)> = if mode == crate::keymap::Mode::Login {
        vec![
            ("tab", "switch"),
            ("enter", "login"),
            ("ctrl-o", "signup"),
            ("esc", "cancel"),
            ("Ctrl-c", "quit"),
        ]
    } else if mode == crate::keymap::Mode::Create {
        let picker_open = app
            .create
            .as_ref()
            .is_some_and(|form| form.picker.is_some());
        if picker_open {
            vec![
                ("j/k", "pick"),
                ("enter", "choose"),
                ("esc", "back"),
                ("Ctrl-c", "quit"),
            ]
        } else {
            vec![
                ("tab", "field"),
                ("enter", "toggle/create"),
                ("esc", "cancel"),
                ("Ctrl-c", "quit"),
            ]
        }
    } else if app.show_help {
        if app.help_filter_mode {
            vec![
                ("enter", "run"),
                ("up/down", "pick"),
                ("esc", "clear"),
                ("Ctrl-c", "quit"),
            ]
        } else {
            vec![
                ("/", "filter"),
                ("j/k", "move"),
                ("enter", "run"),
                ("?/esc", "close"),
                ("Ctrl-c", "quit"),
            ]
        }
    } else if app.search.is_some() || mode == crate::keymap::Mode::Search {
        vec![
            ("enter", "search"),
            ("tab", "complete"),
            ("up/down", "pick"),
            ("esc", "cancel"),
            ("Ctrl-c", "quit"),
        ]
    } else if app.command_line.is_some() {
        // While the `:` line is open every ordinary key is text: the bar
        // advertises the keys that still act instead of ones that would just
        // type themselves into the line.
        vec![
            ("enter", "run"),
            ("tab", "complete"),
            ("up/down", "pick"),
            ("esc", "cancel"),
            // Ctrl-c is intercepted before the keymap, so it keeps quitting
            // even here.
            ("Ctrl-c", "quit"),
        ]
    } else if app.link_picker.is_some() {
        vec![
            ("1-9/enter", "open"),
            ("j/k", "pick"),
            ("esc", "cancel"),
            ("Ctrl-c", "quit"),
        ]
    } else if let Some(browser) = &app.space_browser {
        if browser.preview.is_some() {
            vec![("J", "join"), ("esc", "back"), ("Ctrl-c", "quit")]
        } else {
            vec![
                ("j/k", "move"),
                ("enter", "preview"),
                ("esc", "close"),
                ("Ctrl-c", "quit"),
            ]
        }
    } else if mode == crate::keymap::Mode::Insert {
        vec![
            ("enter", "send"),
            ("shift-enter", "newline"),
            ("ctrl-u/w", "kill/delete word"),
            ("ctrl-r/alt-y/ctrl-p", "undo/yank/paste"),
            ("esc", "normal"),
            ("Ctrl-c", "quit"),
        ]
    } else if app.show_first_sync_banner {
        vec![
            ("r", "retry sync"),
            ("q/Ctrl-c", "quit"),
        ]
    } else {
        let mut normal = vec![
            ("i", "compose"),
            ("/", "search"),
            (":", "command"),
        ];
        if app.pane == crate::ui::Pane::Timeline {
            normal.extend([
                ("j/k", "messages"),
                ("h/l", "focus panes"),
            ]);
        } else {
            normal.extend([
                ("j/k", "rooms"),
                ("h/l", "focus panes"),
                ("enter", "open room"),
            ]);
        }
        normal.extend([
            ("?", "help"),
            // Both are real, for different reasons. `q` is the keymap binding
            // in Normal mode; Ctrl-c is handled before the keymap so it quits
            // in every mode.
            ("q/Ctrl-c", "quit"),
        ]);
        normal
    };

    // `n` only means "next match" while a search is active to walk; on a
    // closed timeline the key does nothing and the hint would be a lie. An
    // open prompt of either kind eats the keystroke as text, so the hint
    // disappears with them. It is the last hint offered, so it is also the
    // first one a narrow window gives back.
    if app.search.is_none() && app.command_line.is_none() && !app.search_engine.query().is_empty() {
        hints.push(("n", "next match"));
    }

    let label = format!(" {} ", mode.label());
    let mut spans = vec![Span::styled(label.clone(), styles.mode(mode))];

    // The version sits in the bottom-right corner, out of the hints' way. On a
    // window too narrow to hold both it is dropped rather than drawn over a
    // hint: a clipped binding is worse than a missing version.
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let reserve = if area.width as usize >= label.width() + version.width() + 8 {
        version.width() + 1
    } else {
        0
    };
    // The bar survives a one-cell terminal, so nothing here may underflow: the
    // mode label alone is already wider than a window can be.
    let room = (area.width as usize)
        .saturating_sub(reserve)
        .saturating_sub(label.width());
    let mut left = room;

    // The message goes on the line before the hints: it is the only part of the
    // bar that says what just happened, or what the reader still owes. Trimmed
    // here rather than left to the terminal, which cut wherever the edge fell
    // and left "…n'est envoyé — q pour qui" hanging off the end.
    //
    // A join in flight takes the line while it lasts: it is what the reader is
    // waiting on, and the only message with a live clock in it. Its tone is its
    // own, because past the slow threshold it becomes a question -- Esc -- rather
    // than the confirmation it started as.
    let (message, tone) = match app.join_notice() {
        Some((text, tone)) => (text, tone),
        None => (app.status_line.clone().unwrap_or_default(), app.status_tone),
    };
    let message = if message.is_empty() {
        String::new()
    } else {
        fit_words(&message, room)
    };
    if !message.is_empty() {
        left = room.saturating_sub(message.width() + 2);
    }

    for (key, text) in &hints {
        // Exactly what is pushed below: the key, then " text  ", or two spaces
        // of air for a hint with no text at all.
        let width = key.width() + if text.is_empty() { 2 } else { text.width() + 3 };
        if width > left {
            // Giving up the rest of the bar rather than cutting one in half: a
            // binding chopped by the right edge -- "q/Ctrl-c quit" arriving as
            // "q/" -- reads as a key that does something, which is worse than a
            // hint that is missing.
            break;
        }
        spans.push(Span::styled(key.to_string(), styles.help_key));
        if text.is_empty() {
            spans.push(Span::styled("  ", styles.help_text));
        } else {
            spans.push(Span::styled(format!(" {text}  "), styles.help_text));
        }
        left -= width;
    }

    if !message.is_empty() {
        spans.push(Span::raw("  "));
        // A confirmation is grey, a complaint red, a question held in accent.
        // Every line used to be red, which made "theme: burnt-orange" look
        // like a failure and made the bar the wrong place to glance at.
        let tone_style = match tone {
            Tone::Info => styles.muted,
            Tone::Error => styles.danger,
            Tone::Ask => styles.accent,
        };
        spans.push(Span::styled(message, tone_style));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(styles.background),
        area,
    );

    // Drawn after the bar so it owns its corner: the hints were measured to stop
    // short of it, and the version is the one thing on this line that is always
    // true. Dim, so it reads as a label rather than another hint. Its own rect,
    // not the whole bar, so it cannot reset the style of the message beside it.
    if reserve > 0 && area.height > 0 {
        let version_area = Rect {
            x: area.x + area.width - version.width() as u16,
            y: area.y,
            width: version.width() as u16,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(version, styles.faint)))
                .style(styles.background),
            version_area,
        );
    }
}

/// Cuts a message to the last whole word that fits in `budget`, and marks the
/// cut.
///
/// The bottom bar is one line wide, and a message that stops mid-word reads as
/// a rendering fault rather than as something that ran out of room -- the reader
/// has no way to know there was more. An ellipsis on a word boundary says so.
fn fit_words(line: &str, budget: usize) -> String {
    if line.width() <= budget {
        return line.to_string();
    }
    if budget <= 1 {
        return match budget {
            0 => String::new(),
            _ => "…".to_string(),
        };
    }
    let usable = budget - 1;
    let mut kept = String::new();
    for word in line.split_inclusive(' ') {
        let candidate = format!("{kept}{word}");
        if candidate.width() > usable {
            break;
        }
        kept = candidate;
    }
    format!("{}…", kept.trim_end())
}

#[cfg(test)]
mod tests {
    use super::fit_words;
    use crate::ui::test_util::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn draws_the_help_popup_over_the_content() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = terminal.backend().to_string();

        // The popup is titled and over the content.
        assert!(rendered.contains("normal mode"), "{rendered}");
        assert!(rendered.contains("/ filter"), "the title hints the filter");
        // One line per action: the highlighted row's description is drawn, not
        // a fragment.
        let first = app.help_matches()[0].action.describe();
        assert!(
            rendered.contains(first),
            "expected {first:?} in the popup: {rendered}"
        );
    }

    #[test]
    fn the_palette_tags_every_action_with_its_category() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;

        // Every category that has at least one binding survives into the list,
        // so filtering and reordering did not throw the grouping away. The list
        // scrolls now, so this is checked against the entries rather than only
        // the rows the popup happens to show.
        let present: Vec<_> = app
            .help_entries()
            .into_iter()
            .map(|entry| entry.action.category())
            .collect();
        for category in crate::keymap::Category::all() {
            assert!(
                present.contains(&category),
                "help should still carry the {} group",
                category.label()
            );
        }

        // And the tag is drawn on the rows the popup does show: the top of the
        // list is navigation, and its label rides at the end of each row.
        let mut terminal = Terminal::new(TestBackend::new(120, 60)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = terminal.backend().to_string();
        assert!(
            rendered.contains(crate::keymap::Category::Navigation.label()),
            "a category tag should reach the screen: {rendered}"
        );
    }

    /// The palette lists both the Normal and the composer keys, each tagged
    /// with where it works, so paste and the Alt verbs are discoverable from the
    /// same list as the timeline's keys.
    #[test]
    fn the_palette_labels_each_binding_with_its_mode() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;
        let entries = app.help_entries();

        // The composer's chords are on the list as their own insert rows, next
        // to the normal-mode key that shares the action.
        assert!(
            entries
                .iter()
                .any(|e| e.action == crate::keymap::Action::Paste
                    && e.modes == vec![crate::keymap::Mode::Insert]),
            "ctrl-p is listed as an insert binding: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.action == crate::keymap::Action::Yank
                    && e.modes == vec![crate::keymap::Mode::Insert]),
            "alt-y is listed as an insert binding"
        );
        // A chord live in both modes folds into one row carrying both tags.
        let undo = entries
            .iter()
            .find(|entry| entry.action == crate::keymap::Action::Undo)
            .expect("undo is listed");
        assert_eq!(
            undo.modes,
            vec![crate::keymap::Mode::Normal, crate::keymap::Mode::Insert],
            "undo folds its two modes into one row"
        );

        // The tag reaches the screen: alt-y sits near the top of the list.
        let mut terminal = Terminal::new(TestBackend::new(120, 60)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = terminal.backend().to_string();
        assert!(
            rendered.contains("alt-y") && rendered.contains("insert"),
            "the copy chord and its mode tag should be listed: {rendered}"
        );
    }

    /// The popup does not grow with the keymap: on a tall terminal the full
    /// list is still taller than the fixed popup, so it scrolls.
    #[test]
    fn the_palette_keeps_a_fixed_height_on_a_tall_terminal() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 60)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            app.help_max_scroll > 0,
            "the capped popup scrolls even with room to spare"
        );
    }

    #[test]
    fn the_palette_scrolls_to_keep_the_selection_visible() {
        // Every normal-mode binding is listed; a short terminal must clip rather
        // than panic, and the draw must report a non-zero ceiling so the
        // selection keys clamp against the real list.
        let mut app = app_with(vec![]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(app.help_max_scroll > 0, "the list is taller than the popup");

        // Highlighting the last row scrolls the view down to reach it.
        app.help_selected = app.help_matches().len().saturating_sub(1);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(app.help_scroll > 0, "the view followed the selection down");
    }

    /// The bottom bar used to run off the edge of the window and get cut by the
    /// terminal wherever it landed: the preview banner ended in "— q pour qui",
    /// half a word. Anything that does not fit is now trimmed at a word
    /// boundary, with the cut marked, so the reader knows there was more.
    #[test]
    fn a_long_bottom_line_is_trimmed_at_a_word_boundary() {
        // It fits: unchanged.
        assert_eq!(fit_words("copied", 20), "copied");
        // The last whole word goes, not the last letters of it.
        assert_eq!(
            fit_words("aperçu : rien n'est envoyé", 20),
            "aperçu : rien…"
        );
        // A budget of one column buys the ellipsis and nothing else, and a
        // budget of none buys nothing at all rather than an overflow.
        assert_eq!(fit_words("copied", 1), "…");
        assert_eq!(fit_words("copied", 0), "");
    }

    /// The hints are given back from the end rather than cut, because a binding
    /// arriving in pieces -- "q/Ctrl-c quit" as "q/" -- reads as a key that does
    /// something, which is worse than a hint that is missing.
    #[test]
    fn a_narrow_bottom_bar_gives_hints_back_whole() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.ask("aperçu : rien n'est envoyé");

        // The version owns the far-right corner and is stripped before the
        // word-boundary assertions, which are about the message.
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        for width in [140u16, 120, 90, 62, 40] {
            let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
            terminal
                .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
                .unwrap();
            let full = buffer_text(&terminal);
            let line = full
                .trim_end()
                .strip_suffix(&version)
                .unwrap_or(full.trim_end())
                .trim_end()
                .to_string();

            assert!(
                !line.ends_with("q/") && !line.ends_with("qu"),
                "width {width} ended in half a binding: {line:?}"
            );
            assert!(
                !line.contains("Ctrl-c qu") || line.contains("Ctrl-c quit"),
                "width {width} cut the quit hint: {line:?}"
            );
            assert!(
                line.ends_with('…') || line.contains("aperçu : rien n'est envoyé"),
                "width {width} cut the message mid-word: {line:?}"
            );
        }

        // And at a normal width nothing had to be given up at all.
        let mut terminal = Terminal::new(TestBackend::new(120, 1)).unwrap();
        terminal
            .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
            .unwrap();
        let line = buffer_text(&terminal);
        assert!(
            line.contains("Ctrl-c quit") && line.contains("aperçu : rien n'est envoyé"),
            "everything fit: {line:?}"
        );
    }

    /// The version sits in the bottom-right corner of the bar, whatever else the
    /// line is carrying, so a bug report can name the build from a screenshot.
    #[test]
    fn the_version_labels_the_bottom_right_corner() {
        let app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        let mut terminal = Terminal::new(TestBackend::new(120, 1)).unwrap();
        terminal
            .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
            .unwrap();
        let line = buffer_text(&terminal);

        assert!(
            line.trim_end().ends_with(&version),
            "the version should end the bar: {line:?}"
        );
    }

    #[test]
    fn hint_bar_reflects_active_mode_and_overlays() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 1)).unwrap();

        app.act(crate::keymap::Action::Insert);
        terminal
            .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
            .unwrap();
        let insert_bar = buffer_text(&terminal);
        assert!(insert_bar.contains("enter send"), "got: {insert_bar:?}");
        assert!(insert_bar.contains("esc normal"), "got: {insert_bar:?}");

        app.act(crate::keymap::Action::Esc);
        app.act(crate::keymap::Action::Search);
        terminal
            .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
            .unwrap();
        let search_bar = buffer_text(&terminal);
        assert!(search_bar.contains("enter search"), "got: {search_bar:?}");
        assert!(search_bar.contains("tab complete"), "got: {search_bar:?}");

        app.open_help();
        app.help_filter_mode = true;
        terminal
            .draw(|frame| super::draw_hint_bar(frame, &app, frame.area()))
            .unwrap();
        let help_bar = buffer_text(&terminal);
        assert!(help_bar.contains("esc clear"), "got: {help_bar:?}");
    }
}
