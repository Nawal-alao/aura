//! Fixtures for the UI tests.
//!
//! Every module's tests build an `App` and shove rows into it; writing
//! `App::new` and a `RoomSummary` by hand in each one is thirty lines of
//! boilerplate that hides the assertion. These are the shared ones.

use crate::ui::App;
use crate::ui::{Edit, Message, Reaction};
use aura_core::{RoomCounts, RoomKind, RoomSummary, Status};
use aura_theme::Theme;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

pub(crate) fn room(id: &str, name: &str, unread: u64, mentions: u64) -> RoomSummary {
    RoomSummary {
        room_id: id.into(),
        name: name.into(),
        kind: RoomKind::Direct,
        counts: RoomCounts {
            unread,
            mentions,
            pending_echo: 0,
        },
        last_activity: 0,
        notification_count: 0,
        preview: String::new(),
        is_space: false,
        depth: 0,
        ..Default::default()
    }
}

pub(crate) fn app_with(rooms: Vec<RoomSummary>) -> App {
    app_with_theme(Theme::default(), rooms)
}

/// Like [`app_with`] but with a chosen theme, for the tests that render the
/// chrome on a palette they build themselves.
pub(crate) fn app_with_theme(theme: Theme, rooms: Vec<RoomSummary>) -> App {
    App::new(
        theme,
        Status {
            connected: true,
            rooms,
            ..Status::default()
        },
    )
}

/// Flattens a `TestBackend` into text so assertions can look for a message.
pub(crate) fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|row| {
            (0..buffer.area.width)
                .map(|column| buffer[(column, row)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<String>>()
        .join("\n")
}

pub(crate) fn message(sender: &str, body: &str, decrypted: bool) -> Message {
    Message {
        event_id: format!("$e-{sender}-{body}"),
        sender: sender.into(),
        body: body.into(),
        timestamp: 1,
        decrypted,
        is_own: sender == "@me:matrix.org",
        thread_root: None,
        mxc_uri: None,
        file_name: None,
        reply: None,
        reactions: Vec::new(),
    }
}

/// A row with an explicit id and timestamp, for merge tests.
pub(crate) fn row(event_id: &str, timestamp: u64, body: &str) -> Message {
    Message {
        event_id: event_id.into(),
        sender: "@ana:matrix.org".into(),
        body: body.into(),
        timestamp,
        decrypted: true,
        is_own: false,
        thread_root: None,
        mxc_uri: None,
        file_name: None,
        reply: None,
        reactions: Vec::new(),
    }
}

/// A row that answers `in_reply_to`, the way this client's own replies
/// arrive: relation without fallback text.
pub(crate) fn reply_row(event_id: &str, timestamp: u64, body: &str, in_reply_to: &str) -> Message {
    let mut message = row(event_id, timestamp, body);
    message.reply = Some(aura_core::ReplyQuote {
        in_reply_to: in_reply_to.into(),
        author: None,
        body: None,
    });
    message
}

pub(crate) fn daemon_message(room_id: &str, sender: &str, body: &str) -> aura_core::Event {
    aura_core::Event::Message {
        room_id: room_id.into(),
        event_id: "$e".into(),
        sender: sender.into(),
        body: body.into(),
        decrypted: true,
        timestamp: 1,
        is_own: sender == "@me:matrix.org",
        mxc_uri: None,
        image_width: None,
        image_height: None,
        file_size: None,
        file_name: None,
        thread_root: None,
        reply: None,
    }
}

pub(crate) fn reaction(event_id: &str, sender: &str, key: &str, is_own: bool) -> Reaction {
    Reaction {
        event_id: event_id.into(),
        sender: sender.into(),
        key: key.into(),
        is_own,
    }
}

pub(crate) fn edit(event_id: &str, body: &str) -> Edit {
    Edit {
        event_id: event_id.into(),
        sender: "@ana:matrix.org".into(),
        body: body.into(),
        decrypted: true,
    }
}

/// Flatten one rendered line back to text, for assertions on layout.
pub(crate) fn line_text(line: &ratatui::text::Line) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The foreground colour of the first cell where `needle` sits, searching the
/// whole screen.
///
/// Colour assertions need a cell rather than a `Line`: the flattened text
/// [`buffer_text`] produces has thrown the style away.
pub(crate) fn fg_of(
    terminal: &Terminal<TestBackend>,
    needle: &str,
) -> Option<ratatui::style::Color> {
    let buffer = terminal.backend().buffer();
    let wanted: Vec<char> = needle.chars().collect();
    (0..buffer.area.height).find_map(|row| {
        (0..buffer.area.width).find_map(|column| {
            let matches = wanted.iter().enumerate().all(|(offset, wanted)| {
                buffer[(column.saturating_add(offset as u16), row)]
                    .symbol()
                    .starts_with(*wanted)
            });
            matches.then(|| buffer[(column, row)].fg)
        })
    })
}

/// The foreground colour of a single cell, as a `Style` field (always set by
/// the time it reaches the buffer).
pub(crate) fn fg_at(
    terminal: &Terminal<TestBackend>,
    column: u16,
    row: u16,
) -> Option<ratatui::style::Color> {
    Some(terminal.backend().buffer()[(column, row)].fg)
}

/// The background colour of a single cell.
pub(crate) fn bg_at(
    terminal: &Terminal<TestBackend>,
    column: u16,
    row: u16,
) -> Option<ratatui::style::Color> {
    Some(terminal.backend().buffer()[(column, row)].bg)
}
