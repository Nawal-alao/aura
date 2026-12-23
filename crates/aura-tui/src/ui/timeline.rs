//! The conversation pane: the messages of the open room and how they read.
//!
//! One message is a row of columns -- clock, sender, body -- with day separators
//! opening a block and a run from one person sharing a header. The renderer is
//! width-aware (it wraps and reserves room for inline images) but can also run
//! plain, the shape the tests pin. Links are collected as they are drawn so a
//! click can be resolved back to its target.

use std::collections::{HashMap, HashSet, VecDeque};

use aura_core::config::ReplyGlyph;
use aura_core::config::ReplyGlyphColour;
use aura_theme::Theme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::images::{Geometry, ImageCache};
use crate::markdown::{LinkDisplay, markdown_to_lines_with_links, plain_first_line};
use crate::style::Styles;
use crate::ui::shimmer;
use crate::ui::{App, Message, Pane, Reaction, selected_messages};
use crate::ui::{HISTORY_GHOST_DELAY, HistoryLoad};
use crate::wrap::{spans_to_line, styled_chars, wrap_lines};

/// Normalizes text for display, handling ambiguous-width characters.
///
/// - Strips variation selectors (U+FE0E text style, U+FE0F emoji style).
/// - When `ascii_icons` is true, replaces common ambiguous-width symbols
///   (emoji, box drawing, etc.) with ASCII equivalents.
/// - Removes zero-width joiners (U+200D) when `ascii_icons` is true.
/// - This runs before markdown parsing so the normalized text is what gets
///   measured and rendered.
pub fn normalize_text(text: &str, ascii_icons: bool) -> String {
    if !ascii_icons {
        // Just strip variation selectors even in Unicode mode.
        return text
            .chars()
            .filter(|&c| !matches!(c, '\u{FE0E}' | '\u{FE0F}'))
            .collect();
    }

    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        // Strip variation selectors.
        if matches!(c, '\u{FE0E}' | '\u{FE0F}') {
            continue;
        }
        // Replace zero-width joiner with nothing (it only affects emoji composition).
        if c == '\u{200D}' {
            continue;
        }
        // Replace common ambiguous-width symbols with ASCII equivalents.
        let replacement = match c {
            // Check marks / bullets
            '✓' | '✔' | '✅' => "[OK]",
            '✗' | '✘' | '❌' => "[X]",
            '✳' | '✱' | '✲' | '✴' => "*",
            '⬛' | '⬜' | '◼' | '◻' => "[#]",
            '●' | '○' | '◆' | '◇' => "[o]",
            '■' | '□' | '▪' | '▫' => "[#]",
            '►' | '▶' | '▷' => ">",
            '◄' | '◀' | '◁' => "<",
            // Arrows
            '→' | '⇒' | '➡' => "->",
            '←' | '⇐' | '⬅' => "<-",
            '↑' | '⇑' | '⬆' => "^",
            '↓' | '⇓' | '⬇' => "v",
            '↔' | '⇔' => "<->",
            // Misc symbols
            '★' | '☆' | '⭐' => "*",
            '♥' | '♡' | '❤' => "<3",
            '♠' | '♣' | '♦' => "[+]",
            // Box drawing (keep simple ones, replace complex)
            '┌' | '┍' | '┎' | '┏' => "+",
            '┐' | '┑' | '┒' | '┓' => "+",
            '└' | '┕' | '┖' | '┗' => "+",
            '┘' | '┙' | '┚' | '┛' => "+",
            '├' | '┝' | '┞' | '┟' => "+",
            '┤' | '┥' | '┦' | '┧' => "+",
            '┬' | '┭' | '┮' | '┯' => "+",
            '┴' | '┵' | '┶' | '┷' => "+",
            '┼' | '┽' | '┾' | '┿' => "+",
            '│' | '┃' | '┆' | '┇' => "|",
            '─' | '━' | '┄' | '┅' => "-",
            // Keep other characters as-is
            _ => {
                out.push(c);
                continue;
            }
        };
        out.push_str(replacement);
    }
    out
}

pub(crate) fn draw_timeline(frame: &mut Frame, app: &mut App, area: Rect) {
    // Ask for the open room's images before borrowing the rest of the app; a
    // room switch is exactly when the new room's photos should start loading.
    app.request_visible_images();
    let styles = &app.styles;
    let focused = app.pane == Pane::Timeline;

    let title = app
        .selected()
        .map_or_else(|| "timeline".to_string(), |room| room.name.clone());

    // Frameless panels sit on a recessed surface; framed panels are transparent
    // and flush with the page, so the terminal's transparency shows through.
    let body_style = if app.frameless {
        styles.surface
    } else {
        styles.background
    };

    let panel_title = (!app.frameless).then_some(title.as_str());
    let mut inner = crate::ui::panel::draw(frame, app, area, panel_title, focused);

    if let Some(unjoined_space) = app
        .selected()
        .filter(|room| room.is_space)
        .map(|room| room.unjoined)
    {
        app.links.clear();
        app.image_placements.clear();
        let hint = if unjoined_space {
            "Entrée : plier/déplier · S : parcourir · U : rejoindre"
        } else {
            "Entrée : plier/déplier · S : parcourir"
        };
        frame.render_widget(Paragraph::new(hint).style(styles.faint), inner);
        return;
    }

    let status = app.selected().and_then(|room| {
        if app.older_loads.contains(&room.room_id) {
            Some((
                "chargement des anciens messages…".to_string(),
                app.older_load_elapsed(&room.room_id).unwrap_or_default(),
            ))
        } else if let Some(reason) = app.older_failures.get(&room.room_id) {
            Some((
                format!("échec, appuie sur k pour réessayer: {reason}"),
                std::time::Duration::ZERO,
            ))
        } else if let Some(load @ HistoryLoad::Loading { .. }) = app
            .history_load(&room.room_id)
            .filter(|load| load.is_loading())
        {
            Some(("chargement des messages…".to_string(), load.elapsed()))
        } else if app.history_exhausted.contains(&room.room_id) {
            Some((
                "début de la conversation".to_string(),
                std::time::Duration::ZERO,
            ))
        } else {
            None
        }
    });
    if let Some((label, elapsed)) = status
        && inner.height > 0
    {
        let failed = label.starts_with("échec");
        let loading = label.starts_with("chargement");
        let style = if failed {
            styles.danger
        } else if label == "début de la conversation" {
            styles.faint
        } else {
            styles.accent
        };
        let prefix = if loading {
            let glyph = if app.animations {
                crate::ui::spinner::frame(elapsed, app.spinner_unicode)
            } else {
                crate::ui::spinner::still(app.spinner_unicode)
            };
            format!("{glyph} ")
        } else if failed {
            "! ".to_string()
        } else {
            String::new()
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(label, style),
            ])),
            Rect { height: 1, ..inner },
        );
        inner.y += 1;
        inner.height -= 1;
    }

    // Real messages when the daemon has sent any, and the room's preview
    // otherwise. The fallback matters for a TUI that attaches mid-sync: showing
    // "no messages yet" for a room with forty unread would read as data loss,
    // and the preview is already in the status the daemon published.
    let available = inner.height as usize;
    let text_width = inner.width as usize;

    let mut links = LinkCollection::new(LinkDisplay {
        domain_hint: app.link_options.domain_hint,
    });
    let (body, cursor_line, slots) = match selected_messages(app) {
        Some(messages) if !messages.is_empty() => render_timeline(
            messages,
            styles,
            &app.theme,
            available,
            RenderOptions {
                width: text_width,
                date_separators: true,
                group_senders: true,
                reserve_images: app.images_enabled,
                reply_glyph: app.reply_glyph,
                reply_glyph_colour: app.reply_glyph_colour,
                ascii_icons: app.ascii_icons,
                expanded_quote: app.expanded_quote.as_deref(),
            },
            if app.images_enabled {
                Some(&app.images)
            } else {
                None
            },
            app.cursor.as_deref(),
            app.search_engine.query(),
            &mut links,
        ),
        _ => (
            placeholder_lines(app, available, text_width),
            None,
            Vec::new(),
        ),
    };

    // While scrolled back, skip the newest lines off the top. Scrollback counts
    // backwards from the bottom, so the window walks toward older messages.
    // A pane shorter than its own content still has to draw something, so the
    // window start is clamped rather than allowed to underflow.
    let window = body.len().min(available);
    let skipped = app.scrollback.min(body.len().saturating_sub(window));
    let start = body.len() - window - skipped;

    // A motion can leave the cursor outside the window: a page hop, a jump to
    // oldest or newest, or a `j`/`k` that runs while the selection sits at an
    // edge. The window height only exists here, in the render pass, so this is
    // the one place the view re-anchors on the cursor -- and it is gated by a
    // flag latched by the motion itself, so a plain scroll or an arriving
    // message never yanks the view around on its own.
    if app.view_follows_cursor && window > 0 {
        if let Some(line) = cursor_line {
            if line < start {
                // Cursor above the window: pull the view up to it, cursor on
                // the top line.
                app.scrollback = body.len() - window - line;
            } else if line >= start + window {
                // Cursor below the window: push the view down to it, cursor on
                // the bottom line. `start + window` is the row after the last
                // visible one, so a cursor at the very bottom edge already sits
                // inside the window and needs no fix.
                let anchored = line
                    .saturating_add(1)
                    .saturating_sub(window)
                    .min(body.len().saturating_sub(window));
                app.scrollback = body.len() - window - anchored;
            }
        }
        // Consumed here, whether or not the cursor needed moving: the motion
        // that latched it has already been answered.
        app.view_follows_cursor = false;
    }
    let skipped = app.scrollback.min(body.len().saturating_sub(window));
    let start = body.len() - window - skipped;
    // Keep the stored offset honest so hints/overlays reflect the real view.
    app.scrollback = skipped;

    // The cursor's line, patched into the visible window so a selection that
    // scrolled out of view simply stops being highlighted rather than dragging
    // the view around. Only the selected message's own line is styled; the rows
    // around it keep their normal foreground so the conversation stays readable.
    let mut visible: Vec<Line> = body.into_iter().skip(start).take(window).collect();
    if let Some(line) = cursor_line
        .and_then(|index| index.checked_sub(start))
        .filter(|&i| i < visible.len())
    {
        let style = if focused {
            styles.selection_focused
        } else {
            styles.selection
        };
        for span in &mut visible[line].spans {
            span.style = span.style.patch(style);
        }
    }
    // Rebuild the image overlay for this frame. A reserved row only exists in
    // the window when it is on screen; the pane's origin converts the row into
    // an absolute cell, which is what the Kitty escape positions by.
    app.image_placements.clear();
    for slot in &slots {
        let Some((top_row, rows_here)) = visible_slice(slot.line, slot.rows, start, window) else {
            continue;
        };
        let y = inner.y + (slot.line + top_row as usize).saturating_sub(start) as u16;
        let x = inner.x + slot.body_column as u16;
        if let Some(placement) = app.images.placement(
            &slot.mxc_uri,
            Geometry {
                x,
                y,
                cols: slot.cols,
                rows: slot.rows,
                top_row,
                rows_here,
            },
        ) {
            app.image_placements.push(placement);
        }
    }

    // If a full redraw was requested (room change, resize, Ctrl-L), clear the
    // timeline area first to avoid leftover characters from the previous room.
    if app.force_timeline_redraw {
        frame.render_widget(Clear, inner);
        app.force_timeline_redraw = false;
    }

    frame.render_widget(Paragraph::new(visible).style(body_style), inner);

    // When the reader has scrolled away from the newest messages, mark it so
    // "where am I?" has an answer on screen and not just in muscle memory.
    if skipped > 0 && inner.height > 0 {
        let label = format!(" ↑ {} ", skipped);
        let width = UnicodeWidthStr::width(label.as_str()) as u16;
        if width < inner.width {
            let area = Rect {
                x: inner.x + inner.width - width,
                y: inner.y,
                width,
                height: 1,
            };
            frame.render_widget(Paragraph::new(Line::from(Span::styled(label, styles.muted))), area);
        }
    }

    // The links the render found become the app's, so a keypress later does not
    // have to parse the message again to learn where its links were.
    app.links = links.take();
}

/// The timeline body for a room with nothing to draw yet.
///
/// Three distinct states, in order of precedence: the history is still coming (a
/// skeleton, but only past [`HISTORY_GHOST_DELAY`] so a fast answer never
/// flashes), the load failed (the reason, plus the key that retries it), or the
/// room is simply empty. The preview line survives for the daemonless preview,
/// where no load is ever begun and the room list's last-message line is all
/// there is to show.
fn placeholder_lines(app: &App, available: usize, text_width: usize) -> Vec<Line<'static>> {
    let styles = &app.styles;
    let Some(room) = app.selected() else {
        return vec![Line::from(Span::styled(
            "select a room on the left",
            styles.faint,
        ))];
    };

    match app.history_load(&room.room_id) {
        // Inside the delay, draw nothing: a skeleton that lasts one frame reads
        // as a flicker, so the timeline stays as it was until the wait is real.
        Some(load) if load.is_loading() && load.elapsed() < HISTORY_GHOST_DELAY => Vec::new(),
        Some(load @ HistoryLoad::Loading { .. }) => {
            skeleton_lines(app, load.elapsed(), available, text_width)
        }
        Some(HistoryLoad::Failed(reason)) => vec![Line::from(Span::styled(
            format!("could not load messages: {reason} (Enter retries)"),
            styles.danger,
        ))],
        None => {
            // Aligned to the same gutter as a real message row, so the text
            // starts where the timeline would have started. The label used to be
            // the bare word "preview", which read as a sender name and collided
            // with the "preview" connection indicator in the header.
            if !room.preview.is_empty() {
                let blank = Span::styled(" ".repeat(CLOCK_COLUMNS + 1), styles.faint);
                let label = Span::styled(
                    format!("{:<SENDER_COLUMNS$} ", "last message"),
                    styles.muted,
                );
                let separator = Span::styled("│ ", styles.rule);
                let text = Span::styled(room.preview.clone(), styles.foreground);
                vec![Line::from(vec![blank, label, separator, text])]
            } else {
                vec![Line::from(Span::styled(
                    "no messages in this room yet",
                    styles.faint,
                ))]
            }
        }
    }
}

/// A solid block, so a ghost row reads as a bar of text rather than as a dither
/// pattern. The ASCII fallback keeps the same "solid" reading where the terminal
/// cannot draw the block.
const SKELETON_BLOCK: &str = "█";
const SKELETON_BLOCK_ASCII: &str = "#";

/// How many ghost rows the skeleton draws when the pane has room for them.
const SKELETON_ROWS: usize = 8;

/// The share of the body width each ghost row fills.
///
/// Fixed rather than random: a layout that changed every frame would fidget, and
/// a test cannot pin a random one. The ups and downs are what make the rows read
/// as text of different lengths rather than as one solid block.
const SKELETON_LENGTHS: [f32; 8] = [0.55, 0.82, 0.42, 0.9, 0.63, 0.5, 0.74, 0.6];

/// The rows standing in for messages on their way.
///
/// Each row is a bar indented by the clock-and-sender margin, so it starts
/// exactly where a message body would, and of a length that varies from row to
/// row: the shape of a conversation rather than one solid block. A soft band of
/// light sweeps across the bars, a beat behind on each row below, so the motion
/// descends in a diagonal -- see [`crate::ui::shimmer`]. The spinner sits in a
/// separate status row above the conversation body.
///
/// With animations off, or on a terminal that does not advertise 24-bit colour,
/// the bars are fixed: no sweep, no motion at all.
fn skeleton_lines(
    app: &App,
    elapsed: std::time::Duration,
    available: usize,
    text_width: usize,
) -> Vec<Line<'static>> {
    let (base, peak) = app.styles.skeleton_bounds();
    let ramp = shimmer::Ramp::new(base, peak);
    let moving = app.animations && app.truecolor;
    let block = if app.spinner_unicode {
        SKELETON_BLOCK
    } else {
        SKELETON_BLOCK_ASCII
    };

    let indent = " ".repeat(PREFIX_COLUMNS.saturating_sub(2));
    let body_cells = text_width.saturating_sub(PREFIX_COLUMNS).max(1);
    let rows = available.min(SKELETON_ROWS);
    let mut lines = Vec::with_capacity(rows);
    for row in 0..rows {
        let fraction = SKELETON_LENGTHS[row % SKELETON_LENGTHS.len()];
        let length = ((body_cells as f32 * fraction).round() as usize).clamp(1, body_cells);

        let mut spans = vec![
            Span::raw(indent.clone()),
            Span::styled("│", app.styles.divider),
            Span::raw(" "),
        ];
        if moving {
            let levels = shimmer::row_levels(elapsed, row, length);
            spans.extend(shimmer_spans(&ramp, block, &levels));
        } else {
            let style = Style::default().fg(ramp.color(shimmer::LEVELS - 1));
            spans.push(Span::styled(block.repeat(length), style));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// Turns a run of levels into as few styled spans as possible.
///
/// Adjacent cells at the same level share one span, so a smooth band of twenty
/// shades in an eighty-column row is a handful of spans, not eighty.
fn shimmer_spans(ramp: &shimmer::Ramp, block: &str, levels: &[usize]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut start = 0;
    while start < levels.len() {
        let level = levels[start];
        let mut end = start + 1;
        while end < levels.len() && levels[end] == level {
            end += 1;
        }
        let style = Style::default().fg(ramp.color(level));
        spans.push(Span::styled(block.repeat(end - start), style));
        start = end;
    }
    spans
}

/// The pick list a reader chooses one of several links from.
///
/// Drawn over the timeline, because it is a question about a line that is
/// already on screen and a reader should not have to remember what they were
/// looking at to answer it.
pub(crate) fn draw_link_picker(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let Some(picker) = &app.link_picker else {
        return;
    };

    let rows = picker.links.len().min(8) as u16 + 2;
    let height = rows.min(area.height);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(styles.focus_border)
        .title(Span::styled(" open which link? ", styles.muted))
        .style(styles.surface);
    let area = Rect {
        x: area.x,
        y: area.y + area.height.saturating_sub(height),
        width: area.width,
        height,
    };
    let inner = block.inner(area);
    // Cleared before the block: the picker spans the full width over both
    // panes, and a block only restyles the cells under it -- the pane borders
    // and the tree rails would otherwise stay drawn straight through the popup.
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    let items: Vec<ListItem> = picker
        .links
        .iter()
        .take(8)
        .enumerate()
        .map(|(index, link)| {
            let marker = if index == picker.cursor { "->" } else { "  " };
            let domain = link.domain();
            ListItem::new(Line::from(vec![
                Span::styled(marker, styles.accent),
                Span::raw(" "),
                Span::styled(format!("{} ", index + 1), styles.faint),
                Span::styled(
                    crate::links::sanitize(&link.label)
                        .chars()
                        .take(inner.width as usize / 2)
                        .collect::<String>(),
                    if index == picker.cursor {
                        styles.link
                    } else {
                        styles.foreground
                    },
                ),
                Span::styled(format!(" ({domain})"), styles.link_domain),
            ]))
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

/// The slice of an image that falls inside the visible window, as
/// `(rows_above_the_slice, rows_in_the_slice)`.
///
/// The window covers body rows `[start, start + window)`, the image covers
/// `[line, line + rows)`. What is left after cutting away the rows the pane has
/// already scrolled past is what gets drawn, and only that: an image mostly off
/// screen is still a full-scale image with a slice missing, never the whole
/// picture squeezed into the rows that happen to remain. `None` means none of
/// the image is in the window -- either it has scrolled out above, or it has not
/// arrived at the bottom yet.
pub(crate) fn visible_slice(
    line: usize,
    rows: u16,
    start: usize,
    window: usize,
) -> Option<(u16, u16)> {
    if window == 0 || rows == 0 {
        return None;
    }
    let first = line.max(start);
    let last = (line + rows as usize).min(start + window);
    if first >= last {
        return None;
    }
    Some(((first - line) as u16, (last - first) as u16))
}

/// How many attachments a single draw may ask the daemon to fetch. A backfilled
/// room can hold hundreds of photos, and the IPC channel they share also carries
/// the conversation.
pub(crate) const IMAGE_REQUESTS_PER_DRAW: usize = 24;

/// Minimum width of the sender column, so message bodies all start at the same column.
pub(crate) const SENDER_COLUMNS: usize = 12;
/// Width of the clock column: "HH:MM" plus the gap after it.
pub(crate) const CLOCK_COLUMNS: usize = 5;
const MAX_TIMELINE_COLUMNS: usize = 100;

/// Pads or truncates to `width` display columns.
pub(crate) fn pad_to(text: &str, width: usize) -> String {
    let text_width = UnicodeWidthStr::width(text);
    if text_width > width {
        let (prefix, _) = take_display_chars(text, width.saturating_sub(1));
        return format!("{prefix}…");
    }
    format!("{text}{}", " ".repeat(width - text_width))
}

fn short_sender(sender: &str) -> &str {
    let localpart = sender.strip_prefix('@').unwrap_or(sender);
    localpart
        .split_once(':')
        .map_or(localpart, |(localpart, _)| localpart)
}

fn sender_labels(messages: &VecDeque<Message>) -> HashMap<&str, String> {
    let mut identities: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut authors = Vec::new();
    for message in messages {
        authors.push(message.sender.as_str());
        if let Some(author) = message
            .reply
            .as_ref()
            .and_then(|reply| reply.author.as_deref())
            .filter(|author| !author.is_empty() && *author != "you")
        {
            authors.push(author);
        }
    }
    for author in &authors {
        identities
            .entry(short_sender(author))
            .or_default()
            .insert(*author);
    }

    authors
        .into_iter()
        .map(|author| {
            let short = short_sender(author);
            let label = if identities.get(short).is_some_and(|ids| ids.len() > 1) {
                author.to_string()
            } else {
                short.to_string()
            };
            (author, label)
        })
        .collect()
}

fn sender_column_width(labels: &HashMap<&str, String>) -> usize {
    labels
        .values()
        .map(|label| UnicodeWidthStr::width(label.as_str()))
        .max()
        .unwrap_or(SENDER_COLUMNS)
        .max(SENDER_COLUMNS)
}

fn prefix_columns(sender_width: usize) -> usize {
    CLOCK_COLUMNS + 1 + sender_width + 1 + 2
}

/// Wall-clock time of a message, as `HH:MM` in the user's local time.
///
/// Local, not UTC: a chat client showing UTC is off by hours for most of the
/// world and reads as a bug immediately. `localtime_r` because `SystemTime`
/// knows nothing about zones and a date library is more than this needs.
///
/// The date is deliberately omitted. A session is read in one sitting, and being
/// able to place a message in the conversation matters more than "yesterday at
/// 23:40"; the room list carries the relative age when it is needed.
///
/// A timestamp of 0 means "unknown" from the daemon, so it renders as dashes
/// rather than as 1970.
pub(crate) fn clock_label(timestamp: u64) -> String {
    if timestamp == 0 {
        return "--:--".to_string();
    }

    #[cfg(unix)]
    {
        let seconds = timestamp as libc::time_t;
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        // Null is deliberately not checked: localtime_r only returns null for
        // out-of-range values, and a bad clock must not crash the renderer.
        if unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null() {
            return utc_label(timestamp);
        }
        format!("{:02}:{:02}", parts.tm_hour, parts.tm_min)
    }

    #[cfg(not(unix))]
    {
        utc_label(timestamp)
    }
}

pub(crate) fn utc_label(timestamp: u64) -> String {
    format!(
        "{:02}:{:02}",
        (timestamp / 3600) % 24,
        (timestamp / 60) % 60
    )
}

/// Reactions grouped by key, in first-seen order, with a count.
///
/// Grouped rather than listed: three people reacting 👍 is one glyph with a
/// number, not three identical emoji in a row. Order is first-seen rather than
/// alphabetical so the line does not reorder itself when a new key arrives.
pub(crate) fn reaction_summary(reactions: &[Reaction]) -> Vec<(&str, usize)> {
    let mut grouped: Vec<(&str, usize)> = Vec::new();

    for reaction in reactions {
        match grouped
            .iter_mut()
            .find(|(key, _)| *key == reaction.key.as_str())
        {
            Some((_, count)) => *count += 1,
            None => grouped.push((&reaction.key, 1)),
        }
    }

    grouped
}

/// The line a reply opens with: `author: "first line of the quoted message"`.
///
/// A reply's reference line, resolved into the two things it is drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyQuote {
    /// Who wrote the quoted message. Never cut: a reader scanning the quote for
    /// "is this aimed at me" reads the name first.
    pub(crate) author: String,
    /// What they said, already stripped of markdown and cut to its first line.
    pub(crate) body: String,
}

/// Resolved against the rows on screen first: a reply sent by this client
/// carries no fallback text, and the message it answers is almost always the
/// row just above it. The daemon-parsed fallback covers the other case -- a
/// reply whose target was never backfilled, or fell out of history.
///
/// A target that failed to decrypt is not quoted: its body is a placeholder,
/// and the fallback the *sending* client wrote (which decrypts as part of this
/// reply) is the only readable text left.
pub(crate) fn reply_quote(message: &Message, messages: &VecDeque<Message>) -> Option<ReplyQuote> {
    let context = message.reply.as_ref()?;

    let target = messages
        .iter()
        .find(|row| row.event_id == context.in_reply_to)
        .filter(|row| row.decrypted);

    let (author, body) = match target {
        Some(target) => (
            if target.is_own {
                "you".to_string()
            } else {
                target.sender.clone()
            },
            target.body.clone(),
        ),
        None => (
            context.author.clone().unwrap_or_default(),
            context.body.clone().unwrap_or_default(),
        ),
    };

    let quoted = plain_first_line(&body);
    let quote = ReplyQuote {
        author,
        body: quoted,
    };
    if quote.author.is_empty() && quote.body.is_empty() {
        return None;
    }
    Some(quote)
}

/// A compact one-line preview for a reply.
fn reply_preview_line(
    quote: &ReplyQuote,
    author: &str,
    glyph_style: Style,
    glyph: &ReplyGlyph,
    styles: &Styles,
    body_width: usize,
    prefix: &[Span<'static>],
) -> Line<'static> {
    let glyph_text = match glyph {
        ReplyGlyph::Box => "↳",
        ReplyGlyph::Ascii => ">",
        ReplyGlyph::Nerd => glyph.glyph(),
    };
    let lead = if author.is_empty() {
        format!("{glyph_text} ")
    } else {
        format!("{glyph_text} {author} : ")
    };
    let lead_width = UnicodeWidthStr::width(lead.as_str());
    let available = if body_width == 0 {
        usize::MAX
    } else {
        body_width.saturating_sub(lead_width)
    };
    let body_width = if quote.body.is_empty() || available == usize::MAX {
        available
    } else {
        available.saturating_sub(1)
    };
    let (body, rest) = take_display_chars(&quote.body, body_width);

    let mut spans = prefix.to_vec();
    spans.push(Span::styled(glyph_text.to_string(), glyph_style));
    if author.is_empty() {
        spans.push(Span::raw(" "));
    } else {
        spans.push(Span::styled(format!(" {author} : "), styles.muted));
    }
    spans.push(Span::styled(body, styles.muted));
    if !rest.is_empty() {
        spans.push(Span::styled("…", styles.muted));
    }
    Line::from(spans)
}

#[cfg(test)]
const QUOTE_LINES: usize = 2;

#[cfg(test)]
pub(super) fn quote_rows(
    quote: &ReplyQuote,
    author_style: Style,
    glyph_style: Style,
    glyph: &ReplyGlyph,
    styles: &Styles,
    body_width: usize,
) -> Vec<Line<'static>> {
    let gutter = " ".repeat(PREFIX_COLUMNS);
    let opener = glyph.glyph();
    let rail = glyph.rail();
    let text_column = UnicodeWidthStr::width(opener) + 1;
    let continuation_lead = text_column.saturating_sub(UnicodeWidthStr::width(rail));
    let available = if body_width > 0 {
        body_width.saturating_sub(text_column)
    } else {
        usize::MAX
    };
    let author_span = if quote.author.is_empty() {
        Vec::new()
    } else {
        vec![
            Span::styled(quote.author.clone(), author_style),
            Span::styled(": ", styles.quote),
        ]
    };
    let lead_width: usize = author_span
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let opening = Span::styled("\"", styles.quote);
    let closing = Span::styled("\"", styles.quote);
    let ellipsis = Span::styled("…", styles.quote);
    let first_room = available.saturating_sub(lead_width + 1);
    let (first, rest) = take_display_chars(&quote.body, first_room);
    let mut first_line = vec![
        Span::raw(gutter.clone()),
        Span::styled(opener.to_string(), glyph_style),
        Span::raw(" "),
    ];
    first_line.extend(author_span);
    first_line.push(opening);
    if rest.is_empty() {
        first_line.push(Span::styled(first, styles.quote));
        first_line.push(closing);
        return vec![Line::from(first_line)];
    }
    first_line.push(Span::styled(first, styles.quote));
    let second_room = available.saturating_sub(2);
    let (second, still_rest) = take_display_chars(rest.trim_start(), second_room);
    let mut second_line = vec![
        Span::raw(format!("{gutter}{rail}{}", " ".repeat(continuation_lead))),
        Span::styled(second, styles.quote),
    ];
    if !still_rest.is_empty() {
        second_line.push(ellipsis);
    }
    second_line.push(closing);
    vec![Line::from(first_line), Line::from(second_line)]
}

/// The most leading characters of `text` that fit in `width` display cells, and
/// whatever follows them.
///
/// Splits on character boundaries and measures cells, so a wide glyph or an
/// emoji is never cut in half -- which is what a byte slice would do, and what
/// turns a quoted message into mojibake.
pub(crate) fn take_display_chars(text: &str, width: usize) -> (String, String) {
    if width == 0 {
        return (String::new(), text.to_string());
    }
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + char_width > width {
            return (text[..index].to_string(), text[index..].to_string());
        }
        used += char_width;
    }
    (text.to_string(), String::new())
}

/// The list a reader picks one of several links from.
///
/// A message can carry more than one, and opening the wrong one is worse than
/// being asked. The list is numbered so a digit jumps straight to it, and the
/// cursor is an index for `j`/`k`.
#[derive(Debug, Clone)]
pub(crate) struct LinkPicker {
    pub links: Vec<crate::links::Link>,
    pub cursor: usize,
    /// Whether the chosen link will be opened or copied.
    pub copy: bool,
}

/// Where the links a render pass finds are put.
///
/// Owned rather than borrowed so the test entry points can pass a scratch
/// buffer with one token and ignore it, and so the real render pass can read
/// what it found without a copy. A render that only draws a label has thrown
/// away the address, and a keypress later then has nothing to act on.
#[derive(Debug, Default)]
pub(crate) struct LinkCollection {
    pub(crate) urls: Vec<crate::links::Link>,
    /// How the domain beside a link is drawn. Absent means the default.
    pub(crate) display: Option<crate::markdown::LinkDisplay>,
}

impl LinkCollection {
    /// A collection the caller reads afterwards.
    pub fn new(display: crate::markdown::LinkDisplay) -> Self {
        Self {
            urls: Vec::new(),
            display: Some(display),
        }
    }

    /// The links found, in the order they appear.
    pub fn take(&mut self) -> Vec<crate::links::Link> {
        std::mem::take(&mut self.urls)
    }

    /// How the domain beside a link is drawn.
    fn display(&self) -> crate::markdown::LinkDisplay {
        self.display.unwrap_or_default()
    }
}

/// Renders one message body, with its links.
///
/// The narrow seam the link tests need: a body in, lines and links out, with no
/// timeline, no header and no clipping got in the way.
#[cfg(test)]
pub fn render_body_with_links(markdown: &str) -> (Vec<Line<'static>>, Vec<crate::links::Link>) {
    let theme = aura_theme::Theme::default();
    let mut links = LinkCollection::new(LinkDisplay { domain_hint: true });
    let lines =
        markdown_to_lines_with_links(markdown, &theme, &links.display(), 0, &mut links.urls);
    (lines, links.take())
}

/// Minimum prefix width: clock, sender, and the continuous divider.
pub(crate) const PREFIX_COLUMNS: usize = CLOCK_COLUMNS + SENDER_COLUMNS + 4;

/// How close two messages must be to share one header. Five minutes keeps a
/// back-and-forth as one block while a fresh topic starts fresh.
pub(crate) const GROUP_WINDOW: u64 = 5 * 60;

/// A place in the rendered lines that an inline image fills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImageSlot {
    /// Index into the returned lines where the image begins.
    pub(crate) line: usize,
    pub(crate) mxc_uri: String,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    /// Body column after the clock, sender, and divider.
    pub(crate) body_column: usize,
}

/// Knobs that turn the plain renderer into the one a real pane uses.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RenderOptions<'a> {
    /// Text columns available to the timeline, border excluded. Zero means "no
    /// wrap" -- the mode the unit tests and fixtures use, where no terminal
    /// width exists.
    pub(crate) width: usize,
    pub(crate) date_separators: bool,
    pub(crate) group_senders: bool,
    pub(crate) reserve_images: bool,
    /// Which glyph opens a quoted message and carries its continuation.
    pub(crate) reply_glyph: ReplyGlyph,
    /// What colour the reply glyphs are drawn in.
    pub(crate) reply_glyph_colour: ReplyGlyphColour,
    /// Whether to replace ambiguous-width symbols with ASCII equivalents.
    pub(crate) ascii_icons: bool,
    /// The one message whose blockquote is currently expanded.
    pub(crate) expanded_quote: Option<&'a str>,
}

impl RenderOptions<'static> {
    /// No width, no decoration: the shape the unit tests use.
    #[cfg(test)]
    const PLAIN: Self = Self {
        width: 0,
        date_separators: false,
        group_senders: false,
        reserve_images: false,
        reply_glyph: ReplyGlyph::Box,
        reply_glyph_colour: ReplyGlyphColour::Sender,
        ascii_icons: false,
        expanded_quote: None,
    };
}

/// Renders messages without the width-dependent adornments.
///
/// Kept as the plain entry point so the render tests stay about the text and
/// not about a terminal's width; the timeline itself calls [`render_timeline`].
#[cfg(test)]
pub(crate) fn render_messages(
    messages: &VecDeque<Message>,
    styles: &Styles,
    theme: &Theme,
    _height: usize,
    cursor: Option<&str>,
    search_query: &str,
) -> (Vec<Line<'static>>, Option<usize>) {
    let mut discarded = LinkCollection::default();
    let (lines, cursor_line, _slots) = render_timeline(
        messages,
        styles,
        theme,
        _height,
        RenderOptions::PLAIN,
        None,
        cursor,
        search_query,
        &mut discarded,
    );
    (lines, cursor_line)
}

fn wrap_message_lines(
    lines: Vec<Line<'static>>,
    width: usize,
    expanded_quote: bool,
    styles: &Styles,
) -> Vec<Line<'static>> {
    if width == 0 {
        return lines;
    }

    let mut wrapped = Vec::new();
    for mut line in lines {
        if !is_blockquote_line(&line) {
            wrapped.extend(wrap_lines(vec![line], width));
            continue;
        }

        let prefix = line.spans.remove(0);
        let content = prefix.content.strip_prefix("│ ").unwrap_or_default();
        if !content.is_empty() {
            line.spans
                .insert(0, Span::styled(content.to_string(), prefix.style));
        }
        let quote_width = width.saturating_sub(2).max(1);
        for mut row in wrap_lines(vec![line], quote_width) {
            row.spans.insert(0, Span::styled("│ ", prefix.style));
            wrapped.push(row);
        }
    }

    collapse_blockquotes(wrapped, width, expanded_quote, styles)
}

fn collapse_blockquotes(
    lines: Vec<Line<'static>>,
    width: usize,
    expanded_quote: bool,
    styles: &Styles,
) -> Vec<Line<'static>> {
    let mut collapsed = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        if !is_blockquote_line(&lines[index]) {
            collapsed.push(lines[index].clone());
            index += 1;
            continue;
        }

        let start = index;
        while index < lines.len() && is_blockquote_line(&lines[index]) {
            index += 1;
        }
        let quote = &lines[start..index];
        if quote.len() <= 2 {
            collapsed.extend_from_slice(quote);
        } else if expanded_quote {
            collapsed.extend_from_slice(&quote[..quote.len() - 1]);
            collapsed.push(append_fitting_suffix(
                quote.last().expect("nonempty quote"),
                " [v]",
                width,
                "v",
                styles,
            ));
        } else {
            collapsed.push(quote[0].clone());
            collapsed.push(append_fitting_suffix(
                &quote[1], "… [v]", width, "[v]", styles,
            ));
        }
    }
    collapsed
}

fn is_blockquote_line(line: &Line<'_>) -> bool {
    line.spans.first().is_some_and(|span| {
        span.content.starts_with("│ ") && span.style.add_modifier.contains(Modifier::ITALIC)
    })
}

fn is_blank_line(line: &Line<'_>) -> bool {
    line.spans.iter().all(|span| span.content.is_empty())
}

fn append_fitting_suffix(
    line: &Line<'static>,
    suffix: &str,
    width: usize,
    narrow_suffix: &str,
    styles: &Styles,
) -> Line<'static> {
    let suffix = if UnicodeWidthStr::width(suffix) <= width {
        suffix
    } else {
        narrow_suffix
    };
    let available = width.saturating_sub(UnicodeWidthStr::width(suffix));
    let mut used = 0;
    let mut content = Vec::new();
    for (ch, style) in styled_chars(line) {
        let cells = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cells > available {
            break;
        }
        used += cells;
        content.push((ch, style));
    }
    let mut result = spans_to_line(content);
    result
        .spans
        .push(Span::styled(suffix.to_string(), styles.quote));
    result
}

/// Formats messages into styled lines, newest last, plus the inline images they
/// reserve room for.
///
/// A body is one line per source line by default; when a width is supplied it is
/// word-wrapped, with the continuation lines indented to the body column so they
/// read as one message rather than several. Day separators open a new block of
/// the conversation and a run of messages from one person shares a header, so a
/// busy room is scannable without every row repeating a name and a clock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_timeline(
    messages: &VecDeque<Message>,
    styles: &Styles,
    theme: &Theme,
    _height: usize,
    options: RenderOptions<'_>,
    images: Option<&ImageCache>,
    cursor: Option<&str>,
    search_query: &str,
    links: &mut LinkCollection,
) -> (Vec<Line<'static>>, Option<usize>, Vec<ImageSlot>) {
    let mut lines = Vec::new();
    let mut cursor_line = None;
    let mut slots: Vec<ImageSlot> = Vec::new();

    let labels = sender_labels(messages);
    let sender_width = sender_column_width(&labels);
    let body_column = prefix_columns(sender_width);
    let prefix_before_rule = body_column - 2;
    let render_width = if options.width == 0 {
        0
    } else {
        options.width.min(MAX_TIMELINE_COLUMNS)
    };
    let body_width = if render_width == 0 {
        0
    } else {
        render_width.saturating_sub(body_column).max(1)
    };
    let continuation_prefix = vec![
        Span::raw(" ".repeat(prefix_before_rule)),
        Span::styled("│", styles.divider),
        Span::raw(" "),
    ];

    let mut prev_sender: Option<&str> = None;
    let mut prev_timestamp: u64 = 0;
    let mut prev_day: Option<(i32, u32, u32)> = None;

    for message in messages {
        let label = if message.is_own {
            "you".to_string()
        } else {
            labels
                .get(message.sender.as_str())
                .map_or_else(|| short_sender(&message.sender).to_string(), String::clone)
        };

        let selected = cursor == Some(message.event_id.as_str());

        // A separator opens the day and ends the previous sender's run: the
        // first message under it always shows its own header.
        // No separator before the first row: a lone rule at the top of every
        // timeline is noise, and the day it names is the one being read now.
        if options.date_separators
            && let Some(day) = local_date(message.timestamp)
        {
            if let Some(previous) = prev_day
                && previous != day
            {
                if !lines.is_empty() && !lines.last().is_some_and(is_blank_line) {
                    lines.push(Line::from(""));
                }
                lines.push(date_separator(render_width, &date_label(day), styles));
                lines.push(Line::from(""));
                prev_sender = None;
            }
            prev_day = Some(day);
        }

        // A run of messages from one person, close in time, shares one header.
        let grouped = options.group_senders
            && prev_sender == Some(message.sender.as_str())
            && message.timestamp >= prev_timestamp
            && message.timestamp - prev_timestamp <= GROUP_WINDOW;
        prev_sender = Some(message.sender.as_str());
        prev_timestamp = message.timestamp;

        let (clock_span, sender_span) = if grouped {
            (
                Span::styled(" ".repeat(CLOCK_COLUMNS + 1), styles.faint),
                Span::styled(" ".repeat(sender_width + 1), styles.faint),
            )
        } else {
            let clock = clock_label(message.timestamp);
            let sender_field = pad_to(&label, sender_width);
            // Own messages keep the theme's own-message colour; everyone else
            // gets a stable colour from their name, so a busy room reads as a
            // set of people rather than a wall of one grey.
            let sender_style = if message.is_own {
                styles.own
            } else {
                styles.sender(&label)
            };
            (
                Span::styled(format!("{clock} "), styles.faint),
                Span::styled(format!("{sender_field} "), sender_style),
            )
        };
        let header_prefix = vec![
            clock_span.clone(),
            sender_span.clone(),
            Span::styled("│", styles.divider),
            Span::raw(" "),
        ];

        let mut body_lines = if !message.decrypted {
            // Permanent-looking but actionable: a missing key is often recoverable
            // (verify this device / recovery). The row will be replaced in place if
            // the key arrives later.
            let msg = match aura_core::i18n::system_lang() {
                aura_core::i18n::Lang::Fr => "message impossible à déchiffrer (clé manquante) — vérifie cet appareil ou :recovery",
                _ => "message could not be decrypted (missing key) — verify this device or run :recovery",
            };
            vec![Line::from(Span::styled(
                msg,
                styles.faint,
            ))]
        } else if message.mxc_uri.is_some() {
            // An attachment shows its name under the theme's accent rather than
            // as another line of markdown, so a photo reads as a thing to open
            // and not as a message whose body happens to be "[image]".
            let caption = message.attachment_label().unwrap_or_default();
            vec![Line::from(Span::styled(caption, styles.accent))]
        } else if bare_mxc(&message.body) {
            // A lone `mxc://` is an address, not prose: keep it out of the way.
            vec![Line::from(Span::styled(message.body.clone(), styles.faint))]
        } else {
            let normalized = normalize_text(&message.body, options.ascii_icons);
            markdown_to_lines_with_links(
                &normalized,
                theme,
                &links.display(),
                body_width,
                &mut links.urls,
            )
        };
        body_lines = wrap_message_lines(
            body_lines,
            body_width,
            render_width > 0 && options.expanded_quote == Some(message.event_id.as_str()),
            styles,
        );

        let quote = reply_quote(message, messages);
        let has_quote = quote.is_some();
        let starts_group = options.group_senders && !grouped;
        if !lines.is_empty()
            && (starts_group || (!options.group_senders && has_quote))
            && !lines.last().is_some_and(is_blank_line)
        {
            lines.push(Line::from(""));
        }
        let message_line_idx = lines.len();
        if let Some(quote) = quote.as_ref() {
            let author = if quote.author == "you" {
                quote.author.clone()
            } else {
                labels
                    .get(quote.author.as_str())
                    .cloned()
                    .unwrap_or_else(|| short_sender(&quote.author).to_string())
            };
            let glyph_style = styles.reply_glyph(None, options.reply_glyph_colour);
            let prefix = if grouped {
                continuation_prefix.as_slice()
            } else {
                header_prefix.as_slice()
            };
            lines.push(reply_preview_line(
                quote,
                &author,
                glyph_style,
                &options.reply_glyph,
                styles,
                body_width,
                prefix,
            ));
        }

        // A reply's preview owns the header row; its answer starts in the body
        // column below. Grouped replies omit the header just like other rows.
        let body_line_idx = lines.len();
        let header_line_idx = if has_quote && !grouped {
            message_line_idx
        } else {
            body_line_idx
        };
        for (index, md_line) in body_lines.into_iter().enumerate() {
            let mut spans = if index == 0 && !has_quote {
                header_prefix.clone()
            } else {
                continuation_prefix.clone()
            };
            spans.extend(md_line.spans);
            lines.push(Line::from(spans));
        }

        // Selection starts at the first visible row for this message: its
        // header, or a reply's combined header and quote preview.
        if cursor_line.is_none() && selected && lines.len() > message_line_idx {
            cursor_line = Some(message_line_idx);
        }

        // Inline image: the caption row was just drawn; the image takes the
        // blank rows under it. Reserved from the cache's own size, so an image
        // that has not arrived yet simply shows its caption.
        if options.reserve_images
            && let Some(cache) = images
            && let Some(mxc) = message.mxc_uri.as_deref()
            && let Some((cols, rows)) = cache.cell_size(mxc, body_width.max(1) as u16)
        {
            let top = lines.len();
            for _ in 0..rows {
                lines.push(Line::from(""));
            }
            slots.push(ImageSlot {
                line: top,
                mxc_uri: mxc.to_string(),
                cols,
                rows,
                body_column,
            });
        }

        // Reactions on their own line, grouped under the row they annotate.
        if !message.reactions.is_empty() {
            let mut spans = continuation_prefix.clone();
            spans.push(Span::styled("└── [Reactions: ", styles.muted));
            for (index, (key, count)) in
                reaction_summary(&message.reactions).into_iter().enumerate()
            {
                if index > 0 {
                    spans.push(Span::styled(", ", styles.muted));
                }
                spans.push(Span::styled(format!("{key} {count}"), styles.muted));
            }
            spans.push(Span::styled("]", styles.muted));
            lines.push(Line::from(spans));
        }

        // Thread marker rides the header, or the body when the group already
        // showed the sender.
        if message.thread_root.is_some()
            && let Some(header_line) = lines.get_mut(header_line_idx)
        {
            header_line.spans.push(Span::styled(" 🧵", styles.muted));
        }
    }

    // Keep the full line map: cursor_line and scrollback must use the same
    // coordinates, including older rows that may become visible after a move.
    // The query glows wherever it appears -- body, quote, reaction line --
    // because all of them are text the reader sees.
    if !search_query.is_empty() {
        for line in &mut lines {
            highlight_query(line, search_query, styles.search_match);
        }
    }

    (lines, cursor_line, slots)
}

/// Whether a body is nothing but a bare `mxc://` address, worth muting.
pub(crate) fn bare_mxc(body: &str) -> bool {
    let trimmed = body.trim();
    trimmed.starts_with("mxc://") && trimmed.split_whitespace().count() == 1
}

/// The calendar day a timestamp falls on, in the user's local time.
///
/// `None` for the epoch sentinel, which the daemon uses for "no timestamp" and
/// which must not open a "1 Jan 1970" separator. The tuple is `(year, month,
/// day)` in `tm`'s own encoding -- the shape [`date_label`] expects.
pub(crate) fn local_date(timestamp: u64) -> Option<(i32, u32, u32)> {
    if timestamp == 0 {
        return None;
    }
    #[cfg(unix)]
    {
        let seconds = timestamp as libc::time_t;
        let mut parts: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&seconds, &mut parts) }.is_null() {
            return Some((i32::MIN, 0, (timestamp / 86_400) as u32));
        }
        Some((parts.tm_year, parts.tm_mon as u32, parts.tm_mday as u32))
    }
    #[cfg(not(unix))]
    {
        Some((i32::MIN, 0, (timestamp / 86_400) as u32))
    }
}

/// A short label for a day separator, e.g. `4 Oct 2026`.
pub(crate) fn date_label((year, month, day): (i32, u32, u32)) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // The non-unix path cannot reach a real calendar and sends this sentinel.
    if year == i32::MIN {
        return format!("day {day}");
    }
    match MONTHS.get(month as usize) {
        Some(month) => format!("{day} {month} {}", year + 1900),
        None => format!("day {day}"),
    }
}

/// The total width a day separator may occupy, rules included. A full-width
/// rule would run into both pane borders; a short centred one reads as a mark
/// rather than as another panel edge.
pub(crate) const DATE_RULE_WIDTH: usize = 40;

/// A centred `── 4 Oct 2026 ──` rule, kept short of the timeline's borders.
///
/// The whole mark is centred in the pane, not pinned to the left edge: a rule
/// that starts in the clock column reads as another message row, where a mark
/// floating in the middle reads as a break. The padding is plain spaces, so
/// only the rules and the label are painted.
pub(crate) fn date_separator(width: usize, label: &str, styles: &Styles) -> Line<'static> {
    let text = format!(" {label} ");
    let text_width = UnicodeWidthStr::width(text.as_str());
    let total = width.min(DATE_RULE_WIDTH).max(text_width + 2);
    let remaining = total - text_width;
    let left = remaining / 2;
    let right = remaining - left;
    let pad = width.saturating_sub(total) / 2;
    let mut spans = Vec::new();
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled("─".repeat(left), styles.divider));
    spans.push(Span::styled(text, styles.muted));
    spans.push(Span::styled("─".repeat(right), styles.divider));
    Line::from(spans)
}

/// Byte ranges where `query` occurs in `text`, ignoring ASCII case.
///
/// Case folding that changed byte lengths would shift every later offset, so
/// text whose lowercase form differs in length is left unhighlighted rather
/// than highlighted in the wrong place. An empty query would match at every
/// position forever, so it is refused outright.
pub(crate) fn query_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let lowered_text = text.to_lowercase();
    let lowered_query = query.to_lowercase();
    if lowered_text.len() != text.len() || lowered_query.len() != query.len() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(found) = lowered_text[from..].find(&lowered_query) {
        let start = from + found;
        let end = start + lowered_query.len();
        ranges.push((start, end));
        from = end;
    }
    // Length-preserving folding should keep every boundary in place; where it
    // does not, dropping the range beats slicing a character in half.
    ranges.retain(|(start, end)| text.is_char_boundary(*start) && text.is_char_boundary(*end));
    ranges
}

/// Paints every occurrence of the search query inside one rendered line.
///
/// Ranges are found in the line's concatenated text, so a query spanning two
/// adjacent spans still lights up, and each span is then split at the edges
/// of what matched.
pub(crate) fn highlight_query(line: &mut Line, query: &str, style: Style) {
    let plain: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let ranges = query_ranges(&plain, query);
    if ranges.is_empty() {
        return;
    }

    let mut out = Vec::with_capacity(line.spans.len() + ranges.len());
    let mut offset = 0;
    for span in &line.spans {
        let text: &str = span.content.as_ref();
        let span_start = offset;
        let span_end = offset + text.len();
        offset = span_end;
        // `cursor` walks this span in the line's own coordinates.
        let mut cursor = span_start;
        for &(start, end) in &ranges {
            if end <= cursor {
                continue;
            }
            if start >= span_end {
                break;
            }
            if start > cursor {
                out.push(Span::styled(
                    text[cursor - span_start..start - span_start].to_string(),
                    span.style,
                ));
            }
            let from = start.max(cursor);
            let to = end.min(span_end);
            if from < to {
                out.push(Span::styled(
                    text[from - span_start..to - span_start].to_string(),
                    span.style.patch(style),
                ));
            }
            cursor = to;
        }
        if cursor < span_end {
            out.push(Span::styled(
                text[cursor - span_start..].to_string(),
                span.style,
            ));
        }
    }
    line.spans = out;
}

#[cfg(test)]
mod tests {
    use super::{PREFIX_COLUMNS, SKELETON_LENGTHS, skeleton_lines};
    use crate::keymap::Action;
    use crate::ui::test_util::{app_with, buffer_text, reply_row, room, row};
    use crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;
    use ratatui::text::Line;
    use std::time::Duration;

    const FRAME: Duration = Duration::from_millis(66);
    const TEXT_WIDTH: usize = 84;

    fn highlighted_timeline_row(terminal: &Terminal<TestBackend>, app: &crate::ui::App) -> (u16, String) {
        let buffer = terminal.backend().buffer();
        let selection_bg = app.styles.selection_focused.bg.unwrap();
        let timeline_start = app.sidebar_divider.unwrap_or(0).saturating_add(1);
        (0..buffer.area.height)
            .find(|&row| {
                (timeline_start..buffer.area.width)
                    .any(|column| buffer[(column, row)].bg == selection_bg)
            })
            .map(|row| {
                (
                    row,
                    (0..buffer.area.width)
                        .map(|column| buffer[(column, row)].symbol())
                        .collect(),
                )
            })
            .expect("the selected message row is highlighted in the timeline")
    }

    /// Expands a row into one (glyph, colour) per column, the shape the
    /// assertions below compare cell by cell.
    fn cells(line: &Line<'_>) -> Vec<(String, Option<Color>)> {
        line.spans
            .iter()
            .flat_map(|span| {
                let colour = span.style.fg;
                span.content
                    .chars()
                    .map(move |glyph| (glyph.to_string(), colour))
            })
            .collect()
    }

    /// The columns a bar covers on `row`, so a test can tell the bars from the
    /// margin they are indented by.
    fn bar_columns(row: usize) -> std::ops::Range<usize> {
        let body_cells = TEXT_WIDTH - PREFIX_COLUMNS;
        let fraction = SKELETON_LENGTHS[row % SKELETON_LENGTHS.len()];
        let length = ((body_cells as f32 * fraction).round() as usize).clamp(1, body_cells);
        PREFIX_COLUMNS..PREFIX_COLUMNS + length
    }

    fn skeleton(moving: bool, at: Duration) -> Vec<Line<'static>> {
        let mut app = app_with(Vec::new());
        app.spinner_unicode = true;
        app.truecolor = true;
        app.animations = moving;
        skeleton_lines(&app, at, 8, TEXT_WIDTH)
    }

    #[test]
    fn unjoined_space_timeline_shows_join_confirmation_key() {
        let mut space = room("!s", "Grand salon", 0, 0);
        space.is_space = true;
        space.unjoined = true;
        let mut app = app_with(vec![space]);
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();

        terminal
            .draw(|frame| {
                let area = frame.area();
                super::draw_timeline(frame, &mut app, area);
            })
            .unwrap();

        assert!(
            terminal.backend().to_string().contains("U : rejoindre"),
            "an unjoined space has an explicit join affordance"
        );
    }

    #[test]
    fn cursor_message_stays_visible_in_a_long_mixed_timeline() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..24 {
            let event_id = format!("$m{index:02}");
            let timestamp = 1_704_067_200_u64 + (index as u64 / 4) * 86_400 + index as u64;
            let marker = match index {
                0 => 'Q',
                1 => 'X',
                2 => 'Z',
                _ => 'Y',
            };
            let body = format!(
                "{marker} message très long qui dépasse la largeur de cette petite fenêtre \
                 et doit continuer sur plusieurs lignes pour vérifier le positionnement du curseur\n\
                 > citation avec un passage lui aussi assez long pour être replié ou développé\n\
                 > deuxième ligne de la citation"
            );
            let mut message = if index % 4 == 3 {
                reply_row(
                    &event_id,
                    timestamp,
                    &body,
                    &format!("$m{:02}", index - 1),
                )
            } else {
                row(&event_id, timestamp, &body)
            };
            message.sender = if index / 2 % 2 == 0 {
                "@ana:matrix.org".to_string()
            } else {
                "@bob:matrix.org".to_string()
            };
            if index == 2 {
                message.thread_root = Some("$m00".to_string());
            }
            app.push_message(message, "!a");
        }
        app.select_room("!a");
        app.expanded_quote = Some("$m02".to_string());
        app.move_cursor_to(2);

        let mut terminal = Terminal::new(TestBackend::new(48, 10)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();

        assert!(
            highlighted_timeline_row(&terminal, &app).1.contains('Z'),
            "the selected message row must be visible and highlighted:\n{}",
            buffer_text(&terminal)
        );

        app.act(Action::Up);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            highlighted_timeline_row(&terminal, &app).1.contains('X'),
            "after k, the newly selected message row stays visible and highlighted:\n{}",
            buffer_text(&terminal)
        );

        app.sidebar_divider = Some(0);
        crate::handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 40,
                row: 5,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        );
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            highlighted_timeline_row(&terminal, &app).1.contains('Q'),
            "the mouse wheel keeps the newly selected message visible and highlighted:\n{}",
            buffer_text(&terminal)
        );
    }

    #[test]
    fn starting_older_history_keeps_the_cursor_visible_when_the_spinner_appears() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..24 {
            let marker = if index == 0 { 'Q' } else { 'M' };
            app.push_message(
                row(
                    &format!("$m{index:02}"),
                    1_704_067_200 + index * 86_400,
                    &format!("{marker} message assez long pour dépasser la petite fenêtre"),
                ),
                "!a",
            );
        }
        app.select_room("!a");
        app.move_cursor_to_first();

        let mut terminal = Terminal::new(TestBackend::new(48, 10)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(highlighted_timeline_row(&terminal, &app).1.contains('Q'));

        app.wants_older = true;
        assert_eq!(app.take_older_request().as_deref(), Some("!a"));
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(buffer_text(&terminal).contains("chargement"));
        let loading_cursor = highlighted_timeline_row(&terminal, &app);
        assert!(
            loading_cursor.1.contains('Q'),
            "the spinner must not push the selected message offscreen:\n{}",
            buffer_text(&terminal)
        );

        app.merge_history_page("!a", vec![row("$older", 1_700_000_000, "older")], true);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let arrived_cursor = highlighted_timeline_row(&terminal, &app);
        assert!(arrived_cursor.1.contains('Q'));
        assert_eq!(
            arrived_cursor.0, loading_cursor.0,
            "the cursor must stay on the same screen row when the page arrives"
        );
    }

    #[test]
    fn the_bars_shimmer_when_animating() {
        // Two frames a beat apart, so the band has moved: a moving skeleton is
        // the whole point of replacing the old whole-pane pulse.
        let first = skeleton(true, Duration::ZERO);
        let second = skeleton(true, FRAME * 4);
        let moved = first.iter().zip(&second).any(|(before, after)| {
            let before = cells(before);
            let after = cells(after);
            before
                .iter()
                .zip(&after)
                .any(|((_, a), (_, b))| a != b && a.is_some())
        });
        assert!(
            moved,
            "the skeleton drew the same two frames while animating"
        );
    }

    #[test]
    fn with_animations_off_the_skeleton_is_fixed() {
        let first = cells(&skeleton(false, Duration::ZERO)[0]);
        let later = cells(&skeleton(false, Duration::from_millis(700))[0]);
        assert_eq!(first, later, "off means no motion at all");
    }

    #[test]
    fn a_terminal_without_truecolor_draws_a_fixed_skeleton() {
        // The shimmer interpolates theme shades, which needs 24-bit colour; a
        // terminal that cannot show it gets still bars rather than a smear.
        let mut app = app_with(Vec::new());
        app.spinner_unicode = true;
        app.animations = true;
        app.truecolor = false;
        let first = skeleton_lines(&app, Duration::ZERO, 8, TEXT_WIDTH);
        let later = skeleton_lines(&app, FRAME * 4, 8, TEXT_WIDTH);
        let first: Vec<_> = first.iter().map(cells).collect();
        let later: Vec<_> = later.iter().map(cells).collect();
        assert_eq!(first, later, "no truecolor must not animate");
    }

    #[test]
    fn the_margin_beside_a_bar_never_moves() {
        // Only the bar cells change colour. The clock-and-sender indent keeps the
        // same style every frame, so the shimmer never bleeds into the layout
        // around it.
        let first = skeleton(true, Duration::ZERO);
        let second = skeleton(true, FRAME * 4);
        for (row, (before, after)) in first.iter().zip(&second).enumerate() {
            let before = cells(before);
            let after = cells(after);
            let bar = bar_columns(row);
            for column in 0..before.len().min(bar.start) {
                assert_eq!(
                    before[column], after[column],
                    "row {row} column {column} outside the bar changed"
                );
            }
        }
    }

    #[test]
    fn every_ghost_row_keeps_the_message_divider_and_starts_at_the_body() {
        let lines = skeleton(true, Duration::ZERO);
        assert_eq!(lines.len(), 8, "the pane's rows are all drawn");
        for line in &lines {
            let cells = cells(line);
            assert!(cells.len() > PREFIX_COLUMNS, "a row carries a bar");
            for cell in &cells[..PREFIX_COLUMNS - 2] {
                assert_eq!(cell.0, " ", "the margin is blank");
                assert_eq!(cell.1, None, "and unstyled");
            }
            assert_eq!(cells[PREFIX_COLUMNS - 2].0, "│", "the divider continues");
            assert_eq!(cells[PREFIX_COLUMNS - 1].0, " ", "the body has a gutter");
            assert_eq!(cells[PREFIX_COLUMNS].0, "█", "the bar starts at the body");
            let divider = line
                .spans
                .iter()
                .find(|span| span.content.as_ref() == "│")
                .expect("one divider per row");
            assert!(divider.style.fg.is_some(), "the divider has a quiet color");
            assert_eq!(divider.style.bg, None, "the divider has no background");
        }
    }
}
