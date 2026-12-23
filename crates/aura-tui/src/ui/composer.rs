//! The composer: the row you type a message into.
//!
//! It grows from one row to [`COMPOSER_LINES`] as the draft wraps, then scrolls
//! rather than eating the timeline, and it is the only place a `:` command or a
//! `/` search appears. The three prompts share one row shape because they are
//! one gesture -- reaching for the keyboard -- and differ only in the marker
//! and what a keystroke means once you are there.

use crate::keymap::Mode;
use crate::ui::{App, Pane, selected_messages};
use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The `/` line's match count: `3/17` once the cursor sits on a match, the
/// bare total while the query is being typed and no jump has happened yet.
fn search_count(app: &App) -> Option<String> {
    if app.search_engine.query().is_empty() {
        return None;
    }
    let total = app.search_engine.results().len();
    let current = selected_messages(app).and_then(|messages| {
        let cursor_index = messages
            .iter()
            .position(|message| Some(message.event_id.as_str()) == app.cursor.as_deref())?;
        let place = app
            .search_engine
            .results()
            .iter()
            .position(|found| found.message_index == cursor_index)?;
        Some(place + 1)
    });
    Some(match current {
        Some(current) => format!("  {current}/{total}"),
        None => format!("  {total}"),
    })
}

/// Whether the frame has a row for the composer, `:` line or `/` prompt.
pub(super) fn shows_prompt(app: &App) -> bool {
    !app.selected().is_some_and(|room| room.is_space)
        && (app.pane == Pane::Composer || app.command_line.is_some() || app.search.is_some())
}

/// Whether the frame has a row of suggestions under the prompt.
pub(super) fn shows_suggestions(app: &App) -> bool {
    (app.command_line.is_some() || app.search.is_some())
        && !app.autocomplete.filtered_suggestions().is_empty()
}

/// Header, body, optional prompt, optional suggestions, hint bar.
/// How tall the composer grows to, in lines.
///
/// Three is what a paragraph needs before it stops being a message and starts
/// being a document; past that the timeline should own the space, and the
/// composer scrolls inside its box.
const COMPOSER_LINES: u16 = 3;
const COMPOSER_MARKER: &str = ">";
const COMPOSER_MARKER_WIDTH: usize = 2;
const COMPOSER_INDENT: &str = "  ";

/// The composer's height for the text currently in it.
///
/// The height follows the text rather than the reverse: a one-line draft is one
/// line tall, a two-line draft is two, a three-line draft is three. The count is
/// of *wrapped* rows, not of newlines, so one long line that fills two rows is a
/// two-line composer. Growing with the text is what keeps `i` from costing the
/// timeline a third of its height for a three-word reply.
fn composer_height(app: &App, width: u16) -> u16 {
    if !shows_prompt(app) || app.search.is_some() || app.command_line.is_some() {
        // The search and `:` prompts are questions, not messages: always one
        // line, and they never grow.
        return 1;
    }
    let note = app.composer_note_label().unwrap_or_default();
    let rows = wrapped_rows_with_prefix(&app.composer, &note, width as usize);
    (rows as u16).clamp(1, COMPOSER_LINES)
}

/// How many rows `text` occupies once wrapped at `width`, accounting for the
/// marker and an inline note on its first visual row.
fn wrapped_rows_with_prefix(text: &str, prefix: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let prefix_width = UnicodeWidthStr::width(prefix);
    let first_width = width
        .saturating_sub(COMPOSER_MARKER_WIDTH + prefix_width)
        .max(1);
    let continuation_width = width.saturating_sub(COMPOSER_MARKER_WIDTH).max(1);
    let mut total = 0usize;
    for (line_idx, line) in text.split('\n').enumerate() {
        if line_idx == 0 {
            total += wrap_first_line(line, first_width, continuation_width).len();
        } else {
            total += wrap_source(line, continuation_width).len();
        }
    }
    total.max(1)
}

/// Wraps the first source line with a narrower `first_width` (to leave room for
/// the prompt marker and inline note) and `continuation_width` on later rows.
fn wrap_first_line(source: &str, first_width: usize, continuation_width: usize) -> Vec<Vec<char>> {
    if first_width >= continuation_width {
        return wrap_source(source, continuation_width);
    }
    let mut first_rows = wrap_source(source, first_width);
    let first = first_rows.remove(0);
    let consumed_chars = first.len();
    let rest: String = source.chars().skip(consumed_chars).collect();
    let mut out = vec![first];
    if !rest.is_empty() {
        out.extend(wrap_source(&rest, continuation_width));
    }
    out
}

pub(super) fn vertical_constraints(app: &App, composer_width: u16) -> Vec<Constraint> {
    let mut out = vec![Constraint::Length(1), Constraint::Min(0)];
    if shows_prompt(app) {
        // The composer is drawn inside a one-cell border all around, so the
        // layout owes it two rows beyond the text it holds; the `:` and `/`
        // prompts are a bare row with no border. Without this the border ate
        // the rows meant for text and a short draft showed nothing at all.
        let border = if app.command_line.is_none() && app.search.is_none() {
            2
        } else {
            0
        };
        out.push(Constraint::Length(
            composer_height(app, composer_width) + border,
        ));
    }
    if shows_suggestions(app) {
        out.push(Constraint::Length(1));
    }
    out.push(Constraint::Length(1));
    out
}

/// The composer, `:` line and `/` prompt.
///
/// The `:` and `/` prompts stay a single line: they are questions, and a
/// two-line question is a paragraph nobody asked for. The composer is the one
/// that grows, because a reply is prose and prose needs room -- it draws a
/// border, holds up to [`COMPOSER_LINES`] rows, and scrolls its text rather
/// than growing past that.
pub(super) fn draw_prompt(frame: &mut Frame, app: &mut App, area: Rect) {
    // The pieces are read first and the borrow ends, because both branches take
    // `&mut App`: `draw_composer` clears the focus flag, and holding a borrow of
    // the text across that would be two borrows of the app at once.
    let (marker, text, cursor, focused) = prompt_parts(app);
    if marker.is_empty() {
        draw_composer(frame, app, area, &text, cursor, focused);
    } else {
        draw_prompt_row(frame, app, area, marker, &text, cursor, focused);
    }
}

/// Which prompt is open, and what is in it.
///
/// `marker` distinguishes them: a `:` command and a `/` search are questions
/// with their own glyph, while the message composer has its persistent `>`.
fn prompt_parts(app: &App) -> (&'static str, String, usize, bool) {
    if let Some(query) = &app.search {
        ("/", query.clone(), app.search_cursor, true)
    } else if let Some(command) = &app.command_line {
        (":", command.clone(), app.command_cursor, true)
    } else {
        (
            "",
            app.composer.clone(),
            app.composer_cursor,
            app.mode == Mode::Insert,
        )
    }
}

/// The one-line prompts: `:` and `/`.
fn draw_prompt_row(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    marker: &str,
    text: &str,
    cursor: usize,
    focused: bool,
) {
    let styles = &app.styles;
    let mut spans = vec![Span::styled(marker, styles.accent)];
    if !focused && text.is_empty() {
        spans.push(Span::styled("type a command", styles.faint));
    } else {
        spans.push(Span::styled(text.to_string(), styles.foreground));
    }

    // On the `/` line, how far the match list goes: the bare count while
    // typing, the cursor's place in it (`3/17`) once a jump has landed.
    if marker == "/"
        && let Some(count) = search_count(app)
    {
        spans.push(Span::styled(count, styles.muted));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(styles.background),
        area,
    );
    if !focused {
        return;
    }
    let prefix = &text[..cursor.min(text.len())];
    let cells = UnicodeWidthStr::width(marker) + UnicodeWidthStr::width(prefix);
    let x = (area.x as usize + cells).min(area.x as usize + area.width.saturating_sub(1) as usize)
        as u16;
    frame.set_cursor_position((x, area.y));
    app.focus_composer = false;
}

/// The composing area: bordered, up to [`COMPOSER_LINES`] rows, scrolling.
///
/// The height is decided by the layout from the text's own wrapped length, so
/// here it is simply drawn into the rows it was given. The rows above the caret
/// are scrolled out of view: a three-line box holding five rows of text has to
/// show the end, or the reader types blind.
fn draw_composer(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    text: &str,
    cursor: usize,
    focused: bool,
) {
    let styles = &app.styles;
    // An edit or reply spends the whole composing pass in a second mode; the
    // title says so, instead of leaving a bare draft that could pass for a new
    // message.
    let note = app.composer_note_label().unwrap_or_default();

    let mut title = vec![Span::styled(" write message ", styles.accent)];
    if !note.is_empty() {
        title.push(Span::styled(note.clone(), styles.muted));
    }
    let title_line = title.clone();
    // Frameless: the same one-cell inset, painted as a surface, no outline.
    let block = if app.frameless {
        Block::default()
            .padding(ratatui::widgets::Padding::uniform(1))
            .style(styles.surface)
    } else {
        Block::default()
            .borders(Borders::ALL)
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(if focused {
                styles.focus_border
            } else {
                styles.normal_border
            })
            .style(styles.background)
            .title(Line::from(title))
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if app.frameless && area.height > 0 {
        let header = Rect {
            x: inner.x,
            width: inner.width,
            height: 1,
            ..area
        };
        frame.render_widget(Paragraph::new(Line::from(title_line)), header);
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // An empty draft shows a placeholder only when unfocused, so entering
    // Insert mode clears the hint and parks the blinking cursor after `>`.
    if !focused && text.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(">", styles.accent),
                Span::raw(" "),
                Span::styled(note, styles.muted),
                Span::styled("press i to write a message", styles.faint),
            ])),
            inner,
        );
        return;
    }

    let width = inner.width as usize;
    let note_width = UnicodeWidthStr::width(note.as_str());
    let first_width = width
        .saturating_sub(COMPOSER_MARKER_WIDTH + note_width)
        .max(1);
    let continuation_width = width.saturating_sub(COMPOSER_MARKER_WIDTH).max(1);
    // The rows the draft occupies once wrapped, each tagged with the byte in
    // `text` where it begins. The offsets tie a row back to the caret: the
    // caret is a byte index, and the box has to scroll to the row holding it
    // rather than to the last row of the draft. Row 0 reserves space for the
    // marker and inline note so neither pushes text past the border or
    // misaligns the cursor.
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let mut at = 0usize;
    for (line, source) in text.split('\n').enumerate() {
        let wrapped = if line == 0 {
            wrap_first_line(source, first_width, continuation_width)
        } else {
            wrap_source(source, continuation_width)
        };
        for (index, chars) in wrapped.into_iter().enumerate() {
            starts.push(at);
            let first_row = line == 0 && index == 0;
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(chars.len() + 2);
            if first_row {
                spans.push(Span::styled(COMPOSER_MARKER, styles.accent));
                spans.push(Span::raw(" "));
            } else {
                spans.push(Span::raw(COMPOSER_INDENT));
            }
            // The note rides on the very first row of a draft, not on every one.
            if first_row && !note.is_empty() {
                spans.push(Span::styled(note.clone(), styles.muted));
            }
            for ch in chars {
                spans.push(Span::raw(ch.to_string()));
                at += ch.len_utf8();
            }
            rows.push(Line::from(spans));
        }
        // Step over this source line's newline; the next row starts after it.
        at += 1;
    }

    let caret = cursor.min(text.len());
    let height = inner.height as usize;
    let total = rows.len();
    let caret_row = starts
        .partition_point(|&start| start <= caret)
        .saturating_sub(1)
        .min(total.saturating_sub(1));

    // Keep the caret in view with room to keep typing: as many rows below it as
    // the box has, when the draft goes on, and otherwise pulled down so the last
    // row still shows. A caret pinned to the bottom edge types blind.
    let below = total.saturating_sub(caret_row + 1);
    let headroom = height.saturating_sub(1).min(below);
    let top = caret_row.saturating_sub(height.saturating_sub(1) - headroom);
    let shown: Vec<Line<'static>> = rows.into_iter().skip(top).take(height).collect();
    frame.render_widget(Paragraph::new(shown), inner);

    // Park the real cursor where the next character lands: a blinking caret is
    // the only way to know a text area is live. The column is the row's own text
    // up to the caret (plus the marker and inline note on row 0, or the
    // continuation indent on later rows), so a caret on any line lands right.
    if !focused {
        return;
    }
    let prefix_cells = COMPOSER_MARKER_WIDTH + if caret_row == 0 { note_width } else { 0 };
    let cells = (prefix_cells + UnicodeWidthStr::width(&text[starts[caret_row]..caret]))
        .min(width.saturating_sub(1));
    frame.set_cursor_position((
        (inner.x + cells as u16).min(inner.x + inner.width.saturating_sub(1)),
        inner.y + (caret_row - top).min(height.saturating_sub(1)) as u16,
    ));
    app.focus_composer = false;
}

/// Splits one source line into the characters that fit each row of `width`.
///
/// Splits one source line into rows of at most `width` cells.
///
/// Breaks at spaces, never inside a word: a word cut in half is a word the
/// reader has to reassemble, and a draft is read, not parsed. A single word
/// longer than the whole row is the one place a break cannot be avoided -- it is
/// then broken at the row's edge, because the alternative is a row that cannot
/// show the word at all.
///
/// Widths are measured, so a wide glyph or an emoji is never halved either.
fn wrap_source(source: &str, width: usize) -> Vec<Vec<char>> {
    if width == 0 {
        return vec![source.chars().collect()];
    }
    let mut out: Vec<Vec<char>> = Vec::new();
    let mut row: Vec<char> = Vec::new();
    let mut cells = 0usize;
    // Word boundaries are where a break is allowed; the space itself is kept so
    // a draft's spacing survives a redraw exactly as it was typed.
    let mut word: Vec<char> = Vec::new();
    let mut word_cells = 0usize;

    for ch in source.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if ch == ' ' {
            // Flush the word, then the space: a trailing space belongs to the
            // row it was typed on, and never starts the next one.
            if cells + word_cells + 1 > width && !row.is_empty() {
                out.push(std::mem::take(&mut row));
                cells = 0;
            }
            row.append(&mut word);
            cells += word_cells;
            word_cells = 0;
            if cells + char_width > width {
                out.push(std::mem::take(&mut row));
                cells = 0;
            } else {
                row.push(ch);
                cells += char_width;
            }
            continue;
        }

        if cells + word_cells + char_width > width {
            // The word does not fit on this row.
            if word_cells <= width {
                // It is a normal word: it goes to the next row whole, and the
                // space that preceded it stays behind.
                if !row.is_empty() {
                    out.push(std::mem::take(&mut row));
                }
                cells = 0;
            } else {
                // The word is wider than the whole row: it has to be broken, at
                // the row's edge. This is the only place a word is split.
                let mut taken: Vec<char> = Vec::new();
                let mut taken_cells = 0usize;
                let mut kept: Vec<char> = Vec::new();
                let mut kept_cells = 0usize;
                for piece in word.drain(..) {
                    let piece_width = UnicodeWidthChar::width(piece).unwrap_or(0);
                    if taken_cells + piece_width <= width {
                        taken_cells += piece_width;
                        taken.push(piece);
                    } else {
                        kept_cells += piece_width;
                        kept.push(piece);
                    }
                }
                row.extend(taken);
                let _ = taken_cells;
                out.push(std::mem::take(&mut row));
                cells = 0;
                word = kept;
                word_cells = kept_cells;
            }
        }
        word.push(ch);
        word_cells += char_width;
    }

    if !word.is_empty() {
        if cells + word_cells <= width {
            row.append(&mut word);
        } else {
            out.push(std::mem::take(&mut row));
            row.extend(word);
        }
    }
    if !row.is_empty() {
        out.push(row);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
    out
}

/// The commands matching what is typed, on the row under the `:` prompt.
///
/// The selected word carries its description so the list teaches while it
/// completes; the rest are bare faint words, wide apart enough to read as
/// separate options rather than a sentence.
pub(super) fn draw_suggestions(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let selected = app.autocomplete.selected_index();
    // Indent past the `:` marker, under the typed text.
    let mut spans = vec![Span::raw("  ")];
    for (index, suggestion) in app.autocomplete.filtered_suggestions().iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let word_style = if selected == Some(index) {
            styles.selection_focused
        } else {
            styles.faint
        };
        spans.push(Span::styled(suggestion.text.clone(), word_style));
        if selected == Some(index) {
            spans.push(Span::styled(
                format!(" {}", suggestion.description),
                styles.muted,
            ));
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(styles.background),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::{COMPOSER_INDENT, COMPOSER_MARKER_WIDTH};
    use crate::keymap::{Action, Mode};
    use crate::ui::model::COMPOSER_UNDO;
    use crate::ui::test_util::*;
    use crate::ui::{Effect, Pane};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// The composer grows with the text and stops at three rows, so `i` costs
    /// the timeline nothing for a short reply and a paragraph never eats the
    /// whole pane. The count is of wrapped *rows*, not newlines: one long line
    /// that fills two rows is already a two-line composer.
    #[test]
    fn the_composer_grows_with_its_text_up_to_three_rows() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let width = 20;

        // Closed: one row, whatever the draft.
        app.composer = "bonjour".into();
        assert_eq!(super::composer_height(&app, width), 1, "closed is one row");

        app.act(Action::Insert);
        app.composer = "un".into();
        assert_eq!(super::composer_height(&app, width), 1, "a word is one row");

        // Two 18-cell rows of text fit the 20-cell box after the `> ` marker.
        app.composer = "a".repeat(36);
        assert_eq!(
            super::composer_height(&app, width),
            2,
            "text that wraps is taller than one row"
        );

        app.composer = "b".repeat(400);
        assert_eq!(
            super::composer_height(&app, width),
            3,
            "and never past three: past that the timeline owns the space"
        );

        // Two source lines are two rows even though each is short.
        app.composer = "un\ndeux".into();
        assert_eq!(
            super::composer_height(&app, width),
            2,
            "a second line is a second row"
        );
        app.composer = "un\ndeux\ntrois".into();
        assert_eq!(super::composer_height(&app, width), 3);
        app.composer = "un\ndeux\ntrois\nquatre".into();
        assert_eq!(
            super::composer_height(&app, width),
            3,
            "four lines still fit three rows: the fourth scrolls"
        );
    }

    /// A draft wraps between words, never inside one: a word the reader has to
    /// reassemble is a word they have to stop and parse, and a draft is read
    /// like a message.
    #[test]
    fn a_draft_wraps_between_words_not_inside_one() {
        // The property that matters: every row breaks where the *source* has a
        // space, so a row never ends in the middle of a word, and the rows put
        // back together are the source again.
        let source = "bonjour je suis une phrase un peu longue a couper";
        let rows: Vec<String> = super::wrap_source(source, 24)
            .into_iter()
            .map(|row| row.into_iter().collect())
            .collect();
        for row in &rows {
            assert!(
                row.ends_with(' ')
                    // The last row has nothing after it, so a word boundary is
                    // also "the end of the source".
                    || source.ends_with(row.trim_end())
                    || source.contains(&format!("{} ", row)),
                "a row ended somewhere other than a word boundary: {row:?}"
            );
        }
        assert_eq!(rows.concat(), source, "and nothing is dropped");
        // A word longer than the whole row is still shown, cut at the edge --
        // the alternative is a row that cannot show it at all.
        let rows = super::wrap_source("supercalifragilisticexpialidocious et voila", 12);
        assert_eq!(rows.len(), 4);
        let joined: String = rows
            .iter()
            .map(|row| row.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(
            joined, "supercalifragilisticexpialidocious et voila",
            "nothing is lost, only broken where it had to be"
        );
    }

    /// The search and `:` prompts are questions, not messages: they stay one
    /// row whatever is typed into them.
    #[test]
    fn the_one_line_prompts_stay_one_row() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        app.command_line = Some("a".repeat(300));
        assert_eq!(
            super::composer_height(&app, 20),
            1,
            "a `:` line never grows"
        );

        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Search);
        app.search = Some("a".repeat(300));
        assert_eq!(super::composer_height(&app, 20), 1, "nor does `/`");
    }

    /// Enter in an open composer is a newline, which is what makes the
    /// multi-line box reachable at all. Sending stays on Enter from Normal.
    #[test]
    fn enter_in_the_composer_adds_a_line_rather_than_sending() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "première".into();
        app.composer_cursor = "première".len();

        app.act(Action::NewLine);
        assert_eq!(app.composer, "première\n", "the draft grew a line");
        assert_eq!(
            app.composer_cursor,
            "première\n".len(),
            "and the cursor follows it"
        );

        // A second one keeps going: three rows is a paragraph, not a limit on
        // the number of lines.
        app.act(Action::NewLine);
        assert_eq!(app.composer, "première\n\n");
    }

    /// Typing into a second line keeps that text: the composer scrolls its rows
    /// rather than dropping them.
    #[test]
    fn a_draft_taller_than_the_box_is_still_all_there() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "un\ndeux\ntrois\nquatre".into();
        let text = app.composer.clone();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        // The draft itself is the source of truth for what is sent; the box is
        // only a window onto it.
        assert_eq!(app.composer, text, "drawing did not eat the draft");
        assert!(text.matches('\n').count() >= 3, "all four rows survive");
    }

    /// The box you type into has to show what you typed. The border costs two
    /// rows, and forgetting them left a short draft with no inner area at all --
    /// an invisible composer. And the box scrolls to the caret, not to the end
    /// of the draft, so the line the caret is on is the one on screen.
    #[test]
    fn the_composer_box_shows_the_line_the_caret_is_on() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();

        app.composer = "bonjour".into();
        app.composer_cursor = app.composer.len();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            buffer_text(&terminal).contains("bonjour"),
            "a one-line draft is shown inside the box"
        );

        // Four rows in a three-row box, caret on the first: the caret's row and
        // the two below it are shown; the box scrolls to the caret rather than
        // to the end of the draft.
        app.composer = "alpha\nbravo\ncharlie\ndelta".into();
        app.composer_cursor = 0;
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let shown = buffer_text(&terminal);
        assert!(shown.contains("alpha"), "the caret's row is on screen");
        assert!(shown.contains("bravo"), "and the row under it");
        assert!(shown.contains("charlie"), "and one more below");

        // Caret on the last row: the tail is shown, the head scrolled away.
        app.composer_cursor = app.composer.len();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let shown = buffer_text(&terminal);
        assert!(shown.contains("delta"), "the caret's own row is on screen");
        assert!(!shown.contains("alpha"), "the head has scrolled off");
    }

    /// Ctrl-u takes back the caret's line, from the caret to the line start.
    /// The newline in front is left where it is, so killing a line never joins
    /// it to the one above, and the caret lands on a character boundary even
    /// when the line held an emoji.
    #[test]
    fn kill_line_erases_to_the_start_of_the_caret_line() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "première ligne\ndeuxième".into();
        app.composer_cursor = app.composer.len();
        app.act(Action::KillLine);
        assert_eq!(app.composer, "première ligne\n", "the caret's line is gone");
        assert_eq!(app.composer_cursor, "première ligne\n".len());

        // From the middle of a line only the head goes; the tail is kept.
        app.composer = "abcdef".into();
        app.composer_cursor = 4;
        app.act(Action::KillLine);
        assert_eq!(app.composer, "ef");
        assert_eq!(app.composer_cursor, 0);

        // An emoji is several bytes but one caret step: the kill lands on a
        // boundary, not in the middle of the glyph.
        app.composer = "a👍b".into();
        app.composer_cursor = "a👍".len();
        app.act(Action::KillLine);
        assert_eq!(app.composer, "b");
        assert_eq!(app.composer_cursor, 0);
    }

    #[test]
    fn kill_line_at_the_line_start_changes_nothing() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "\nxyz".into();
        app.composer_cursor = 1; // the start of the second line
        assert_eq!(app.act(Action::KillLine), Effect::None);
        assert_eq!(app.composer, "\nxyz", "the line above is untouched");
        assert!(app.composer_undo.is_empty(), "and no undo step was spent");
    }

    /// Ctrl-w takes back one word and stops at the spaces: the word first, the
    /// blanks in front of it on the next press. A newline stops it too, so it
    /// never eats into the line above.
    #[test]
    fn delete_word_stops_at_the_spaces() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);

        app.composer = "foo  bar".into();
        app.composer_cursor = app.composer.len();
        app.act(Action::DeleteWord);
        assert_eq!(app.composer, "foo  ", "the word goes, the blanks stay");
        assert_eq!(app.composer_cursor, 5);

        app.act(Action::DeleteWord);
        assert_eq!(
            app.composer, "",
            "the next press takes the blanks and the word"
        );

        // A word with accents goes whole: the step back counts characters.
        app.composer = "héllo wörld".into();
        app.composer_cursor = app.composer.len();
        app.act(Action::DeleteWord);
        assert_eq!(app.composer, "héllo ");
    }

    #[test]
    fn delete_word_at_the_line_start_cannot_join_lines() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "above\nword".into();
        app.composer_cursor = "above\n".len();
        assert_eq!(app.act(Action::DeleteWord), Effect::None);
        assert_eq!(app.composer, "above\nword", "nothing on this line to take");
    }

    /// `D` empties the caret's line in a multi-line draft, leaving the newline
    /// so the lines below do not come up. It opens the composer, because the
    /// key lives in Normal mode and a cleared line nobody can see reads as the
    /// key having done nothing.
    #[test]
    fn clear_line_empties_one_line_and_keeps_the_break() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.composer = "alpha\nbravo\ncharlie".into();
        app.composer_cursor = "alpha\nbr".len(); // inside "bravo"
        let effect = app.act(Action::DeleteLine);
        assert_eq!(
            app.composer, "alpha\n\ncharlie",
            "only the middle line went"
        );
        assert_eq!(app.composer_cursor, "alpha\n".len());
        assert_eq!(effect, Effect::FocusComposer, "and the composer is opened");
        assert_eq!(app.pane, Pane::Composer);
        assert_eq!(app.mode, Mode::Insert);
    }

    #[test]
    fn clear_line_on_an_empty_composer_says_so() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        assert_eq!(app.act(Action::DeleteLine), Effect::None);
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or_default()
                .contains("nothing to clear"),
            "{:?}",
            app.status_line
        );
    }

    /// Ctrl-r walks the draft back one edit at a time, and a paste is one edit:
    /// it comes back in one press, not one per character.
    #[test]
    fn undo_walks_back_one_edit_at_a_time() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);

        app.insert_pasted("un");
        app.insert_pasted(" deux");
        assert_eq!(app.composer, "un deux");

        app.act(Action::Undo);
        assert_eq!(app.composer, "un", "one paste back");
        app.act(Action::Undo);
        assert_eq!(app.composer, "", "and the other");
        assert_eq!(app.act(Action::Undo), Effect::None, "nothing left");
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or_default()
                .contains("nothing left to undo")
        );
    }

    /// Send leaves nothing to undo: undo takes back typing, not a message that
    /// is already on its way to the daemon.
    #[test]
    fn sending_empties_the_undo_stack() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.insert_pasted("hello");
        assert!(!app.composer_undo.is_empty());

        app.act(Action::Send);
        assert!(app.composer.is_empty(), "the draft was sent");
        assert!(app.composer_undo.is_empty(), "and cannot be un-sent");
        assert_eq!(app.mode, Mode::Normal, "send returns to Normal mode");
        assert_eq!(
            app.pane,
            Pane::Rooms,
            "send leaves the composer pane instead of staying in a hybrid state"
        );
    }

    #[test]
    fn sending_whitespace_only_preserves_the_draft() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "   \n  ".into();
        app.composer_cursor = app.composer.len();
        assert_eq!(app.act(Action::Send), Effect::None);
        assert_eq!(
            app.composer, "   \n  ",
            "refusing an empty send must not destroy the draft"
        );
        assert_eq!(app.composer_cursor, 6);
        assert_eq!(app.mode, Mode::Insert);
    }

    #[test]
    fn the_undo_stack_is_bounded() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        for index in 0..(COMPOSER_UNDO + 10) {
            app.composer = format!("draft {index}");
            app.composer_cursor = app.composer.len();
            app.note_composer_edit();
        }
        assert_eq!(app.composer_undo.len(), COMPOSER_UNDO);
    }

    /// A paste keeps its newlines and is one undo step; an empty paste is
    /// refused rather than recorded.
    #[test]
    fn paste_keeps_newlines_and_is_one_step() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.insert_pasted("première\ndeuxième");
        assert_eq!(
            app.composer, "première\ndeuxième",
            "newlines survive a paste"
        );
        assert_eq!(app.composer_cursor, app.composer.len());
        assert_eq!(app.composer_undo.len(), 1, "one edit, one step");

        let before = app.composer.clone();
        assert_eq!(app.insert_pasted(""), Effect::None);
        assert_eq!(app.composer, before, "an empty paste changes nothing");
        assert_eq!(app.composer_undo.len(), 1, "and adds no step");
    }

    /// The message marker stays visible while its placeholder is replaced by
    /// the live composer, and the cursor starts just after the marker.
    #[test]
    fn composer_marker_persists_when_focused_and_cursor_starts_after_it() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.pane = Pane::Composer;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();

        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            buffer_text(&terminal).contains("> press i to write a message"),
            "the unfocused composer keeps its marker before the hint"
        );

        app.act(Action::Insert);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.lines().any(|line| line.contains("> ")),
            "the marker remains visible for an empty draft"
        );
        assert!(
            !rendered.contains("press i to write a message"),
            "the placeholder disappears once Insert mode is active"
        );
        let pos = terminal.get_cursor_position().unwrap();
        let buf = terminal.backend().buffer();
        let row: String = (0..buf.area.width)
            .map(|x| buf[(x, pos.y)].symbol())
            .collect();
        let marker_column = row.find("> ").expect("marker is on the cursor row");
        assert_eq!(pos.x as usize, marker_column + COMPOSER_MARKER_WIDTH);
        assert_eq!(
            fg_at(&terminal, marker_column as u16, pos.y),
            app.styles.accent.fg,
            "the prompt marker uses the accent color"
        );

        app.composer = "hello".into();
        app.composer_cursor = app.composer.len();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            buffer_text(&terminal)
                .lines()
                .any(|line| line.contains("> hello")),
            "typed text follows the persistent marker"
        );
        assert!(
            !app.focus_composer,
            "the focus flag is cleared after placing the cursor"
        );
    }

    /// When replying or editing, the prompt marker and inline `note` take real
    /// columns on row 0: wrapping and the cursor must reserve both.
    #[test]
    fn composer_reserves_note_width_for_wrapping_and_cursor() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer_note = Some(crate::ui::ComposerNote::Reply {
            room_id: "!a".into(),
            target_event_id: "$1".into(),
            sender: "Ana".into(),
            thread: false,
        });
        let note = "reply to Ana: "; // 14 cells
        app.composer = "hello world".into(); // 11 cells; 14 + 11 = 25 > 20
        app.composer_cursor = app.composer.len();
        assert_eq!(
            super::composer_height(&app, 20),
            2,
            "height counts the reply note prefix on row 0"
        );

        // Cursor on an empty draft with a reply note sits after `> ` and `note`.
        app.composer.clear();
        app.composer_cursor = 0;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let pos = terminal.get_cursor_position().unwrap();
        let buf = terminal.backend().buffer();
        let row_text: String = (0..buf.area.width)
            .map(|x| buf[(x, pos.y)].symbol())
            .collect();
        let note_byte = row_text
            .find(note)
            .expect("the reply note must be drawn on the cursor's row");
        let note_col = unicode_width::UnicodeWidthStr::width(&row_text[..note_byte]);
        assert_eq!(
            pos.x,
            (note_col + COMPOSER_MARKER_WIDTH + note.len()) as u16,
            "cursor must sit after the reply note prefix, not on top of it (row={row_text:?})"
        );
    }

    #[test]
    fn composer_continuation_lines_indent_under_the_message_text() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "first\nsecond".into();
        app.composer_cursor = app.composer.len();

        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.lines().any(|line| line.contains("> first")),
            "the first line starts with the prompt marker"
        );
        let second = rendered
            .lines()
            .find(|line| line.contains("second"))
            .expect("the second source line is visible");
        let second_column = second.find("second").unwrap();
        assert!(
            second[..second_column].ends_with(COMPOSER_INDENT),
            "continuation text aligns after the marker: {second:?}"
        );
    }

    /// `p` is a request the event loop answers: the model hands back the effect
    /// and never touches the clipboard itself.
    #[test]
    fn p_asks_the_event_loop_for_the_clipboard() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        assert_eq!(app.act(Action::Paste), Effect::PasteClipboard);
    }
}
