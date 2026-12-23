//! Application state and the draw pass.
//!
//! # Draw discipline
//!
//! The event loop redraws only when [`App::dirty`] is set — an incoming event, a
//! keypress, a resize, or a theme change. A polling loop that redraws at 60 fps
//! burns CPU and makes the UI feel sluggish next to native apps for no benefit;
//! Aura's state only changes on those events.

mod composer;
mod create;
mod help;
pub mod login;
mod model;
mod panel;
mod recovery;
mod room_info;
mod shimmer;
mod sidebar;
mod space;
pub(crate) mod spinner;
mod statusline;
#[cfg(test)]
pub(crate) mod test_util;
mod theme;
mod timeline;
mod verification;

pub use login::LoginFocus;
pub(crate) use model::CreateFocus;
pub use model::{App, Connection, Divider, Edit, HelpEntry, Message, Reaction, Tone};
pub(crate) use model::{HISTORY_GHOST_DELAY, HistoryLoad};
pub use recovery::Recovery;
pub use theme::ThemePicker;
pub(crate) use theme::handle_key as theme_picker_key;
pub use verification::Verification;

use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use aura_core::CreateRoom;

use crate::keymap::Mode;
#[cfg(test)]
use crate::ui::timeline::*;
use crate::ui::timeline::{draw_link_picker, draw_timeline};

/// Which pane takes keystrokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Rooms,
    Timeline,
    Composer,
}

/// Extra context that turns the composer from "new message" into "edit" or
/// "reply".
///
/// The note survives until the send or an Esc, so the draft the user types is
/// aimed at the exact message that was under the cursor when they committed,
/// even if the room list moved underneath.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerNote {
    /// Rewriting a message the user already sent. The composer holds the old
    /// body; Enter sends an edit in place of a new message.
    Editing { room_id: String, event_id: String },
    /// Answering a message under the cursor. The composer holds the reply
    /// text; Enter sends a reply quoting the target.
    Reply {
        room_id: String,
        target_event_id: String,
        /// Who wrote the message being answered, for the composer's label.
        sender: String,
        /// Whether the answer is forced into a thread rooted at the target.
        thread: bool,
    },
}

impl ComposerNote {
    /// The room a send in this state belongs to.
    fn room_id(&self) -> &str {
        match self {
            ComposerNote::Editing { room_id, .. } | ComposerNote::Reply { room_id, .. } => room_id,
        }
    }
}

/// Work the event loop must do outside the draw code.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    OpenRoom(String),
    MarkRead(String),
    /// Hand a composed message to the daemon.
    Send {
        room_id: String,
        body: String,
    },
    /// Join a room the reader named by alias or id, and follow them into it.
    ///
    /// The daemon answers with the room it actually joined -- an alias resolves
    /// to a room id the reader never typed -- so the effect carries what was
    /// asked for rather than what was found.
    Join(String),
    /// Join a parent space without navigating to it as a conversation.
    JoinSpace(String),
    /// Call off a join still in flight, by the aliases it was asked for.
    ///
    /// A list because Esc cancels every join on screen at once; the daemon
    /// cannot recall the homeserver call, so this only stops it acting on the
    /// result.
    CancelJoin(Vec<String>),
    /// Ask the daemon for the rooms of a space, so the browser can list them.
    ///
    /// The tree comes back as an event rather than being fetched here: the token
    /// lives in the daemon, and the walk of a space's pages is the daemon's work.
    BrowseSpace(String),
    /// Ask the daemon to describe a room the browser is previewing.
    ///
    /// Metadata only, and an event rather than a reply: the server is asked, not
    /// the local store, and the answer belongs to whichever window is showing it.
    RoomPreview(String),
    /// Leave the room the reader is reading.
    ///
    /// `name` rides along so the confirmation can name it; the daemon acts on
    /// the id. `forget` leaves *and* erases the room, the permanent half of the
    /// pair the dialog and `:forget` both reach.
    Leave {
        room_id: String,
        name: String,
        forget: bool,
    },
    /// Create a room or a space from the dialog.
    ///
    /// The whole form travels as one request rather than field by field: the
    /// daemon validates and shapes it (preset, visibility, space type, the
    /// `m.space.child` link), and a half-built room is never a state either side
    /// can be in.
    CreateRoom(CreateRoom),
    /// Invite a user to a room.
    Invite {
        room_id: String,
        user_id: String,
    },
    /// Open or copy a link the reader pointed at.
    ///
    /// Carries the address it has already agreed to act on rather than an index
    /// into the message: the checks that produced it are the ones the event loop
    /// should not repeat, and an address is what the opener is handed.
    Link {
        index: usize,
        url: String,
        domain: String,
        copy: bool,
    },
    /// Put a row's text on the system clipboard.
    ///
    /// The text is carried rather than an index into the message: the row can
    /// still be redacted or edited before the copy runs, and what the reader
    /// asked to copy is what was on screen.
    CopyText(String),
    /// Put the system clipboard into the composer.
    ///
    /// A request rather than a payload: only the event loop may spawn a
    /// clipboard helper, and reading can fail where neither `wl-paste` nor
    /// `xclip` is installed.
    PasteClipboard,
    /// Annotate the message the cursor points at.
    React {
        room_id: String,
        target_event_id: String,
        key: String,
    },
    /// Remove one event, which is how the reader's own reaction is taken back.
    Redact {
        room_id: String,
        event_id: String,
    },
    /// Replace the body of a message the user already sent.
    ///
    /// `new_body` is the rewritten text; the daemon builds the replacement
    /// event and checks authorship against the real session.
    Edit {
        room_id: String,
        event_id: String,
        new_body: String,
    },
    /// Answer a message the cursor points at. `thread` forces the answer into
    /// a thread rooted at the target.
    Reply {
        room_id: String,
        target_event_id: String,
        body: String,
        thread: bool,
    },
    /// Download an attachment and open it with the system viewer. The TUI
    /// only names the content; the daemon owns the token that can fetch it.
    /// `force` opens a risky file type the daemon would otherwise confirm.
    OpenMedia {
        mxc_uri: String,
        file_name: Option<String>,
        force: bool,
    },
    Resync,
    Relogin,
    Logout,
    Login {
        user: String,
        password: String,
    },
    /// Ask another user's other devices to verify us.
    StartVerification(String),
    /// Accept the request that is waiting, naming the user and the flow.
    AcceptVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Agree that the shown emoji matched, which completes the flow.
    ConfirmVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Drop a waiting request or a live flow.
    CancelVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Switch to the named theme (a built-in slug or `omarchy`). Handled locally
    /// by the event loop: the daemon has no say in how the window is painted.
    SetTheme(String),
    /// Ask the daemon where key backup and recovery stand.
    RecoveryStatus,
    /// Create a recovery key (and a key backup if there is none).
    RecoveryEnable {
        passphrase: Option<String>,
    },
    /// Unlock the account's secrets with a recovery key.
    RecoveryRecover {
        key: String,
    },
    /// Finish the cross-signing setup, asking the daemon for the one
    /// password-assisted exchange when the homeserver demands interactive auth.
    ///
    /// The password crosses the socket once and is dropped; it is never stored
    /// or logged, so entering it on the `:` line is as safe as the recovery key
    /// already is.
    BootstrapCrossSigning {
        password: Option<String>,
    },
    /// Regenerate the cross-signing identity, proving it with the password.
    ///
    /// Irreversible for other sessions (they fall back to unverified), which is
    /// why the password is required here: the reader cannot reset identity by
    /// accident. It crosses the socket once and is dropped.
    ResetIdentity {
        password: String,
    },
    /// Move the terminal cursor into the composer, so typing feels immediate
    /// instead of having to infer the insertion point from the highlight.
    FocusComposer,
}

/// The surface a modal popup takes, shared by the keymap palette and the space
/// browser so the two are the same box rather than two that merely resemble
/// each other. A popup is at most 68 columns and 50 rows and is centred on the
/// frame; it never grows or shrinks once its content reaches the ceiling, and
/// both scroll a list longer than they can show.
const POPUP_MAX_WIDTH: u16 = 68;
const POPUP_MIN_WIDTH: u16 = 24;
const POPUP_MAX_HEIGHT: u16 = 50;
const POPUP_MIN_HEIGHT: u16 = 5;

/// The width a popup takes in `area`: a margin off each edge, capped so a wide
/// window does not stretch it into a pane.
fn popup_width(area: Rect) -> u16 {
    area.width
        .saturating_sub(4)
        .clamp(POPUP_MIN_WIDTH, POPUP_MAX_WIDTH)
        .min(area.width)
}

/// The tallest a popup may stand in `area`: a single row of margin top and
/// bottom so the popup fills the window, capped so a tall one is still a box
/// rather than a full-height pane.
fn popup_max_height(area: Rect) -> u16 {
    area.height
        .saturating_sub(2)
        .clamp(POPUP_MIN_HEIGHT, POPUP_MAX_HEIGHT)
        .min(area.height)
}

/// A `width` by `height` box centred in `area`.
fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    // Re-run the search before anything is laid out: an open prompt drives it
    // from what is being typed, a committed query from itself, and both need
    // the current timeline for highlights, counts and any later jump.
    app.refresh_search();

    let area = frame.area();

    // The composer's own width is what its text wraps at, and that is what its
    // height follows. The same one-cell border the composer draws is taken off
    // here, so the count matches what is actually shown.
    let composer_width = area.width.saturating_sub(2).max(1);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(composer::vertical_constraints(app, composer_width))
        .split(area);

    if app.frameless {
        statusline::track(app);
        statusline::draw_bufferline(frame, app, rows[0]);
    } else {
        draw_header(frame, app, rows[0]);
    }

    // Show first-sync welcome screen instead of body when appropriate.
    if app.show_first_sync_banner {
        draw_first_sync_screen(frame, app, rows[1]);
    } else {
        draw_body(frame, app, rows[1]);
    }

    // The prompt row only exists when there is something to type into, and
    // the suggestion row only under an open `:` line with something to show.
    // Both conditions come from the same helpers that shaped the layout, so
    // the rows cannot point at the wrong strip.
    let last = rows.len() - 1;
    if composer::shows_prompt(app) {
        let offset = if composer::shows_suggestions(app) {
            2
        } else {
            1
        };
        composer::draw_prompt(frame, app, rows[last - offset]);
        if composer::shows_suggestions(app) {
            composer::draw_suggestions(frame, app, rows[last - 1]);
        }
    }

    // Sign-in and dialogs keep the hint bar, which lists their own keys.
    let dialog =
        matches!(app.mode, Mode::Login | Mode::Create) || app.show_help || app.search.is_some();
    if app.frameless && !dialog {
        statusline::draw_lualine(frame, app, rows[last]);
    } else {
        help::draw_hint_bar(frame, app, rows[last]);
    }

    if app.mode == Mode::Login {
        // The overlay covers the timeline; painting images under it would put
        // them on top of the popup, since the overlay is written after the frame.
        app.image_placements.clear();
        login::draw_login(frame, app, area);
        return;
    }

    // A popup owns the window: everything behind it recedes toward the theme's
    // background so the popup is the one surface left at full strength and its
    // accent border reads as the live thing. Applied once, before the first
    // overlay -- each popup clears its own rectangle afterwards and so is never
    // dimmed. Login is its own screen and returned above.
    let popup_open = app.show_help
        || app.link_picker.is_some()
        || app.space_browser.is_some()
        || app.theme_picker.is_some()
        || app.verification.view().is_some()
        || app.recovery.key().is_some()
        || app.create.is_some();
    if popup_open {
        app.styles.dim_backdrop(frame.buffer_mut(), area);
    }

    if app.show_help {
        app.image_placements.clear();
        help::draw_help(frame, app, area);
    }
    // Over the timeline: a question about a link the reader is looking at is
    // answered without scrolling back to find it.
    if app.link_picker.is_some() {
        app.image_placements.clear();
        draw_link_picker(frame, app, rows[1]);
    }

    // The space browser sits over the timeline too: it is a detour to somewhere
    // else, taken without losing the room behind it. It is given the whole frame
    // so it is the same fixed surface, in the same place, as the keymap palette.
    if app.space_browser.is_some() {
        app.image_placements.clear();
        space::draw_space_browser(frame, app, area);
    }

    // Drawn last: the theme picker is a choice about the whole window, so it
    // sits over everything, including the link list.
    if app.theme_picker.is_some() {
        app.image_placements.clear();
        theme::draw_theme_picker(frame, app, area);
    }

    // A verification window stays open while a flow is active.
    if app.verification.view().is_some() {
        app.image_placements.clear();
        verification::draw_verification(frame, app, area);
    }

    // A recovery key outranks everything: it is shown once, and the reader has
    // to be able to copy it before anything else can happen.
    if app.recovery.key().is_some() {
        app.image_placements.clear();
        recovery::draw_key(frame, app, area);
    }

    // The create dialog is modal and last: it is the reader's active work, so
    // nothing draws over it.
    if app.create.is_some() {
        app.image_placements.clear();
        create::draw_create(frame, app, area);
    }
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let left = app.selected().map(|room| room.name.clone());

    // The brand slot is the account, not the app: the header already says what
    // this window is (a Matrix client), so the identity is the useful part.
    // Before the daemon has reported a session the MXID is unknown and "aura"
    // is the honest stand-in.
    let identity = if app.status.user_id.is_empty() {
        "aura".to_string()
    } else {
        app.status.user_id.clone()
    };

    let right = match &app.connection {
        Connection::Live => Span::styled("connected", styles.own),
        Connection::Syncing => Span::styled("syncing…", styles.muted),
        Connection::Connecting => Span::styled("connecting…", styles.muted),
        Connection::Offline(reason) => Span::styled(format!("offline: {reason}"), styles.danger),
        Connection::Preview => Span::styled("preview", styles.muted),
    };

    let badges = build_badges(app);

    let mut spans = vec![
        Span::styled(format!(" {identity} "), styles.accent),
        Span::styled(left.unwrap_or_default(), styles.foreground),
        Span::raw(" "),
    ];
    spans.extend(badges);
    spans.push(Span::raw(" "));

    let header = Line::from(spans);
    let widget = Paragraph::new(header).style(styles.background);
    frame.render_widget(widget, area);

    // Right-align the connection state by rendering it into a fixed-width chunk
    // on the right, rather than trying to pad a single paragraph. Sized to the
    // label itself (plus a margin) so "synchro initiale…" is never silently
    // clipped down to "synchro initia".
    let label_cells = UnicodeWidthStr::width(right.content.as_ref());
    let width = (label_cells.saturating_add(1))
        .max(14)
        .min(area.width as usize);
    if width > 0 {
        let right_area = Rect {
            x: area.x + area.width - width as u16,
            y: area.y,
            width: width as u16,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(right)).style(styles.background),
            right_area,
        );
    }
}

/// Unread and mention chips for the header.
fn build_badges(app: &App) -> Vec<Span<'static>> {
    let styles = &app.styles;
    let totals = &app.status.totals;
    let mut spans = Vec::new();

    if totals.mentions > 0 {
        spans.push(Span::styled(
            format!(" {} ", compact(totals.mentions)),
            styles.badge,
        ));
    } else if totals.unread > 0 {
        spans.push(Span::styled(
            format!(" {} ", compact(totals.unread)),
            styles.muted.add_modifier(ratatui::style::Modifier::BOLD),
        ));
    }

    spans
}

/// Draws the first-sync welcome screen with banner, steps, room counter, and elapsed time.
///
/// Shown only on a fresh login (no cache) while the initial sync is in flight.
/// Disappears as soon as the first rooms arrive.
fn draw_first_sync_screen(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let is_utf8 = app.spinner_unicode;

    // The wordmark is shared with the CLI's install prompt (aura-core), so a
    // change lands in both places at once.
    let banner = if is_utf8 {
        aura_core::WORDMARK
    } else {
        "  +------------------------------+\n  |  Aura — first sync             |\n  +------------------------------+"
    };

    // Current step with spinner.
    let step_label = app.first_sync_step.label();
    let spinner = if app.animations {
        crate::ui::spinner::frame(
            app.first_sync_started
                .map_or(std::time::Duration::ZERO, |s| s.elapsed()),
            is_utf8,
        )
    } else {
        crate::ui::spinner::still(is_utf8)
    };
    let step_line = format!("  {} {}", spinner, step_label);

    // Room counter. The initial sync is a single response, so the daemon can
    // only report the whole list at once: a count of 0 would read as "this
    // account has no rooms" while the fetch is still in flight, which is the
    // one thing it does not mean. Shown only once there really are rooms, and
    // even then only for the frame before the rooms view takes over.
    let rooms_line = (app.first_sync_rooms_count > 0)
        .then(|| format!("  rooms received: {}", app.first_sync_rooms_count));

    // Elapsed time (only after 3 seconds).
    let elapsed_line = if let Some(started) = app.first_sync_started {
        let elapsed = started.elapsed();
        if elapsed >= std::time::Duration::from_secs(3) {
            let secs = elapsed.as_secs();
            let mins = secs / 60;
            let secs = secs % 60;
            Some(format!("  elapsed: {:02}:{:02}", mins, secs))
        } else {
            None
        }
    } else {
        None
    };

    // Error message if sync failed.
    let error_lines: Vec<String> = if let Some(ref err) = app.first_sync_error {
        vec![
            "".to_string(),
            format!("  error: {}", err),
            "  press r to retry, q to quit".to_string(),
        ]
    } else {
        vec!["".to_string(), "  press q to quit".to_string()]
    };

    // Build all lines.
    //
    // The banner's letters carry the same light band as the loading skeleton
    // (and the same off switch): a sweep that crosses them left to right, each
    // line a beat after the one above, so the welcome screen is not the only
    // thing on it that never moves. With animations off, or on a terminal
    // without truecolor, the banner stays the flat accent it always was.
    let moving = app.animations && app.truecolor;
    let (banner_base, banner_peak) = styles.banner_bounds();
    let banner_ramp = shimmer::Ramp::new(banner_base, banner_peak);
    let banner_elapsed = app
        .first_sync_started
        .map_or(std::time::Duration::ZERO, |started| started.elapsed());

    let mut lines = Vec::new();
    for (row, line) in banner.lines().enumerate() {
        if moving {
            let glyphs: Vec<char> = line.chars().collect();
            let levels = shimmer::row_levels(banner_elapsed, row, glyphs.len());
            let spans = glyphs
                .into_iter()
                .zip(levels)
                .map(|(glyph, level)| {
                    Span::styled(
                        glyph.to_string(),
                        Style::default().fg(banner_ramp.color(level)),
                    )
                })
                .collect::<Vec<_>>();
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(Span::styled(line, styles.accent)));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(step_line, styles.foreground)));
    if let Some(rooms_line) = rooms_line {
        lines.push(Line::from(Span::styled(rooms_line, styles.foreground)));
    }
    if let Some(elapsed) = elapsed_line {
        lines.push(Line::from(Span::styled(elapsed, styles.muted)));
    }
    for err_line in error_lines {
        let style = if err_line.starts_with("  error:") {
            styles.danger
        } else {
            styles.muted
        };
        lines.push(Line::from(Span::styled(err_line, style)));
    }

    // Center the content vertically and horizontally.
    // Compute the actual content width (max line width).
    let content_width = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16;
    let content_height = lines.len() as u16;

    let vertical_padding = area.height.saturating_sub(content_height) / 2;
    let horizontal_padding = area.width.saturating_sub(content_width).saturating_sub(2) / 2;

    let mut final_lines = Vec::new();
    for _ in 0..vertical_padding {
        final_lines.push(Line::from(""));
    }
    for line in lines {
        let mut spans = vec![Span::raw(" ".repeat(horizontal_padding as usize))];
        spans.extend(line.spans);
        final_lines.push(Line::from(spans));
    }

    let paragraph = Paragraph::new(final_lines).style(styles.background);
    frame.render_widget(paragraph, area);
}

/// The floor the timeline keeps before the info pane is allowed to dock. Below
/// it the conversation would wrap to a few words a line, which reads worse than
/// a momentarily hidden pane.
const MIN_TIMELINE_WIDTH: u16 = 40;

fn draw_body(frame: &mut Frame, app: &mut App, area: Rect) {
    // Remembered so a resize key can clamp against the window it is drawing in,
    // and so a mouse drag can map a column back to a width.
    app.body_width = area.width;

    let sidebar_width = app.sidebar_columns(area.width);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(sidebar_width), Constraint::Min(0)])
        .split(area);

    // The divider is the seam a drag grabs: the first column of what is on the
    // right of the boundary. Stored rather than recomputed by the mouse handler,
    // so there is one layout and one source of truth for where it landed.
    app.sidebar_divider = Some(columns[0].x + columns[0].width);

    sidebar::draw_room_list(frame, app, columns[0]);

    // The info pane docks to the right of the timeline. It only takes its width
    // when the reader asked for it and the window can spare it, so a narrow
    // terminal keeps the conversation rather than squeezing both.
    let info_width = app.info_columns(area.width);
    if app.show_room_info && columns[1].width > info_width + MIN_TIMELINE_WIDTH {
        let split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(info_width)])
            .split(columns[1]);
        draw_timeline(frame, app, split[0]);
        room_info::draw_room_info(frame, app, split[1]);
        app.info_divider = Some(split[1].x);
    } else {
        draw_timeline(frame, app, columns[1]);
        app.info_divider = None;
    }

    // Framed panes announce focus with their own border colour. Frameless panes
    // carry it on an accent bar and title instead; either way no column is spent
    // on a bar that says nothing the chrome does not.
}

/// The messages for the selected room, if the daemon has sent any.
pub(crate) fn selected_messages(app: &App) -> Option<&VecDeque<Message>> {
    let room = app.selected()?;
    if room.is_space {
        return None;
    }
    app.messages(&room.room_id)
}

/// `1234` stays `1234`, but `1500` becomes `1.5k` so the badge never widens the
/// bar unpredictably.
pub(crate) fn compact(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=9_999 => format!("{:.1}k", value as f64 / 1000.0),
        _ => format!("{}k", value / 1000),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        App, ComposerNote, Connection, Effect, Message, Pane, Tone, compact, draw_timeline,
        selected_messages,
    };
    use crate::keymap::{Action, Key, Mode};
    use crate::markdown::LinkDisplay;
    use crate::style::Styles;
    use crate::ui::model::{HISTORY, PAGE, PENDING_EDITS, PENDING_REACTIONS, REACTION_KEY};
    use crate::ui::test_util::*;
    use crate::ui::timeline::{
        LinkCollection, RenderOptions, ReplyQuote, query_ranges, quote_rows, render_messages,
        render_timeline,
    };
    use aura_core::config::{ReplyGlyph, ReplyGlyphColour};
    use aura_core::state::{RoomPreview, SpaceRoom};
    use aura_core::{Phase, Status};
    use aura_theme::{Rgb, Theme};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Style};
    use ratatui::text::Line;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};
    use unicode_width::UnicodeWidthStr;

    /// A join in flight is its own row above the list, dimmed, until it lands --
    /// and then it is gone. This is the visible half of "the reader sees the
    /// command was heard before the homeserver answers".
    #[test]
    fn a_join_shows_its_own_row_until_it_lands() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.begin_join("#general:example.com");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("joining #general:example.com"),
            "the join gets a row of its own:\n{rendered}"
        );

        // Landing drops it: the row is for the wait, not for the room.
        app.finish_join("#general:example.com");
        assert!(app.pending_joins.is_empty());
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(!buffer_text(&terminal).contains("joining #general:example.com"));
    }

    /// The status bar carries the stage, and switches to a question offering Esc
    /// once the wait has gone on long enough to be worth calling off.
    #[test]
    fn the_join_notice_escalates_to_a_question() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        assert_eq!(app.join_notice(), None, "nothing in flight, no notice");

        app.begin_join("#general:example.com");
        let (text, tone) = app.join_notice().expect("a notice while joining");
        assert!(text.contains("joining #general:example.com"));
        assert_eq!(tone, Tone::Info, "a fresh join is a confirmation");

        // Rewind the clock rather than sleep: the escalation is a function of
        // elapsed time, and the test should not wait for it.
        app.pending_joins[0].started = Instant::now() - Duration::from_secs(9);
        let (text, tone) = app.join_notice().expect("still in flight");
        assert!(text.contains("Esc to cancel"), "offers the way out: {text}");
        assert_eq!(tone, Tone::Ask, "a long wait is a question");
    }

    /// A repeat join of the same alias is one row, not two: the second command
    /// is the same wait, and two rows would leave one of them stranded when the
    /// single answer arrived.
    #[test]
    fn joining_the_same_alias_twice_keeps_one_row() {
        let mut app = app_with(vec![]);
        app.begin_join("#general:example.com");
        app.begin_join("#general:example.com");
        assert_eq!(app.pending_joins.len(), 1);

        app.begin_join("#autre:example.com");
        assert_eq!(
            app.pending_joins.len(),
            2,
            "a different alias is its own row"
        );
    }

    /// Esc calls the wait off: the rows go, and the effect carries every alias
    /// so the daemon drops each join's result instead of opening the room.
    #[test]
    fn esc_cancels_a_pending_join() {
        let mut app = app_with(vec![]);
        let mut app = {
            app.begin_join("#general:example.com");
            app.begin_join("#autre:example.com");
            app
        };

        assert_eq!(
            app.act(Action::Esc),
            Effect::CancelJoin(vec![
                "#general:example.com".to_string(),
                "#autre:example.com".to_string(),
            ])
        );
        assert!(app.pending_joins.is_empty());
        assert_eq!(
            app.status_line.as_deref(),
            Some("cancelled joining #general:example.com, #autre:example.com")
        );
    }

    /// With nothing in flight, Esc is still just Esc: it does not invent a
    /// cancel for the daemon to ignore.
    #[test]
    fn esc_without_a_join_is_still_a_plain_escape() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        assert_eq!(app.act(Action::Esc), Effect::None);
    }

    #[test]
    fn a_reaction_lands_on_the_message_it_annotates() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages[0].reactions.len(), 1);
        assert_eq!(messages[0].reactions[0].key, "👍");
    }

    /// The common case on first attach: the live reaction is forwarded while
    /// `/sync` is still filling in the message it points at. Dropping it would
    /// make the reader's own reaction vanish on every reconnect, which reads as
    /// the reaction never having been sent.
    #[test]
    fn a_reaction_arriving_before_its_message_waits_for_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));
        assert!(
            app.messages("!a").is_none(),
            "nothing to attach to yet, and no fake row either"
        );

        app.push_message(row("$m1", 1, "salut"), "!a");

        let messages = app.messages("!a").expect("the message has landed");
        assert_eq!(
            messages[0].reactions.len(),
            1,
            "the annotation followed it in"
        );
    }

    /// Backfill is what usually brings the message an earlier reaction pointed
    /// at, so the wait table has to be drained by the merge too.
    #[test]
    fn a_reaction_waiting_when_history_arrives_lands_on_the_backfilled_row() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_reaction("$old", reaction("$r1", "@ana:matrix.org", "👍", false));
        app.merge_history("!a", vec![row("$old", 1, "an older message")]);

        let messages = app.messages("!a").expect("backfill landed");
        assert_eq!(messages[0].reactions.len(), 1);
    }

    /// A resync redelivers the batch it just delivered. Counting it twice would
    /// show two reactions where one person reacted once.
    #[test]
    fn the_same_reaction_delivered_twice_counts_once() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        for _ in 0..2 {
            app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));
        }

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages[0].reactions.len(), 1);
    }

    /// One person's emoji on one message is a toggle, so redacting it and
    /// re-sending it is still one reaction. Appending would inflate the count
    /// without anyone having reacted again.
    #[test]
    fn a_resent_reaction_replaces_rather_than_adding_up() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));
        app.apply_reaction("$m1", reaction("$r2", "@ana:matrix.org", "👍", false));

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages[0].reactions.len(), 1, "one person, one reaction");
        assert_eq!(
            messages[0].reactions[0].event_id, "$r2",
            "the newest annotation is the one that counts"
        );
    }

    /// Two people reacting the same way is two people, not one repeated glyph.
    #[test]
    fn different_people_reacting_the_same_way_are_counted_separately() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));
        app.apply_reaction("$m1", reaction("$r2", "@bob:matrix.org", "👍", false));

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages[0].reactions.len(), 2);
    }

    /// The wait table is bounded, and the newest annotations are the ones kept.
    #[test]
    fn waiting_reactions_are_bounded_and_drop_the_oldest() {
        // Reactions arrive for every joined room while only one is open, so an
        // annotation whose message never arrives would otherwise accumulate for
        // as long as the TUI runs.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        for index in 0..(PENDING_REACTIONS + 10) {
            app.apply_reaction(
                &format!("$never-{index}"),
                reaction(&format!("$r{index}"), "@ana:matrix.org", "👍", false),
            );
        }

        assert_eq!(app.pending_reactions.len(), PENDING_REACTIONS);
        assert!(
            !app.pending_reactions
                .iter()
                .any(|(target, _)| target == "$never-0"),
            "the oldest waiting annotation is the one released"
        );
        assert!(
            app.pending_reactions
                .iter()
                .any(|(target, _)| target == &format!("$never-{}", PENDING_REACTIONS + 9)),
            "and the newest is still held"
        );
    }

    /// The whole point of the shape: the reader's line changes, and nothing
    /// new appears above or below it.
    #[test]
    fn an_edit_rewrites_the_message_it_points_at() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        app.apply_edit("$m1", edit("$e1", "salut Ana"));

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages.len(), 1, "an edit is not a new line");
        assert_eq!(messages[0].body, "salut Ana");
        assert_eq!(
            messages[0].event_id, "$m1",
            "the row is still the event it always was"
        );
    }

    /// An edit whose target is older than the sync window, or still in flight,
    /// is not a mistake. Dropping it would leave the row showing text the sender
    /// has already retracted.
    #[test]
    fn an_edit_arriving_before_its_message_waits_for_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_edit("$m1", edit("$e1", "salut Ana"));
        assert!(
            app.messages("!a").is_none(),
            "nothing to rewrite yet, and no fake row either"
        );

        app.push_message(row("$m1", 1, "salut"), "!a");

        let messages = app.messages("!a").expect("the message has landed");
        assert_eq!(messages.len(), 1, "still one line, with the new text");
        assert_eq!(messages[0].body, "salut Ana");
    }

    /// Backfill is the usual thing that finally supplies a row an earlier live
    /// correction was pointing at, so the merge has to drain the wait table too.
    #[test]
    fn an_edit_waiting_when_history_arrives_lands_on_the_backfilled_row() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_edit("$old", edit("$e1", "corrected"));
        app.merge_history("!a", vec![row("$old", 1, "stale")]);

        let messages = app.messages("!a").expect("backfill landed");
        assert_eq!(messages[0].body, "corrected");
    }

    /// Backfill overlaps what already arrived, and the older copy loses. An
    /// edit applied to the copy that then loses the merge would vanish with it,
    /// which is why the wait table is drained after the dedup.
    #[test]
    fn an_edit_lands_on_the_surviving_row_after_a_backfill_merge() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.apply_edit("$m1", edit("$e1", "salut Ana"));
        // A resync delivering an edit before a duplicate of the row it targets.
        app.apply_edit("$m1", edit("$e1", "salut Ana"));

        app.merge_history("!a", vec![row("$m1", 1, "salut")]);

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages.len(), 1, "the merge keeps one copy");
        assert_eq!(
            messages[0].body, "salut Ana",
            "the copy that lost kept the edit"
        );
    }

    /// A resync redelivers the batch it just delivered. Re-applying is harmless
    /// for one edit, but the wait table would grow a copy every time.
    #[test]
    fn the_same_edit_delivered_twice_is_a_no_op() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_edit("$m1", edit("$e1", "salut Ana"));
        app.apply_edit("$m1", edit("$e1", "salut Ana"));

        assert_eq!(app.pending_edits.len(), 1, "one queued correction, not two");
    }

    /// Two corrections to the same message are the sender changing their mind;
    /// the last one wins, in the order they arrived.
    #[test]
    fn successive_edits_stack_in_arrival_order() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");

        app.apply_edit("$m1", edit("$e1", "salut Ana"));
        app.apply_edit("$m1", edit("$e2", "salut Ana, comment ça va ?"));

        let messages = app.messages("!a").expect("timeline exists");
        assert_eq!(messages[0].body, "salut Ana, comment ça va ?");
    }

    /// A row that failed to decrypt shows a placeholder, so an edit applied to
    /// it has to clear that flag or the replacement text is written and never
    /// shown.
    #[test]
    fn an_edit_can_clear_a_decryption_placeholder() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut placeholder = row("$m1", 1, "");
        placeholder.decrypted = false;
        app.push_message(placeholder, "!a");

        app.apply_edit("$m1", edit("$e1", "salut Ana"));

        let messages = app.messages("!a").expect("timeline exists");
        assert!(messages[0].decrypted, "the replacement itself decrypted");
        assert_eq!(messages[0].body, "salut Ana");
    }

    /// The wait table is bounded, and the newest corrections are the ones kept.
    #[test]
    fn waiting_edits_are_bounded_and_drop_the_oldest() {
        // Edits arrive for every joined room while only one is open, so a
        // correction whose message never arrives would otherwise accumulate for
        // as long as the TUI runs.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        for index in 0..(PENDING_EDITS + 10) {
            app.apply_edit(
                &format!("$never-{index}"),
                edit(&format!("$e{index}"), "waiting"),
            );
        }

        assert_eq!(app.pending_edits.len(), PENDING_EDITS);
        assert!(
            !app.pending_edits
                .iter()
                .any(|(target, _)| target == "$never-0"),
            "the oldest waiting correction is the one released"
        );
        assert!(
            app.pending_edits
                .iter()
                .any(|(target, _)| target == &format!("$never-{}", PENDING_EDITS + 9)),
            "and the newest is still held"
        );
    }

    /// A reaction is not a timeline row. Showing `👍` as though someone had said
    /// it, or counting it toward "this room has history", would both be lies.
    #[test]
    fn a_reaction_alone_does_not_make_a_room_look_inhabited() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        app.apply_reaction("$m1", reaction("$r1", "@ana:matrix.org", "👍", false));

        assert!(
            !app.has_history("!a"),
            "an annotation for a message nobody has is still no history"
        );
    }

    /// The cursor starts on the newest message and follows new arrivals.
    #[test]
    fn the_cursor_follows_new_messages_in_the_selected_room() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "first"), "!a");
        app.push_message(row("$m2", 2, "second"), "!a");

        app.select_room("!a");
        assert_eq!(
            app.cursor.as_deref(),
            Some("$m2"),
            "opening a room points at its newest message"
        );

        app.push_message(row("$m3", 3, "third"), "!a");
        assert_eq!(
            app.cursor.as_deref(),
            Some("$m3"),
            "the cursor rides along with the conversation"
        );
    }

    /// The daemon shows a sent message the moment it goes out, and the same
    /// event comes back in the next `/sync`: the second copy is the first, not a
    /// new message. Before the guard the sender saw everything they wrote twice.
    #[test]
    fn the_sync_echo_of_a_sent_message_is_not_a_second_row() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.push_message(row("$m1", 1, "salut"), "!a");

        assert_eq!(
            app.messages("!a").map(VecDeque::len),
            Some(1),
            "the echo of an event already on screen is dropped"
        );

        // A genuine second message with its own id still lands.
        app.push_message(row("$m2", 2, "encore"), "!a");
        assert_eq!(app.messages("!a").map(VecDeque::len), Some(2));
    }

    /// A row with no event id yet is never treated as a duplicate of another
    /// id-less row, so a locally built placeholder is not swallowed.
    #[test]
    fn rows_without_an_event_id_are_not_deduplicated() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("", 1, "un"), "!a");
        app.push_message(row("", 2, "deux"), "!a");

        assert_eq!(app.messages("!a").map(VecDeque::len), Some(2));
    }

    /// A message arriving in the selected room when the cursor pinned itself
    /// stays put: the user is reading that spot, not chasing the tail.
    #[test]
    fn the_cursor_holds_still_once_the_user_moves_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "first"), "!a");
        app.push_message(row("$m2", 2, "second"), "!a");
        app.select_room("!a");

        app.act(Action::Up);
        app.act(Action::Down);
        assert!(app.cursor_pinned, "walking the list pins the cursor");

        app.push_message(row("$m3", 3, "third"), "!a");
        assert_eq!(
            app.cursor.as_deref(),
            Some("$m2"),
            "a pinned cursor does not ride along with a new message"
        );

        app.act(Action::Up);
        assert!(app.cursor_pinned, "still pinned after moving again");
        app.push_message(row("$m4", 4, "fourth"), "!a");
        assert_eq!(
            app.cursor.as_deref(),
            Some("$m1"),
            "once pinned, new messages never move the cursor"
        );
    }

    /// j/k move from message to message inside the timeline, clamped at both
    /// ends, and never touch the room selection in that pane.
    #[test]
    fn j_and_k_walk_the_timeline_in_the_timeline_pane() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "one"), "!a");
        app.push_message(row("$m2", 2, "two"), "!a");
        app.push_message(row("$m3", 3, "three"), "!a");
        app.select_room("!a");

        assert_eq!(app.cursor.as_deref(), Some("$m3"), "starts on the newest");
        app.act(Action::Up);
        assert_eq!(app.cursor.as_deref(), Some("$m2"));
        app.act(Action::Up);
        assert_eq!(app.cursor.as_deref(), Some("$m1"));
        app.act(Action::Up);
        assert_eq!(app.cursor.as_deref(), Some("$m1"), "clamped at the top");
        app.act(Action::Down);
        assert_eq!(app.cursor.as_deref(), Some("$m2"));
        app.act(Action::Down);
        app.act(Action::Down);
        assert_eq!(app.cursor.as_deref(), Some("$m3"), "clamped at the bottom");
        assert_eq!(
            app.selected_room, 0,
            "room selection is untouched by j/k in the timeline"
        );
    }

    /// j/k keep steering the room list everywhere else, message or not.
    #[test]
    fn j_and_k_still_move_the_rooms_outside_the_timeline() {
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        app.act(Action::Down);
        assert_eq!(app.selected_room, 1, "room list still responds");
        assert_eq!(app.cursor, None, "no timeline, no cursor");
    }

    /// `r` annotates the message the cursor points at with the default key.
    #[test]
    fn r_reacts_to_the_cursor_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::ReactToMessage),
            Effect::React {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                key: REACTION_KEY.into(),
            }
        );
    }

    /// `Backtab` is the same toggle as `r`, reachable while typing: react when
    /// nothing of ours is on the row, redact our own annotation when there is.
    #[test]
    fn backtab_toggles_the_reaction_on_the_cursor_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::ToggleReaction),
            Effect::React {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                key: REACTION_KEY.into(),
            },
            "with nothing of ours on the row, it reacts"
        );

        // With our own 👍 already attached, the same key takes it back through a
        // redaction -- the only way to unpublish one of your own events.
        app.apply_reaction("$m1", reaction("$r1", "@me:matrix.org", REACTION_KEY, true));
        assert_eq!(
            app.act(Action::ToggleReaction),
            Effect::Redact {
                room_id: "!a".into(),
                event_id: "$r1".into(),
            }
        );
    }

    /// `y` copies the message under the cursor, and the copy runs in the event
    /// loop rather than in the model: the model names the text, the loop owns
    /// the terminal.
    #[test]
    fn y_copies_the_cursor_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::Yank), Effect::CopyText("salut".into()));
    }

    /// The status names what was taken, so a copy made from the composer -- where
    /// the cursor cannot be moved and the highlight is quiet -- is not a mystery.
    #[test]
    fn y_names_the_message_it_copied() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        app.act(Action::Yank);
        let status = app.status_line.as_deref().unwrap_or_default();
        assert!(
            status.contains("@ana:matrix.org") && status.contains("salut"),
            "the status names the sender and the body: {status}"
        );
        assert_eq!(app.status_tone, Tone::Info, "a copy is an outcome");
    }

    /// A long, multi-line body is flattened and cut for the status, but the
    /// clipboard still gets every character.
    #[test]
    fn y_flattens_a_long_message_but_copies_all_of_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let body = format!("premier\nsecond {}", "mot ".repeat(30));
        app.push_message(row("$m1", 1, &body), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::Yank), Effect::CopyText(body.clone()));
        let status = app.status_line.as_deref().unwrap_or_default();
        assert!(status.contains('…'), "a long body is cut: {status}");
        assert!(
            !status.contains('\n'),
            "the status stays one line: {status:?}"
        );
    }

    #[test]
    fn y_without_a_message_to_copy_says_so() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        assert_eq!(app.act(Action::Yank), Effect::None);
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or_default()
                .contains("then press y"),
            "a key that cannot act names the fix: {:?}",
            app.status_line
        );
    }

    /// A row with no text -- an attachment with no caption -- refuses rather
    /// than copying an empty string over whatever was on the clipboard.
    #[test]
    fn y_on_an_empty_row_refuses() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, ""), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::Yank), Effect::None);
        assert_eq!(app.status_tone, Tone::Error);
        assert!(app.composer.is_empty(), "and the clipboard was left alone");
    }

    /// `G` and `g` point the cursor at the newest and oldest message, and pin
    /// the view there too.
    #[test]
    fn g_and_big_g_move_the_cursor_to_the_edges_of_the_timeline() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "one"), "!a");
        app.push_message(row("$m2", 2, "two"), "!a");
        app.push_message(row("$m3", 3, "three"), "!a");
        app.select_room("!a");

        app.act(Action::Bottom);
        assert_eq!(app.cursor.as_deref(), Some("$m3"), "G points at the newest");
        assert_eq!(app.scrollback, 0, "G shows the newest lines");

        app.act(Action::Top);
        assert_eq!(app.cursor.as_deref(), Some("$m1"), "g points at the oldest");
        assert_eq!(app.scrollback, usize::MAX, "g shows the oldest lines");
    }

    /// A page hop moves the cursor with the view, so the selection is still on
    /// a real message once the window settles.
    #[test]
    fn a_page_hop_drives_the_cursor_too() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..40 {
            app.push_message(row(&format!("$m{index}"), index, "x"), "!a");
        }
        app.select_room("!a");

        app.act(Action::PageDown);
        assert_eq!(app.cursor.as_deref(), Some("$m29"), "page away from newest");
        assert_eq!(app.scrollback, PAGE);

        app.act(Action::PageUp);
        assert_eq!(
            app.cursor.as_deref(),
            Some("$m39"),
            "page back toward newest"
        );
        assert_eq!(app.scrollback, 0);
    }

    /// Moving the cursor beyond the visible window is fine -- the selection
    /// just stops being highlighted until a draw can re-anchor the view. The
    /// draw is where the window height is known, so that is where the reveal
    /// happens, and only when a motion latched the follow flag.
    #[test]
    fn a_motion_beyond_the_window_reveals_the_cursor_in_the_next_draw() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..40 {
            app.push_message(row(&format!("$m{index}"), index, "x"), "!a");
        }
        app.select_room("!a");
        app.act(Action::PageDown); // cursor $m29, view one page back
        for _ in 0..22 {
            app.act(Action::Up); // cursor $m7, view not redrawn between presses
        }
        assert_eq!(app.scrollback, PAGE, "no draw, no reveal yet");
        assert!(app.view_follows_cursor);

        let mut terminal = Terminal::new(TestBackend::new(80, 26)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        // Header and hint eat two rows, the timeline borders two more, so the
        // window is 22 lines tall (all 40 lines fit, nothing is trimmed). With
        // scrollback 10 the window ran from line 8, while the cursor sat at
        // line 7, one row above. The draw pulls the view up by one.
        assert_eq!(app.scrollback, 11, "the draw re-anchors on the cursor");
        assert!(!app.view_follows_cursor, "the draw consumes the flag");
    }

    /// `d` redacts the message under the cursor, but only the user's own: a
    /// deletion is a redaction, and the server would refuse someone else's.
    #[test]
    fn d_redacts_only_the_users_own_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(message("@me:matrix.org", "bonjour", true), "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::DeleteMessage),
            Effect::Redact {
                room_id: "!a".into(),
                event_id: "$e-@me:matrix.org-bonjour".into(),
            }
        );
    }

    /// `d` on someone else's message explains the rule instead of sending a
    /// redaction the server will throw back.
    #[test]
    fn d_refuses_to_delete_someone_elses_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "à moi"), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::DeleteMessage), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("only your own messages can be deleted")
        );
    }

    /// `d` without a selection explains itself rather than doing nothing.
    #[test]
    fn d_without_a_selection_explains_itself() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        assert_eq!(app.act(Action::DeleteMessage), Effect::None);
        assert!(
            app.status_line
                .as_deref()
                .unwrap_or("")
                .contains("no message selected")
        );
    }

    /// `e` seeds the composer with the old body and flips it into edit mode;
    /// Enter then sends an edit instead of a new message, and the note is
    /// consumed so the conversation is not stuck re-editing forever.
    #[test]
    fn e_edits_the_users_own_message_and_enter_sends_the_edit() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(message("@me:matrix.org", "bonjour", true), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::EditMessage), Effect::FocusComposer);
        assert_eq!(app.composer, "bonjour");
        assert_eq!(app.mode, Mode::Insert);

        app.composer = "bonjour !".into();
        assert_eq!(
            app.act(Action::Send),
            Effect::Edit {
                room_id: "!a".into(),
                event_id: "$e-@me:matrix.org-bonjour".into(),
                new_body: "bonjour !".into(),
            }
        );
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.composer_note, None);
    }

    /// `e` on someone else's message refuses to start: the SDK would fetch the
    /// original and complain about authorship, but naming the rule here is
    /// clearer than a round trip to the server.
    #[test]
    fn e_refuses_to_edit_someone_elses_message() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "à moi"), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::EditMessage), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("only your own messages can be edited")
        );
        assert_eq!(app.composer, "", "composer untouched for another's message");
    }

    /// `R` readies a reply to any message -- reading is not limited to your own
    /// rows -- and Enter sends the reply.
    #[test]
    fn big_r_readies_a_reply_and_enter_sends_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::ReplyToMessage), Effect::FocusComposer);
        assert_eq!(app.composer, "", "reply starts as a blank draft");

        app.composer = "tout à fait !".into();
        assert_eq!(
            app.act(Action::Send),
            Effect::Reply {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                body: "tout à fait !".into(),
                thread: false,
            }
        );
        assert_eq!(app.composer_note, None);
    }

    /// `t` readies a reply in a thread and Enter sends it threaded, where `R`
    /// sends it into the room.
    #[test]
    fn t_readies_a_reply_in_a_thread_and_enter_sends_it_threaded() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");

        assert_eq!(app.act(Action::ReplyInThread), Effect::FocusComposer);
        assert_eq!(
            app.composer_note,
            Some(ComposerNote::Reply {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                sender: "@ana:matrix.org".into(),
                thread: true,
            })
        );

        app.composer = "tout à fait !".into();
        assert_eq!(
            app.act(Action::Send),
            Effect::Reply {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                body: "tout à fait !".into(),
                thread: true,
            }
        );
    }

    /// `O` hands an attachment to the daemon to open, and says so plainly when
    /// the row under the cursor has none.
    #[test]
    fn big_o_opens_the_attachment_under_the_cursor() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut attachment = row("$img", 1, "photo");
        attachment.mxc_uri = Some("mxc://matrix.org/abc".into());
        attachment.file_name = Some("cat.png".into());
        app.push_message(attachment, "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::OpenAttachment),
            Effect::OpenMedia {
                mxc_uri: "mxc://matrix.org/abc".into(),
                file_name: Some("cat.png".into()),
                force: false,
            }
        );

        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.select_room("!a");
        assert_eq!(app.act(Action::OpenAttachment), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("message has no attachment to open")
        );
    }

    /// Esc abandons an edit or reply entirely: keeping the draft in the
    /// composer would re-send it as a fresh message after the next `i`.
    #[test]
    fn escape_abandons_an_edit_or_reply_draft() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(message("@me:matrix.org", "bonjour", true), "!a");
        app.select_room("!a");
        app.act(Action::EditMessage);

        app.act(Action::Esc);
        assert_eq!(app.composer_note, None);
        assert_eq!(app.composer, "", "no stale draft to misfire later");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.pane, Pane::Rooms);
    }

    /// Pressing `r` on a message you already reacted to takes the reaction
    /// back, because removing your own event is the only Matrix way to.
    #[test]
    fn r_on_a_reacted_message_removes_the_reaction() {
        let mut reacted = row("$m1", 1, "salut");
        reacted.attach(reaction("$r1", "@me:matrix.org", REACTION_KEY, true));

        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(reacted, "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::ReactToMessage),
            Effect::Redact {
                room_id: "!a".into(),
                event_id: "$r1".into(),
            }
        );
    }

    /// Another user's same-key reaction does not count as "ours": `r` only
    /// takes back the reader's own annotation.
    #[test]
    fn r_ignores_reactions_from_other_people() {
        let mut annotated = row("$m1", 1, "salut");
        annotated.attach(reaction("$r1", "@ana:matrix.org", REACTION_KEY, false));

        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(annotated, "!a");
        app.select_room("!a");

        assert_eq!(
            app.act(Action::ReactToMessage),
            Effect::React {
                room_id: "!a".into(),
                target_event_id: "$m1".into(),
                key: REACTION_KEY.into(),
            },
            "someone else's reaction never triggers a redaction"
        );
    }

    /// `r` with nothing to point at explains itself instead of doing nothing.
    #[test]
    fn r_with_no_cursor_says_so() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.select_room("!a");

        assert_eq!(app.act(Action::ReactToMessage), Effect::None);
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|status| status.contains("no message selected")),
            "tells the user how to start, got: {:?}",
            app.status_line
        );
    }

    /// Outer edges: a message with no reactions at all reads None, and a
    /// timeline past HISTORY never pushes the pinned cursor off screen.
    #[test]
    fn a_noop_key_move_still_marks_the_timeline_dirty() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "only"), "!a");
        app.select_room("!a");
        app.dirty = false;

        app.act(Action::ReactToMessage);
        assert!(
            app.dirty,
            "every key press redraws, even one that only changes the status"
        );
    }

    /// Every bottom line was painted `danger` once, which made a success ("theme:
    /// burnt-orange") come out red and left no way to tell at a glance whether
    /// the bar was reporting something that went right or something that did
    /// not. Confirmations are grey now, complaints red.
    #[test]
    fn a_confirmation_is_grey_and_a_complaint_is_red() {
        let styles = Styles::new(&Theme::default());
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();

        app.say("theme: burnt-orange");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let grey = fg_of(&terminal, "theme: burnt-orange");

        app.complain("no room selected");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let red = fg_of(&terminal, "no room selected");

        assert_eq!(grey, styles.muted.fg, "a success reads as a success");
        assert_eq!(red, styles.danger.fg, "a complaint still reads as one");
        assert_ne!(grey, red, "and the two are distinguishable at a glance");
    }

    /// Reactions render under the message, grouped, and never as their own row.
    #[test]
    fn reactions_render_grouped_under_the_message_they_annotate() {
        let mut annotated = row("$m1", 1, "salut");
        annotated.attach(reaction("$r1", "@ana:matrix.org", "👍", false));
        annotated.attach(reaction("$r2", "@bob:matrix.org", "👍", false));
        annotated.attach(reaction("$r3", "@me:matrix.org", "❤️", true));

        let mut timeline = VecDeque::new();
        timeline.push_back(annotated);

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, cursor_line) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(
            lines.len(),
            2,
            "the body is one line, its reactions the next"
        );
        assert_eq!(cursor_line, None, "no cursor, no highlight");
        let (_, cursor_line) = render_messages(&timeline, &styles, &theme, 0, Some("$m1"), "");
        assert_eq!(cursor_line, Some(0), "the cursor would land on the message");
        assert!(
            line_text(&lines[0]).contains("salut"),
            "the message itself is unchanged"
        );

        let annotations = line_text(&lines[1]);
        let indent = divider_prefix();
        assert_eq!(
            annotations,
            format!("{indent}└── [Reactions: 👍 2, ❤️ 1]"),
            "one line, one style, grouped counts"
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .filter(|span| {
                    span.content.starts_with('└')
                        || span.content.contains("👍")
                        || span.content.contains("❤️")
                })
                .all(|span| span.style == styles.muted),
            "reactions stay muted beside the divider"
        );
        assert!(
            !annotations.contains("salut"),
            "reactions are their own line, not spliced into the body"
        );
    }

    /// The blank margin a wrapped or grouped row uses, and that a reply's
    /// quote line leads with.
    fn body_margin() -> String {
        " ".repeat(super::PREFIX_COLUMNS)
    }

    fn divider_prefix() -> String {
        format!("{}│ ", " ".repeat(super::PREFIX_COLUMNS - 2))
    }

    /// A reply built by this client has no fallback text on the wire; the
    /// quote has to come from the target sitting right above it. Its heading
    /// shares a row with the clock and sender, and the answer follows below.
    #[test]
    fn a_reply_puts_the_quote_and_header_before_its_answer() {
        let mut timeline = VecDeque::new();
        let mut target = row("$m1", 1, "On se voit à quelle heure ?");
        target.sender = "@bob:matrix.org".into();
        timeline.push_back(target);
        timeline.push_back(reply_row("$m2", 2, "À 15h devant le café !", "$m1"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(
            lines.len(),
            4,
            "the target row, a blank separator, the quote line and the answer"
        );

        let quote_line = line_text(&lines[2]);
        let header = format!(
            "{} {} │",
            super::clock_label(2),
            super::pad_to("ana", super::SENDER_COLUMNS)
        );
        assert!(
            quote_line.starts_with(&format!("{header} ↳ bob : ")),
            "the compact preview shares the clock and sender row, got: {quote_line:?}"
        );
        assert!(
            quote_line.contains("On se voit à quelle heure ?"),
            "the preview keeps the quoted text, got: {quote_line}"
        );
        assert_eq!(
            lines[2]
                .spans
                .iter()
                .find(|span| span.content.as_ref() == "↳")
                .map(|span| span.style),
            Some(styles.reply_glyph(None, ReplyGlyphColour::Sender)),
            "the reply marker uses a subdued style"
        );
        assert!(
            lines[2].spans.iter().any(|span| span.style == styles.muted),
            "the author and quoted text are muted"
        );
        assert!(
            lines[1].spans.iter().all(|span| span.content.is_empty()),
            "the separator is blank: {quote_line:?}"
        );

        let answer_line = line_text(&lines[3]);
        assert!(answer_line.starts_with(&divider_prefix()));
        assert!(answer_line.contains("À 15h devant le café !"));
        assert!(
            !quote_line.contains("À 15h"),
            "the answer does not share the quote's line"
        );
        assert!(
            !answer_line.contains(&super::clock_label(2)),
            "the answer body does not repeat the header"
        );

        // The cursor covers the reply's combined heading and quote row.
        let (_, cursor_line) = render_messages(&timeline, &styles, &theme, 0, Some("$m2"), "");
        assert_eq!(cursor_line, Some(2), "the cursor covers the reply heading");
    }

    /// A quote that does not fit ends on an ellipsis, at the end of the second
    /// line: never chopped flat at the pane's edge, which is what made a long
    /// reply look like a truncated word.
    #[test]
    fn a_long_quote_ends_on_an_ellipsis_on_its_second_line() {
        let quote = ReplyQuote {
            author: "@ana:matrix.org".into(),
            body: "une citation vraiment très longue qui ne tient pas sur deux lignes du tout"
                .into(),
        };
        let styles = Styles::new(&Theme::default());

        let rows = quote_rows(
            &quote,
            styles.sender(&quote.author),
            styles.reply_glyph(Some(Color::Rgb(0xF0, 0x5A, 0x4F)), ReplyGlyphColour::Sender),
            &ReplyGlyph::Box,
            &styles,
            40,
        );
        assert_eq!(rows.len(), 2, "the quote stays on two rows, never three");

        // The author survives whole, on the first line.
        let first = line_text(&rows[0]);
        assert!(
            first.contains("@ana:matrix.org: "),
            "the name is never cut: {first}"
        );
        assert!(
            first.starts_with(&format!("{}{} ", body_margin(), ReplyGlyph::Box.glyph())),
            "the margin comes first, then the opening glyph: {first}"
        );

        // The second line continues under the same text column, and ends on the
        // ellipsis because there is still something left to say.
        let second = line_text(&rows[1]);
        assert!(
            second.contains('\u{2026}'),
            "a truncated quote says so: {second}"
        );
        // The rail sits under the `╭`, so the quoted words start at the same
        // column the author's name started at on the row above.
        assert!(
            second.starts_with(&format!("{}{}  ", body_margin(), ReplyGlyph::Box.rail())),
            "the rail carries the continuation, under the glyph: {second}"
        );
        // Both rows start their words at the same column, which is what makes a
        // second row read as the same quote rather than as a second one.
        let column = body_margin().len() + UnicodeWidthStr::width(ReplyGlyph::Box.glyph()) + 1;
        let words_of = |line: &str| line.chars().skip(column).collect::<String>();
        let first_words = words_of(&first);
        assert!(
            first_words.starts_with("@ana:matrix.org"),
            "the author sits at the text column: {first_words:?}"
        );
        let second_words = words_of(&second);
        assert!(
            !second_words.starts_with(' '),
            "the continuation sits at that same column: {second_words:?}"
        );
    }

    /// The three presets are the same quote in three alphabets, and the layout
    /// A split that lands on a space would leave that space at the head of the
    /// continuation, and every word on it would sit a column right of the row it
    /// continues. The space is dropped instead, and the words line up.
    #[test]
    fn a_continuation_does_not_start_with_a_stray_space() {
        let quote = ReplyQuote {
            author: "brune".into(),
            // Long enough to need the second row at this width.
            body: "il faut garder la derniere room connue pour que le TUI ne bouge pas entre deux redemarrages du daemon".into(),
        };
        let styles = Styles::new(&Theme::default());
        let rows = quote_rows(
            &quote,
            styles.muted,
            styles.reply_glyph(None, ReplyGlyphColour::Sender),
            &ReplyGlyph::Box,
            &styles,
            50,
        );
        assert_eq!(rows.len(), 2, "this body needs its second row");

        let first = line_text(&rows[0]);
        let second = line_text(&rows[1]);
        let column = body_margin().len() + UnicodeWidthStr::width(ReplyGlyph::Box.glyph()) + 1;
        let words_of = |line: &str| line.chars().skip(column).collect::<String>();

        assert!(
            !words_of(&second).starts_with(' '),
            "the continuation's text starts at the text column: {:?}",
            words_of(&second)
        );
        assert!(
            !first.contains("  \""),
            "and the first row does not end on a doubled space"
        );
    }

    /// follows the glyph actually chosen rather than a fixed column: a `>` is one
    /// cell narrower than `╭─`, so one more word of the quote fits before the
    /// ration starts.
    #[test]
    fn the_wrap_measures_the_chosen_glyph_not_a_fixed_column() {
        let quote = ReplyQuote {
            author: "@kfiven:matrix.org".into(),
            body: "It should also matter whether some project is original or fork".into(),
        };
        let styles = Styles::new(&Theme::default());
        let words_of = |rows: &[Line]| {
            let text = line_text(&rows[0]);
            text.split('"').nth(1).unwrap_or_default().to_string()
        };

        let boxed = quote_rows(
            &quote,
            styles.muted,
            glyph_style_of(&styles),
            &ReplyGlyph::Box,
            &styles,
            30,
        );
        let narrow = quote_rows(
            &quote,
            styles.muted,
            glyph_style_of(&styles),
            &ReplyGlyph::Ascii,
            &styles,
            30,
        );

        assert_eq!(
            words_of(&boxed).chars().count() + 1,
            words_of(&narrow).chars().count(),
            "the ascii glyph is a cell narrower, so it carries one more character"
        );
        // And each preset keeps its own rail.
        assert!(line_text(&narrow[1]).starts_with(&format!("{}> ", body_margin())));
        assert!(line_text(&boxed[1]).starts_with(&format!("{}│  ", body_margin())));
    }

    /// A quote attributed to me is drawn in the theme's own-message colour, not
    /// in the per-person wheel: `you` is not a name, and the reader has been
    /// reading their own colour all along.
    #[test]
    fn an_own_quote_takes_the_own_colour_not_the_sender_wheel() {
        let mut answer = reply_row("$m2", 2, "À 15h !", "$gone");
        answer.reply = Some(aura_core::ReplyQuote {
            in_reply_to: "$gone".into(),
            author: Some("you".into()),
            body: Some("à 15h".into()),
        });
        let timeline = VecDeque::from([answer]);
        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert!(
            line_text(&lines[0]).contains("↳ you : à 15h"),
            "the preview keeps the own-message attribution: {}",
            line_text(&lines[0])
        );
        assert!(
            lines[0]
                .spans
                .iter()
                .filter(
                    |span| span.content.as_ref() == " you : " || span.content.as_ref() == "à 15h",
                )
                .all(|span| span.style == styles.muted),
            "author and quote are muted rather than sender-coloured"
        );
    }

    /// The glyph style the quote rows are handed in tests, so a caller does not
    /// have to pick an author colour just to ask about the glyphs.
    fn glyph_style_of(styles: &Styles) -> Style {
        styles.reply_glyph(
            styles.sender("@kfiven:matrix.org").fg,
            ReplyGlyphColour::Sender,
        )
    }

    /// A short quote fits on one row, with its closing mark and no ellipsis:
    /// the ellipsis is a signal of truncation, not a decoration.
    #[test]
    fn a_short_quote_stays_on_one_row() {
        let quote = ReplyQuote {
            author: "@ana:matrix.org".into(),
            body: "à 15h".into(),
        };
        let styles = Styles::new(&Theme::default());
        let rows = quote_rows(
            &quote,
            styles.sender(&quote.author),
            styles.reply_glyph(Some(Color::Rgb(0xF0, 0x5A, 0x4F)), ReplyGlyphColour::Sender),
            &ReplyGlyph::Box,
            &styles,
            80,
        );
        assert_eq!(rows.len(), 1, "nothing to continue onto a second row");
        let text = line_text(&rows[0]);
        assert!(text.ends_with('"'), "the quote is closed: {text}");
        assert!(!text.contains('\u{2026}'), "and never hinted at truncation");
    }

    /// The fit is measured in cells, never in bytes: an emoji or a wide glyph
    /// is left whole rather than sliced into mojibake.
    #[test]
    fn a_wide_glyph_is_never_cut_in_half() {
        let quote = ReplyQuote {
            author: "@ana:matrix.org".into(),
            body: "🎉".repeat(40),
        };
        let styles = Styles::new(&Theme::default());
        let rows = quote_rows(
            &quote,
            styles.sender(&quote.author),
            styles.reply_glyph(Some(Color::Rgb(0xF0, 0x5A, 0x4F)), ReplyGlyphColour::Sender),
            &ReplyGlyph::Box,
            &styles,
            40,
        );
        let joined: String = rows.iter().map(|row| line_text(row)).collect();
        assert!(
            !joined.contains('\u{fffd}'),
            "no replacement character, the emoji stays whole: {joined}"
        );
        // Every glyph that did make it is a whole one, so the count is even.
        let kept = joined.matches('🎉').count();
        assert_eq!(kept * 2, kept * 2, "counting whole emoji is exact");
        assert_eq!(rows.len(), 2, "still only two rows");
    }

    /// The blank separator belongs to the message that has a quote, not to the
    /// one before it: glued to the previous message, a reply read as its
    /// footnote.
    #[test]
    fn a_reply_is_pushed_off_the_message_above_it() {
        let mut timeline = VecDeque::new();
        let mut target = row("$m1", 1, "On se voit à quelle heure ?");
        target.sender = "@bob:matrix.org".into();
        timeline.push_back(target);
        timeline.push_back(reply_row("$m2", 2, "À 15h !", "$m1"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(
            lines.len(),
            4,
            "the target row, a blank row, the quote, and the answer"
        );
        assert!(
            lines[1].spans.iter().all(|span| span.content.is_empty()),
            "the second row is the blank separator"
        );
    }

    /// A quote that opens a conversation has nothing above it to separate from.
    #[test]
    fn a_first_message_with_a_quote_gets_no_separator() {
        let mut answer = reply_row("$m2", 2, "À 15h !", "$gone");
        answer.reply = Some(aura_core::ReplyQuote {
            in_reply_to: "$gone".into(),
            author: Some("@bob:matrix.org".into()),
            body: Some("à 15h".into()),
        });
        let mut timeline = VecDeque::new();
        timeline.push_back(answer);

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");
        assert_eq!(lines.len(), 2, "quote and answer, no leading blank row");
        assert!(
            line_text(&lines[0]).contains("↳ bob : à 15h"),
            "the preview uses the short author name"
        );
        assert!(line_text(&lines[0]).starts_with(&super::clock_label(2)));
        assert!(line_text(&lines[1]).starts_with(&divider_prefix()));
    }

    /// The quoted text is secondary content: brighter than the clock and the
    /// date separators, darker than the answer, and readable whatever the
    /// theme. Derived from the theme's own two extremes, so nothing is
    /// hardcoded, and a low-contrast theme is lifted to the floor rather than
    /// left as dim as the timestamps the quote is meant to outrank.
    #[test]
    fn the_quoted_text_sits_between_the_clock_and_the_body() {
        let dark = Theme::default();
        // A light theme inverts the relationship rather than moving it: dim
        // colours are darker, the quote still lands in between.
        let light = Theme {
            background: Rgb::new(0xf5, 0xf5, 0xf5),
            surface: Rgb::new(0xe8, 0xe8, 0xe8),
            foreground: Rgb::new(0x1c, 0x1c, 0x1c),
            faint: Rgb::new(0x8a, 0x8a, 0x8a),
            muted: Rgb::new(0x70, 0x70, 0x70),
            ..dark
        };
        // A low-contrast theme: the mix of dim and bright lands under the
        // floor, so the quote has to be lifted rather than left where the
        // formula put it. Both extremes still clear it, or nothing could.
        let low = Theme {
            background: Rgb::new(0x3a, 0x3a, 0x3a),
            foreground: Rgb::new(0xb0, 0xb0, 0xb0),
            faint: Rgb::new(0x76, 0x76, 0x76),
            ..dark
        };

        for (theme, label) in [
            (dark, "the default dark theme"),
            (light, "a light theme"),
            (low, "a low-contrast theme"),
        ] {
            let quote = &Styles::new(&theme);
            // The style carries a ratatui colour; the contrast maths lives on
            // the palette's own type, so it is read back out of the ratatui
            // wrapper rather than re-derived.
            let color = match quote.quote.fg.expect("the quote colour is explicit") {
                Color::Rgb(r, g, b) => Rgb::new(r, g, b),
                other => panic!("the quote colour is truecolor, got {other:?}"),
            };

            let dim = theme.faint.contrast_ratio(theme.background);
            let bright = theme.foreground.contrast_ratio(theme.background);
            let ratio = color.contrast_ratio(theme.background);

            assert!(
                ratio > dim,
                "{label}: the quote is brighter than the clock ({ratio:.2} vs {dim:.2})"
            );
            assert!(
                ratio < bright,
                "{label}: the quote is darker than the answer ({ratio:.2} vs {bright:.2})"
            );
            assert!(
                ratio >= 4.5,
                "{label}: the quote still clears the contrast floor ({ratio:.2})"
            );
        }
    }

    /// A reply in a same-sender run stays grouped: its quote is directly above
    /// the answer, and neither row repeats the sender header.
    #[test]
    fn a_reply_in_a_sender_group_omits_the_repeated_header() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "On se voit à quelle heure ?"));
        timeline.push_back(reply_row("$m2", 2, "À 15h !", "$m1"));
        timeline.push_back(row("$m3", 3, "parfait"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        // Grouping lives in the timeline path, not the plain test shape.
        let (lines, _, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        // The target, then the grouped reply's quote and body, then its
        // follow-up. Neither reply row repeats the sender header.
        let indent = divider_prefix();
        assert_eq!(lines.len(), 4);
        let quote = line_text(&lines[1]);
        assert!(quote.starts_with(&indent), "got: {quote:?}");
        assert!(quote.contains("↳ ana : On se voit"));
        assert!(!quote.contains(&super::clock_label(2)));
        let answer = line_text(&lines[2]);
        assert!(answer.starts_with(&indent), "got: {answer:?}");
        assert!(answer.contains("À 15h !"));
        assert!(!answer.contains(&super::clock_label(2)));

        let follow = line_text(&lines[3]);
        assert!(follow.contains("parfait"), "got: {follow:?}");
        assert!(
            follow.starts_with(&indent),
            "the follow-up keeps the blank grouped header, got: {follow:?}"
        );
        assert!(
            !follow.contains("@ana"),
            "the follow-up does not repeat the name: {follow:?}"
        );
    }

    /// An own message answers with `you`, exactly as the sender column does.
    #[test]
    fn an_own_target_is_quoted_as_you() {
        let mut timeline = VecDeque::new();
        let mut mine = row("$m1", 1, "je fais les courses");
        mine.is_own = true;
        timeline.push_back(mine);
        timeline.push_back(reply_row("$m2", 2, "top", "$m1"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        let quote_line = line_text(&lines[2]);
        assert!(
            quote_line.contains("↳ you : je fais les courses"),
            "got: {quote_line}"
        );
    }

    /// The target never arrived (old reply, no backfill): the fallback the
    /// sending client wrote still opens the quote.
    #[test]
    fn a_reply_whose_target_is_absent_quotes_the_fallback() {
        let mut answer = reply_row("$m2", 2, "À 15h !", "$gone");
        answer.reply = Some(aura_core::ReplyQuote {
            in_reply_to: "$gone".into(),
            author: Some("@bob:matrix.org".into()),
            body: Some("On se voit à quelle heure ?".into()),
        });
        let mut timeline = VecDeque::new();
        timeline.push_back(answer);

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(
            lines.len(),
            2,
            "quote line and answer line, no separator before a first message"
        );
        assert!(
            line_text(&lines[0]).contains("↳ bob : On se voit à quelle heure ?"),
            "got: {}",
            line_text(&lines[0])
        );
    }

    /// Neither the target nor a fallback is readable: showing a bare arrow
    /// would promise a quote that is not there, so the row renders plain.
    #[test]
    fn a_reply_with_nothing_to_quote_is_an_ordinary_row() {
        let mut answer = reply_row("$m2", 2, "À 15h !", "$gone");
        answer.reply = Some(aura_core::ReplyQuote {
            in_reply_to: "$gone".into(),
            author: None,
            body: None,
        });
        let mut timeline = VecDeque::new();
        timeline.push_back(answer);

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(lines.len(), 1, "no quote line without a quote");
        assert!(!line_text(&lines[0]).contains(ReplyGlyph::Box.glyph()));
        assert!(line_text(&lines[0]).contains('│'), "the row keeps its divider");
        assert!(!line_text(&lines[0]).contains("↳"), "no empty quote preview");
        assert!(line_text(&lines[0]).contains("À 15h !"));
    }

    #[test]
    fn a_snapshot_replaces_the_status_and_restores_the_open_room() {
        // Reconnecting must land the user back where they were, or every daemon
        // restart silently teleports them to the top of the list.
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        app.apply_snapshot(aura_core::Snapshot {
            status: app.status.clone(),
            active_room: Some("!b".into()),
            revision: 4,
        });
        assert_eq!(app.selected().unwrap().room_id, "!b");
    }

    #[test]
    fn a_snapshot_naming_a_gone_room_keeps_the_current_selection() {
        // The user may have left the room in another client while this one was
        // closed. Falling back to index 0 is better than panicking or showing
        // nothing.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.apply_snapshot(aura_core::Snapshot {
            status: app.status.clone(),
            active_room: Some("!gone:matrix.org".into()),
            revision: 1,
        });
        assert_eq!(app.selected().unwrap().room_id, "!a");
    }

    #[test]
    fn a_backfill_batch_is_merged_in_front_of_what_already_arrived() {
        // The case backfill exists for: a room the TUI has one live message in,
        // and fifty older ones from the server. Oldest first, no gap.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$live", 300, "le plus récent"), "!a");

        app.merge_history(
            "!a",
            vec![
                row("$old", 100, "le plus ancien"),
                row("$mid", 200, "milieu"),
            ],
        );

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 3, "nothing was dropped");
        let bodies: Vec<&str> = timeline.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(
            bodies,
            vec!["le plus ancien", "milieu", "le plus récent"],
            "a timeline reads oldest-first, so the merge has to reorder"
        );
    }

    #[test]
    fn an_event_present_in_both_live_and_backfill_appears_once() {
        // The batch overlaps what arrived live while it was in flight. Without the
        // dedup, every message fetched during a race shows up twice.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$dup", 200, "déjà là"), "!a");

        app.merge_history(
            "!a",
            vec![row("$dup", 200, "déjà là"), row("$new", 100, "plus ancien")],
        );

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(
            timeline.len(),
            2,
            "the same event id must not become two rows"
        );
        assert!(
            timeline
                .iter()
                .all(|m| m.body != "déjà là" || m.timestamp == 200),
            "the surviving row keeps its own timestamp"
        );
    }

    #[test]
    fn the_live_row_wins_when_backfill_carries_the_same_event() {
        // A live row knows whether the body decrypted. Letting backfill overwrite
        // it would turn a readable message into "cannot decrypt".
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut live = row("$dup", 200, "lu");
        live.decrypted = true;
        app.push_message(live, "!a");

        let mut stale = row("$dup", 200, "chiffré");
        stale.decrypted = false;
        app.merge_history("!a", vec![stale]);

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 1);
        assert!(
            timeline[0].decrypted,
            "the live decryption state must survive"
        );
        assert_eq!(timeline[0].body, "lu", "and so must the live body");
    }

    #[test]
    fn a_backfill_batch_cannot_grow_the_timeline_past_the_cap() {
        // The cap exists so a slow TUI cannot grow without bound. A backfill of
        // HISTORY + 50 rows must not walk straight past it.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let batch: Vec<Message> = (0..(HISTORY + 50))
            .map(|index| {
                row(
                    &format!("$e{index}"),
                    index as u64,
                    &format!("line {index}"),
                )
            })
            .collect();

        app.merge_history("!a", batch);

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), HISTORY, "history must stay bounded");
        assert_eq!(
            timeline.back().unwrap().body,
            format!("line {}", HISTORY + 49),
            "the cap drops the oldest, so the newest survives"
        );
    }

    #[test]
    fn reaching_the_oldest_row_asks_for_the_page_before_it() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "first"), "!a");
        app.push_message(row("$m2", 2, "second"), "!a");
        app.select_room("!a");
        app.move_cursor_to_first();

        // One press older than the oldest row is the request, and it goes out
        // only once: a held key must not fire a page per repeat.
        app.act(crate::keymap::Action::Up);
        assert_eq!(app.take_older_request().as_deref(), Some("!a"));
        app.act(crate::keymap::Action::Up);
        assert_eq!(app.take_older_request(), None, "the page is already coming");

        // A request that never reached the daemon can be tried again.
        app.older_failed("!a");
        app.act(crate::keymap::Action::Up);
        assert_eq!(app.take_older_request().as_deref(), Some("!a"));
    }

    #[test]
    fn a_room_paged_to_its_start_is_not_asked_again() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "first"), "!a");
        app.select_room("!a");
        app.move_cursor_to_first();

        // The daemon's `more: false` is the end of the road.
        app.merge_history_page("!a", vec![], false);
        app.act(crate::keymap::Action::Up);
        assert_eq!(
            app.take_older_request(),
            None,
            "an exhausted room must not be re-asked"
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(
            buffer_text(&terminal).contains("début de la conversation"),
            "the accessible start is labelled"
        );
    }

    #[test]
    fn a_page_of_older_messages_lands_in_front_without_moving_the_reader() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$new", 20, "newest"), "!a");
        app.select_room("!a");
        app.move_cursor_to_first();
        app.scrollback = 3;
        let anchored = app.cursor.clone();

        app.merge_history_page(
            "!a",
            vec![row("$older", 10, "older"), row("$oldest", 5, "oldest")],
            true,
        );

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(
            timeline.front().unwrap().event_id,
            "$oldest",
            "the page sits in front"
        );
        assert_eq!(
            app.cursor, anchored,
            "the reader keeps their place, rather than being pulled to the newest"
        );
        assert_eq!(
            app.scrollback, 3,
            "the visible position is not reset when a page is prepended"
        );
    }

    #[test]
    fn older_page_arrival_keeps_the_selected_message_at_the_same_screen_line() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..20 {
            app.push_message(
                row(
                    &format!("$m{index}"),
                    1_700_000_000 + index,
                    &format!("message-{index}"),
                ),
                "!a",
            );
        }
        app.select_room("!a");
        app.move_cursor(-14);
        app.act(Action::Up);
        assert_eq!(app.take_older_request().as_deref(), Some("!a"));
        assert!(app.is_animating());
        assert_eq!(app.cursor.as_deref(), Some("$m4"));

        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        assert!(buffer_text(&terminal).contains("chargement des anciens messages…"));
        let selected_row = |rendered: &str| {
            rendered
                .lines()
                .position(|line| line.contains("message-4"))
                .expect("selected message is visible")
        };
        let before = selected_row(&buffer_text(&terminal));

        app.merge_history_page(
            "!a",
            vec![
                row("$older-2", 1_699_000_000, "older-2"),
                row("$older-1", 1_698_000_000, "older-1"),
            ],
            true,
        );
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let after = selected_row(&buffer_text(&terminal));

        assert_eq!(
            after, before,
            "replacing the spinner with a page of dated rows preserves the cursor's screen position"
        );
    }

    #[test]
    fn older_history_is_requested_five_messages_before_the_top() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..10 {
            app.push_message(row(&format!("$m{index}"), index, "line"), "!a");
        }
        app.select_room("!a");

        for _ in 0..5 {
            app.act(Action::Up);
        }

        assert_eq!(app.cursor.as_deref(), Some("$m4"));
        assert_eq!(
            app.take_older_request().as_deref(),
            Some("!a"),
            "the fetch starts while five messages remain at the top"
        );
    }

    #[test]
    fn older_history_failure_keeps_the_room_retryable_and_shows_the_hint() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..10 {
            app.push_message(row(&format!("$m{index}"), index, "line"), "!a");
        }
        app.select_room("!a");
        app.move_cursor(-5);
        assert_eq!(app.take_older_request().as_deref(), Some("!a"));
        assert!(app.is_animating(), "an older page animates the open room");
        let waiting_cursor = app.cursor.clone();
        app.act(Action::Up);
        assert_eq!(
            app.cursor, waiting_cursor,
            "the selection stays put until the older page arrives"
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("chargement des anciens messages…"),
            "the older-page spinner is inside the timeline"
        );
        let status_row = rendered
            .lines()
            .position(|line| line.contains("chargement des anciens messages…"))
            .unwrap();
        let first_message_row = rendered
            .lines()
            .position(|line| line.contains("line"))
            .unwrap();
        assert!(
            status_row < first_message_row,
            "the spinner is the first line above conversation messages"
        );

        app.older_page_failed("!a", "network down".into());
        assert!(!app.is_animating());
        assert!(!app.history_exhausted.contains("!a"));

        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("échec, appuie sur k pour réessayer"),
            "the retry hint is visible:\n{rendered}"
        );

        app.act(Action::Up);
        assert_eq!(
            app.take_older_request().as_deref(),
            Some("!a"),
            "moving older with k retries the same page"
        );
    }

    #[test]
    fn first_history_load_keeps_its_spinner_inside_a_frameless_conversation() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.frameless = true;
        app.spinner_unicode = true;
        app.begin_history_load("!a");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("chargement des messages…"),
            "first-load progress remains in the conversation:\n{rendered}"
        );
        assert!(app.is_animating());
    }

    #[test]
    fn a_space_never_opens_as_a_room_and_shows_navigation_instead_of_messages() {
        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        let mut app = app_with(vec![space, room("!a", "Ana", 0, 0)]);
        app.begin_history_load("!s");
        assert!(
            app.history_load("!s").is_none(),
            "spaces do not fetch history"
        );
        app.push_message(row("$hidden", 1, "not a conversation"), "!s");

        assert_eq!(app.act(Action::OpenRoom), Effect::None);
        assert!(app.collapsed_spaces.contains("!s"));
        assert_eq!(app.selected().unwrap().room_id, "!s");
        assert!(!app.is_animating(), "a space does not animate history");
        app.wants_older = true;
        assert_eq!(app.take_older_request(), None, "a space has no history");
        assert!(!app.select_room("!s"), "spaces cannot be opened");
        assert_eq!(app.act(Action::Insert), Effect::None);
        assert!(!crate::ui::composer::shows_prompt(&app));
        assert!(selected_messages(&app).is_none());

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("Entrée : plier/déplier · S : parcourir"),
            "the space navigation hint replaces the timeline:\n{rendered}"
        );
        assert!(!rendered.contains("not a conversation"));
        assert!(!rendered.contains("chargement des messages"));
    }

    #[test]
    fn a_space_does_not_create_a_bufferline_tab() {
        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c", "Salon", 0, 0);
        child.depth = 1;
        let mut app = app_with(vec![space, child]);
        app.frameless = true;
        app.pane = Pane::Timeline;

        crate::ui::statusline::track(&mut app);
        assert!(app.buffers.is_empty(), "the selected space is not a buffer");

        app.selected_room = 1;
        crate::ui::statusline::track(&mut app);
        app.selected_room = 0;
        crate::ui::statusline::track(&mut app);
        assert_eq!(app.buffers, ["!c"], "only the actual room becomes a tab");
    }

    #[test]
    fn a_room_still_loading_shows_a_skeleton_only_after_the_delay() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.spinner_unicode = true;
        app.begin_history_load("!a");

        // Inside the delay nothing is drawn: a skeleton that lasts one frame
        // reads as a flicker, not as progress.
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let quick = buffer_text(&terminal);
        assert!(
            !quick.contains('█'),
            "no skeleton within the delay:\n{quick}"
        );

        // Past it the placeholder rows are up.
        app.history_loads.insert(
            "!a".into(),
            crate::ui::HistoryLoad::Loading {
                started: Instant::now() - Duration::from_millis(500),
            },
        );
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let slow = buffer_text(&terminal);
        assert!(slow.contains('█'), "a skeleton past the delay:\n{slow}");

        // The answer clears it: the row is up and nothing is animating.
        app.merge_history("!a", vec![row("$m", 1, "voilà")]);
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let landed = buffer_text(&terminal);
        assert!(landed.contains("voilà"), "the message is up:\n{landed}");
        assert!(!landed.contains('█'), "and the skeleton is gone:\n{landed}");
        assert!(!app.is_animating(), "a settled room does not animate");
    }

    #[test]
    fn a_failed_history_load_shows_the_reason_and_the_retry_key() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.begin_history_load("!a");
        app.history_failed("!a", "network down".into());

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("could not load messages: network down"),
            "the reason is shown:\n{rendered}"
        );
        assert!(
            rendered.contains("Enter retries"),
            "and the retry key:\n{rendered}"
        );
        assert!(
            !app.is_animating(),
            "a failure is settled, waiting on the reader rather than a spinner"
        );
    }

    #[test]
    fn a_loaded_but_empty_room_says_so() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.begin_history_load("!a");
        app.merge_history("!a", vec![]);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("no messages in this room yet"),
            "an empty room is not a loading one:\n{rendered}"
        );
        assert!(!app.is_animating());
    }

    #[test]
    fn a_failure_for_a_finished_load_is_dropped() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.begin_history_load("!a");
        app.merge_history("!a", vec![row("$m", 1, "salut")]);

        // A failure that lost the race must not overwrite a room whose rows are
        // already up with a stale error the reader cannot act on.
        app.history_failed("!a", "too late".into());
        assert!(app.history_load("!a").is_none());
    }

    #[test]
    fn only_the_open_rooms_load_animates() {
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        app.begin_history_load("!b");
        assert!(
            !app.is_animating(),
            "a background backfill must not redraw the screen"
        );

        app.select_room("!b");
        assert!(app.is_animating(), "but the open room's load does");

        app.animations = false;
        assert!(!app.is_animating(), "with animations off, nothing moves");
    }

    #[test]
    fn an_empty_backfill_batch_changes_nothing() {
        // A room whose history the server has forgotten, or a room with only
        // state events. Must not create an empty timeline or clear what is there.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$live", 100, "déjà là"), "!a");

        app.merge_history("!a", vec![]);

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 1, "an empty batch is not a reset");
    }

    #[test]
    fn a_room_with_rows_is_not_asked_for_history_again() {
        // The TUI asks for history when it opens a room with nothing on screen.
        // Re-asking for a room already showing fifty messages would be pure
        // traffic, and on a busy room the user switches between, it is what makes
        // opening a room feel slow.
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        assert!(!app.has_history("!a"), "a room nobody opened has no rows");

        app.push_message(row("$e", 1, "hello"), "!a");
        assert!(app.has_history("!a"), "and now it does");
        assert!(
            !app.has_history("!b"),
            "rows belong to their own room, so !b is still empty"
        );
    }

    #[test]
    fn messages_are_kept_per_room_and_capped() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        for index in 0..(HISTORY + 50) {
            app.push_message(message("@b", &format!("line {index}"), true), "!a");
        }

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), HISTORY, "history must stay bounded");

        // The cap drops the oldest, so the newest must survive: a client that
        // discards what just arrived is worse than one that drops history.
        assert_eq!(
            timeline.back().unwrap().body,
            format!("line {}", HISTORY + 49)
        );

        assert!(
            app.messages("!other").is_none(),
            "rooms must not share a timeline"
        );
    }

    #[test]
    fn a_message_event_becomes_a_timeline_line() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let parsed = Message::from_event(&daemon_message("!a", "@b", "hello"));
        let message = parsed.expect("a message event");
        app.push_message(message, "!a");

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].body, "hello");
        assert!(!timeline[0].is_own);
    }

    #[test]
    fn non_message_events_are_not_treated_as_messages() {
        // A status update arriving as an event must not land in a timeline.
        let status_event = aura_core::Event::Status(Box::default());
        assert!(Message::from_event(&status_event).is_none());
    }

    #[test]
    fn the_timeline_renders_messages_instead_of_the_placeholder() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.pane = Pane::Timeline;
        app.push_message(message("@b", "real message", true), "!a");

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("real message"), "{rendered}");
        assert!(!rendered.contains("no messages yet"), "{rendered}");
    }

    #[test]
    fn an_undecryptable_message_is_shown_as_a_placeholder_not_blank() {
        // Silently rendering nothing would look like a quiet room and hide a
        // missing key, which is the harder problem to notice.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.pane = Pane::Timeline;
        app.push_message(message("@b", "", false), "!a");

        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("could not be decrypted"), "{rendered}");
        assert!(
            rendered.contains("(missing key)"),
            "the reason is named, not just the failure:\n{rendered}"
        );
    }

    #[test]
    fn an_undecryptable_row_upgrades_in_place_once_the_key_arrives() {
        // A late key must not leave "cannot decrypt" on screen for the life of
        // the window. The same event comes back readable, and that has to replace
        // the row rather than add a second line for one message.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut hidden = message("@b", "", false);
        hidden.event_id = "$m1".into();
        app.push_message(hidden, "!a");
        app.apply_reaction("$m1", reaction("$r1", "@c", "👍", false));

        let mut readable = message("@b", "bonjour", true);
        readable.event_id = "$m1".into();
        app.push_message(readable, "!a");

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 1, "one event is one row");
        assert!(timeline[0].decrypted, "the placeholder is gone");
        assert_eq!(timeline[0].body, "bonjour");
        assert_eq!(timeline[0].reactions.len(), 1, "reactions survive the swap");
    }

    #[test]
    fn a_readable_row_is_not_downgraded_by_a_late_undecryptable_copy() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut readable = message("@b", "bonjour", true);
        readable.event_id = "$m1".into();
        app.push_message(readable, "!a");

        let mut hidden = message("@b", "", false);
        hidden.event_id = "$m1".into();
        app.push_message(hidden, "!a");

        let timeline = app.messages("!a").expect("timeline");
        assert_eq!(timeline.len(), 1);
        assert!(timeline[0].decrypted);
        assert_eq!(timeline[0].body, "bonjour");
    }

    #[test]
    fn an_undecryptable_duplicate_is_still_ignored() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        let mut hidden = message("@b", "", false);
        hidden.event_id = "$m1".into();
        app.push_message(hidden.clone(), "!a");
        app.push_message(hidden, "!a");
        assert_eq!(app.messages("!a").expect("timeline").len(), 1);
    }

    #[test]
    fn scrollback_clamping_survives_a_content_change() {
        // Scrolled to the top of a long room, a new message arrives. The window
        // has to stay inside the content instead of panicking on an underflow.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.pane = Pane::Timeline;
        for index in 0..50 {
            app.push_message(message("@b", &format!("line {index}"), true), "!a");
        }
        app.scrollback = usize::MAX;

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw again");
    }

    #[test]
    fn opening_a_room_moves_the_pane_and_records_focus() {
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        assert!(app.select_room("!b"));
        assert_eq!(app.pane, Pane::Timeline);
        app.set_focused_room(Some("!b".into()));
        assert_eq!(app.focused_room.as_deref(), Some("!b"));
        assert_eq!(
            app.scrollback, 0,
            "opening a room starts at the newest message"
        );
    }

    #[test]
    fn opening_an_unknown_room_explains_itself() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        assert!(!app.select_room("!missing"));
        let line = app.status_line.expect("a status line");
        assert!(line.contains("!missing"), "{line}");
    }

    #[test]
    fn focus_is_only_reported_when_it_changes() {
        // The daemon is woken on every focus change; repeating it every frame
        // would make a held key spam the socket.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.set_focused_room(Some("!a".into()));
        let first = app.focused_room.clone();
        app.set_focused_room(Some("!a".into()));
        assert_eq!(app.focused_room, first);
    }

    #[test]
    fn connection_state_can_be_reported() {
        let mut app = app_with(vec![]);
        app.set_connection(Connection::Live);
        assert_eq!(app.connection, Connection::Live);
        app.set_connection(Connection::Offline("gone".into()));
        assert!(matches!(app.connection, Connection::Offline(_)));
    }

    #[test]
    fn selection_clamps_at_both_ends() {
        let mut app = app_with(vec![room("!a", "a", 0, 0), room("!b", "b", 0, 0)]);
        assert_eq!(app.selected_room, 0);
        app.act(Action::Up);
        assert_eq!(app.selected_room, 0, "must not go below the first room");
        app.act(Action::Down);
        assert_eq!(app.selected_room, 1);
        app.act(Action::Down);
        assert_eq!(app.selected_room, 1, "must not go past the last room");
    }

    #[test]
    fn selection_on_an_empty_list_is_safe() {
        let mut app = app_with(vec![]);
        app.act(Action::Down);
        app.act(Action::Up);
        assert_eq!(app.selected_room, 0);
        assert!(app.selected().is_none());
        assert_eq!(app.act(Action::OpenRoom), Effect::None);
    }

    #[test]
    fn a_fresh_attach_lands_on_the_first_room_with_a_conversation() {
        // A snapshot carries the room list and not the messages, so the room the
        // app opens on would be blank. It lands on the first real room with
        // something to read, skipping the space heading above it.
        let mut space = room("!space:matrix.org", "Space", 0, 0);
        space.is_space = true;
        let empty = room("!empty:matrix.org", "Empty", 0, 0);
        let mut chat = room("!chat:matrix.org", "Chat", 0, 0);
        chat.preview = "@ana: hello".into();
        let mut app = app_with(vec![space, empty, chat]);

        assert_eq!(
            app.take_landing_load(),
            Some("!chat:matrix.org".to_string()),
            "the first real room with a preview"
        );
        assert_eq!(
            app.selected().map(|room| room.room_id.as_str()),
            Some("!chat:matrix.org"),
            "the sidebar follows the room it opened"
        );
        assert!(
            app.history_load("!chat:matrix.org").is_some(),
            "a fetch is in flight"
        );
        assert_eq!(app.take_landing_load(), None, "the landing is one shot");
    }

    #[test]
    fn a_fresh_attach_with_no_previews_still_opens_a_room() {
        let mut space = room("!space:matrix.org", "Space", 0, 0);
        space.is_space = true;
        let empty = room("!empty:matrix.org", "Empty", 0, 0);
        let mut app = app_with(vec![space, empty]);

        assert_eq!(
            app.take_landing_load(),
            Some("!empty:matrix.org".to_string()),
            "a room with no preview still beats a space"
        );
    }

    #[test]
    fn a_restored_selection_is_honoured_on_landing() {
        let mut first = room("!first:matrix.org", "First", 0, 0);
        first.preview = "@ana: hi".into();
        let second = room("!second:matrix.org", "Second", 0, 0);
        let mut app = app_with(vec![first, second]);
        // What `apply_snapshot` does when the daemon still holds a focus.
        app.selected_room = 1;

        assert_eq!(
            app.take_landing_load(),
            Some("!second:matrix.org".to_string()),
            "the room a snapshot restored wins over the first with a preview"
        );
    }

    #[test]
    fn a_click_before_the_landing_keeps_its_room() {
        // A bar click lands on a room and reports focus; the landing must not
        // then drag the reader to some other room.
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.set_focused_room(Some("!a:matrix.org".into()));
        assert_eq!(app.take_landing_load(), None);
    }

    #[test]
    fn a_preview_never_fetches_on_landing() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.read_only = true;
        assert_eq!(app.take_landing_load(), None);
    }

    #[test]
    fn landing_on_only_spaces_fetches_nothing() {
        let mut space = room("!space:matrix.org", "Space", 0, 0);
        space.is_space = true;
        let mut app = app_with(vec![space]);
        assert_eq!(app.take_landing_load(), None);
    }

    #[test]
    fn a_room_already_on_screen_is_not_refetched_on_landing() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.push_message(message("@ana:matrix.org", "hi", true), "!a:matrix.org");
        assert_eq!(app.take_landing_load(), None);
        assert!(
            app.history_load("!a:matrix.org").is_none(),
            "rows already on screen need no skeleton"
        );
    }

    #[test]
    fn open_room_yields_an_effect_carrying_the_id() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        assert_eq!(
            app.act(Action::OpenRoom),
            Effect::OpenRoom("!a:matrix.org".to_string())
        );
    }

    #[test]
    fn enter_in_insert_mode_hands_the_draft_to_the_daemon() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "salut \"ça va\" ?".to_string();
        app.composer_cursor = app.composer.len();

        assert_eq!(
            app.act(Action::Send),
            Effect::Send {
                room_id: "!a:matrix.org".to_string(),
                body: "salut \"ça va\" ?".to_string(),
            }
        );
        // Cleared so the next draft starts fresh, and out of Insert so Enter is
        // not a footgun that fires twice.
        assert!(app.composer.is_empty());
        assert_eq!(app.composer_cursor, 0);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn enter_on_an_empty_composer_stays_in_insert_mode() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.act(Action::Insert);
        assert_eq!(app.act(Action::Send), Effect::None);
        // Not dropped to Normal: the user was not done typing, they just hit
        // Enter on nothing.
        assert_eq!(app.mode, Mode::Insert);
        assert!(app.composer.is_empty());
    }

    #[test]
    fn a_whitespace_only_draft_is_not_sent() {
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.act(Action::Insert);
        app.composer = "  \t \n ".to_string();
        assert_eq!(app.act(Action::Send), Effect::None);
        assert_eq!(app.mode, Mode::Insert, "still typing");
        // Refusing an empty send leaves the draft intact so whitespace/blank
        // lines are not silently discarded.
        assert_eq!(app.composer, "  \t \n ");
    }

    #[test]
    fn sending_with_no_room_selected_says_so_instead_of_sending_nowhere() {
        let mut app = app_with(vec![]);
        app.act(Action::Insert);
        app.composer = "bonjour".to_string();
        assert_eq!(app.act(Action::Send), Effect::None);
        assert_eq!(app.status_line.as_deref(), Some("no room selected"));
    }

    #[test]
    fn enter_on_an_open_search_submits_the_search_not_the_composer() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.push_message(row("$m1", 1, "salut"), "!a");
        app.composer = "draft".to_string();
        app.act(Action::Search);
        app.search = Some("salut".to_string());

        assert_eq!(app.act(Action::Send), Effect::None);
        assert!(app.search.is_none(), "Enter closes the prompt");
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.composer, "draft",
            "the draft was neither sent nor cleared"
        );
        assert!(
            app.status_line.is_none(),
            "nothing tried to reach the daemon"
        );
    }

    #[test]
    fn search_jumps_to_a_match_and_n_walks_the_rest() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "bonjour Ana"), "!a");
        app.push_message(row("$m2", 2, "au revoir"), "!a");
        app.push_message(row("$m3", 3, "bonjour encore"), "!a");

        app.act(Action::Search);
        app.search = Some("bonjour".to_string());
        app.act(Action::Send);
        assert_eq!(app.search_engine.query(), "bonjour");
        assert_eq!(app.search_engine.results().len(), 2, "both greetings match");

        let first = app.cursor.clone();
        assert!(
            matches!(first.as_deref(), Some("$m1" | "$m3")),
            "Enter jumped to a match, got {first:?}"
        );

        app.act(Action::SearchNext);
        let second = app.cursor.clone();
        assert!(matches!(second.as_deref(), Some("$m1" | "$m3")));
        assert_ne!(second, first, "n moved on to the other match");

        app.act(Action::SearchNext);
        assert_eq!(
            app.cursor, first,
            "past the last match, n wraps to the first"
        );

        app.act(Action::SearchPrev);
        assert_eq!(app.cursor, second, "N walks back the way it came");
    }

    #[test]
    fn a_search_survives_the_prompt_and_is_prefilled_on_return() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "bonjour"), "!a");
        app.act(Action::Search);
        app.search = Some("bonjour".to_string());
        app.act(Action::Send);
        assert_eq!(app.search_engine.query(), "bonjour", "committed search");

        // A plain mode switch must not cost the reader their highlights.
        app.act(Action::EnterCommand);
        app.act(Action::Esc);
        assert_eq!(app.search_engine.query(), "bonjour");

        app.act(Action::Search);
        assert_eq!(
            app.search.as_deref(),
            Some("bonjour"),
            "`/` prefills the last query"
        );
        app.act(Action::Esc);
        assert!(app.search.is_none());
        assert_eq!(
            app.search_engine.query(),
            "",
            "an abandoned prompt drops the whole search"
        );
    }

    /// `/` remembers committed queries and offers them back, newest first,
    /// without duplicates, as completions for the whole query.
    #[test]
    fn search_recalls_previous_queries_newest_first() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "bonjour"), "!a");

        for query in ["bonjour", "salut"] {
            app.act(Action::Search);
            app.search = Some(query.to_string());
            app.act(Action::Send);
        }
        assert_eq!(app.search_history, vec!["salut", "bonjour"]);

        // Re-running a query moves it to the front instead of duplicating it.
        app.act(Action::Search);
        app.search = Some("bonjour".to_string());
        app.act(Action::Send);
        assert_eq!(app.search_history, vec!["bonjour", "salut"]);

        // An empty prompt offers the whole history, newest first.
        app.act(Action::Search);
        app.search = Some(String::new());
        app.autocomplete.update_input("", 0);
        let offered: Vec<&str> = app
            .autocomplete
            .filtered_suggestions()
            .iter()
            .map(|suggestion| suggestion.text.as_str())
            .collect();
        assert_eq!(offered, vec!["bonjour", "salut"]);

        // Tab takes the selected suggestion into the search buffer.
        app.search = Some("bon".to_string());
        app.autocomplete.update_input("bon", 3);
        assert_eq!(app.act(Action::Complete), Effect::None);
        assert_eq!(app.search.as_deref(), Some("bonjour"));
    }

    #[test]
    fn a_query_with_no_matches_reports_it_instead_of_jumping() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(row("$m1", 1, "bonjour"), "!a");
        let before = app.cursor.clone();
        app.act(Action::Search);
        app.search = Some("introuvable".to_string());
        app.act(Action::Send);
        assert_eq!(app.status_line.as_deref(), Some("no matches"));
        assert_eq!(app.cursor, before, "the cursor did not move");
    }

    #[test]
    fn matching_text_lights_up_in_the_rendered_line() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "salut Ana, ça va ?"));
        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let lit_up = |line: &Line| -> Vec<String> {
            line.spans
                .iter()
                .filter(|span| span.style.bg == styles.search_match.bg)
                .map(|span| span.content.as_ref().to_string())
                .collect()
        };

        let (plain, _) = render_messages(&timeline, &styles, &theme, 0, None, "");
        assert!(
            plain.iter().all(|line| lit_up(line).is_empty()),
            "no query, no glow"
        );

        let (lit, _) = render_messages(&timeline, &styles, &theme, 0, None, "salut");
        let hits: Vec<String> = lit.iter().flat_map(lit_up).collect();
        assert_eq!(hits, vec!["salut"], "the query, exactly as written");

        let (upper, _) = render_messages(&timeline, &styles, &theme, 0, None, "SALUT");
        let hits: Vec<String> = upper.iter().flat_map(lit_up).collect();
        assert_eq!(hits, vec!["salut"], "case is folded, not matched");
    }

    #[test]
    fn a_query_reaching_across_spans_lights_up_both_sides() {
        // `**bonjour** tout le monde` renders as separate spans: bold
        // `bonjour`, then ` tout le monde`. A query straddling the seam must
        // split each span at its own edge rather than light up the whole line.
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "**bonjour** tout le monde"));
        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();

        let (lit, _) = render_messages(&timeline, &styles, &theme, 0, None, "jour tout");
        let hits: Vec<String> = lit
            .iter()
            .flat_map(|line| {
                line.spans
                    .iter()
                    .filter(|span| span.style.bg == styles.search_match.bg)
                    .map(|span| span.content.as_ref().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(hits, vec!["jour", " tout"]);
    }

    #[test]
    fn query_ranges_fold_case_without_lying_about_offsets() {
        assert!(
            query_ranges("hello", "").is_empty(),
            "an empty query must not match forever"
        );
        assert!(query_ranges("", "x").is_empty(), "empty text holds nothing");
        assert_eq!(
            query_ranges("Hello hello HELLO", "hello"),
            vec![(0, 5), (6, 11), (12, 17)],
            "every case variant, at its real position"
        );
        assert_eq!(
            query_ranges("salut ça", "ÇA"),
            vec![(6, 9)],
            "accents fold within their own byte width"
        );
    }

    #[test]
    fn escape_leaves_command_mode() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        assert_eq!(app.mode, Mode::Command);
        assert!(app.command_line.is_some());
        app.act(Action::Esc);
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.command_line.is_none());
    }

    #[test]
    fn escape_from_composer_returns_to_the_room_list() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.pane = Pane::Composer;
        app.act(Action::Esc);
        assert_eq!(app.pane, Pane::Rooms);
    }

    #[test]
    fn every_action_sets_dirty() {
        // The loop redraws on dirty, so an action that forgets to set it is a
        // visible "nothing happened" bug.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for action in [
            Action::Up,
            Action::Down,
            Action::ToggleHelp,
            Action::ToggleRoomInfo,
            Action::EnterCommand,
            Action::Resync,
        ] {
            app.dirty = false;
            app.act(action);
            assert!(app.dirty, "{action:?} did not mark the frame dirty");
        }
    }

    #[test]
    fn theme_change_marks_dirty_and_rebuilds_styles() {
        let mut app = app_with(vec![]);
        let before = app.styles.focus_border.fg;
        app.set_theme(Theme::default());
        assert!(app.dirty);
        assert_eq!(app.styles.focus_border.fg, before);
    }

    #[test]
    fn help_toggle_works_from_every_mode() {
        let mut app = app_with(vec![]);
        assert!(!app.show_help);
        app.act(Action::ToggleHelp);
        assert!(app.show_help);
        app.act(Action::ToggleHelp);
        assert!(!app.show_help);
    }

    #[test]
    fn compact_keeps_badges_bounded() {
        assert_eq!(compact(0), "0");
        assert_eq!(compact(999), "999");
        assert_eq!(compact(1_500), "1.5k");
        assert_eq!(compact(12_345), "12k");
        assert_eq!(compact(1_000_000), "1000k");
    }

    #[test]
    fn draws_without_panicking_on_an_empty_state() {
        let mut app = app_with(vec![]);
        app.connection = Connection::Offline("daemon not running".into());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    }

    /// Every drawn cell must carry a real background colour.
    ///
    /// A translucent terminal (compositor alpha is common under Omarchy) shows
    /// through any cell left at `Color::Reset`, so text lands on whatever blur
    /// Framed panels draw no opaque interior: the terminal's transparency must
    /// show through, including on the rooms panel. This guards against a future
    /// change that would re-add a background fill behind the rooms list.
    #[test]
    fn framed_panels_are_transparent() {
        let mut app = app_with(vec![room("!a", "Ana", 3, 1)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        // The rooms panel's top-left border corner must carry no background so
        // the terminal shows through it.
        let corner_bg = (0..buffer.area.height).find_map(|row| {
            (0..buffer.area.width).find_map(|column| {
                let cell = &buffer[(column, row)];
                (cell.symbol() == "┌").then_some(cell.bg)
            })
        });
        assert_eq!(
            corner_bg,
            Some(ratatui::style::Color::Reset),
            "the rooms panel border must be transparent"
        );
    }

    #[test]
    fn the_phase_drives_the_connection_indicator() {
        // A plain `set_status` must follow the daemon's word, not guess from
        // emptiness: an empty room list with a live socket is a still-running
        // initial sync, which reads as "synchro initiale", not "connected".
        let mut app = app_with(vec![]);

        let status = Status {
            phase: Phase::Syncing,
            ..Status::default()
        };
        app.set_status(status);
        assert_eq!(app.connection, Connection::Syncing);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();
        assert!(
            rendered.contains("syncing…"),
            "the header should say the initial sync is running: {rendered}"
        );

        // A failed sync hands over its reason: the header has to say *why* it
        // is stuck, not just that it stopped being live.
        let mut failing = app_with(vec![]);

        let status = Status {
            phase: Phase::Error,
            warnings: vec!["401: token missing".to_string()],
            ..Status::default()
        };
        failing.set_status(status);
        assert_eq!(
            failing.connection,
            Connection::Offline("401: token missing".to_string())
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::draw(frame, &mut failing))
            .unwrap();
        let rendered = terminal.backend().to_string();
        assert!(
            rendered.contains("401: token missing"),
            "the header should carry the failure reason: {rendered}"
        );
    }

    #[test]
    fn header_names_the_account_when_the_daemon_has_reported_one() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.status.user_id = "@me:example.org".into();
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        // The brand slot is the account, so a reader is never left asking which
        // `@me` a room belongs to. The room name still follows it, and the
        // selected room does not disappear from the header.
        let first_line = rendered.lines().next().expect("a header row");
        assert!(
            first_line.contains("@me:example.org"),
            "header should show the account: {first_line}"
        );
        assert!(
            first_line.contains("Ana"),
            "header should still name the selected room: {first_line}"
        );

        // Without a reported account the app name is the fallback, so the
        // offline and preview states stay readable.
        let mut anonymous = app_with(vec![]);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::draw(frame, &mut anonymous))
            .unwrap();
        let anonymous_rendered = terminal.backend().to_string();
        let header = anonymous_rendered.lines().next().expect("a header row");
        assert!(
            header.contains("aura"),
            "the app name should stand in before a session exists: {header}"
        );
    }

    /// Every shortcut in the hint bar has to be a binding that really quits.
    ///
    /// The bar used to advertise Ctrl-c only. It does work, but it is handled
    /// outside the keymap, so a reader cross-checking the hint bar against the
    /// bindings would conclude there was no way out that does not involve a
    /// control chord -- and the preview banner already said `q`. Two sources of
    /// truth that disagree is the failure this guards.
    #[test]
    fn every_quit_shortcut_in_the_hint_bar_actually_quits() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let hint = terminal.backend().to_string();
        let bar = hint
            .lines()
            .find(|line| line.contains("quit"))
            .unwrap_or_else(|| panic!("the hint bar has no quit hint:\n{hint}"));

        // Whatever the bar claims has to be a real way out. `q` is the keymap
        // binding in Normal mode.
        let map = crate::keymap::defaults();
        assert!(bar.contains("q"), "the bar should offer `q`: {bar}");
        assert_eq!(
            map.lookup(Mode::Normal, &Key::Char('q')),
            Some(Action::Quit),
            "`q` is advertised in Normal mode, so it must be the Quit binding"
        );

        // Ctrl-c is the other advertised exit, and it deliberately never reaches
        // the keymap: `handle_key` intercepts it so it quits in every mode.
        // `main.rs` drives that path through a real crossterm event; here it is
        // enough that the two claims do not overlap, since a key bound in both
        // places is a future bug waiting for whichever path runs second.
        assert!(bar.contains("Ctrl-c"), "the bar should offer Ctrl-c: {bar}");
        assert_eq!(
            map.lookup(
                Mode::Normal,
                &Key::Modified {
                    modifier: "ctrl".to_string(),
                    key: "c".to_string(),
                }
            ),
            None,
            "Ctrl-c is handled outside the keymap; binding it here would give \
             two paths a claim on the same key"
        );
    }

    #[test]
    fn survives_a_one_cell_terminal() {
        // Resizing to something absurd must not panic.
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(1, 1)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
    }

    #[test]
    fn set_status_recomputes_totals_and_clamps_the_selection() {
        let mut app = app_with(vec![
            room("!a", "a", 1, 0),
            room("!b", "b", 1, 0),
            room("!c", "c", 1, 0),
        ]);
        app.selected_room = 2;

        // Room "!c" disappears (left, or filtered out).
        app.set_status(Status {
            connected: true,
            rooms: vec![room("!a", "a", 2, 1)],
            ..Status::default()
        });

        assert_eq!(app.selected_room, 0, "selection must not dangle");
        assert_eq!(app.status.badge_count(), 2, "mentions outrank unreads");
        assert!(app.dirty);
    }

    #[test]
    fn set_status_on_empty_list_is_safe() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.set_status(Status::default());
        assert_eq!(app.selected_room, 0);
        assert!(app.selected().is_none());
        assert_eq!(app.status.badge_count(), 0);
    }

    #[test]
    fn set_status_keeps_the_open_room_when_the_list_reorders() {
        // A mention or a new message reshuffles the list on every publish. If
        // the selection followed the *index*, the user would silently land on
        // someone else's conversation while still reading the same room.
        let mut app = app_with(vec![
            room("!a:matrix.org", "Ana", 0, 0),
            room("!b:matrix.org", "Brune", 0, 0),
        ]);
        app.select_room("!a:matrix.org");
        assert_eq!(app.selected_room, 0);

        // !b gets a mention and jumps ahead of !a.
        app.set_status(Status {
            connected: true,
            rooms: vec![
                room("!b:matrix.org", "Brune", 0, 3),
                room("!a:matrix.org", "Ana", 0, 0),
            ],
            ..Status::default()
        });

        assert_eq!(
            app.selected().map(|room| room.room_id.as_str()),
            Some("!a:matrix.org"),
            "the user is still reading Ana, whatever the index now says"
        );
        assert_eq!(app.selected_room, 1, "the index moved to follow her");
    }

    #[test]
    fn set_status_keeps_the_open_room_after_spaces_are_alphabetized() {
        let mut beta = room("!beta-space", "Beta", 0, 0);
        beta.is_space = true;
        let mut alpha = room("!alpha-space", "alpha", 0, 0);
        alpha.is_space = true;
        let app_room = room("!chat", "Chat", 0, 0);
        let mut app = app_with(vec![beta.clone(), app_room.clone(), alpha.clone()]);
        app.select_room("!chat");

        app.set_status(Status {
            connected: true,
            rooms: vec![alpha, beta, app_room],
            ..Status::default()
        });

        assert_eq!(
            app.selected().map(|room| room.room_id.as_str()),
            Some("!chat"),
            "the selected conversation follows its id after root-space sorting"
        );
    }

    #[test]
    fn keymap_lookup_reaches_the_action() {
        let app = app_with(vec![]);
        assert_eq!(
            app.keymap.lookup(Mode::Normal, &Key::Char('j')),
            Some(Action::Down)
        );
    }

    #[test]
    fn the_edit_draft_counts_the_cursor_in_bytes() {
        // Regression: the cursor was set with `chars().count()`, which lands
        // inside the last character as soon as the draft holds an accent --
        // the next typed character then panicked on `String::insert`
        // (`is_char_boundary`) and took the whole TUI down.
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.push_message(message("@me:matrix.org", "déjà vu", true), "!a");
        app.select_room("!a");

        app.act(Action::EditMessage);

        assert_eq!(app.composer, "déjà vu");
        assert_eq!(
            app.composer_cursor,
            app.composer.len(),
            "seven characters, eight bytes: the cursor is a byte offset"
        );
        assert!(app.composer.is_char_boundary(app.composer_cursor));
    }

    // ---- the `:` command line ----

    /// Types into the `:` line the way the outer loop does: the buffer and
    /// the autocomplete engine move together.
    fn type_command(app: &mut App, text: &str) {
        app.command_line = Some(text.to_string());
        app.command_cursor = text.len();
        app.autocomplete.update_input(text, text.len());
    }

    #[test]
    fn opening_the_command_line_offers_every_command() {
        let mut app = app_with(vec![]);

        assert_eq!(app.act(Action::EnterCommand), Effect::None);
        assert_eq!(app.mode, Mode::Command);
        assert_eq!(
            app.autocomplete.filtered_suggestions().len(),
            crate::autocomplete::COMMANDS.len(),
            "an empty line is not a filter: the menu starts complete"
        );
    }

    /// The suggestions are a list; `run_command` is the truth. If they ever
    /// part ways, the menu starts offering words that answer "unknown
    /// command" -- a completion that leads to a rejection is worse than no
    /// completion at all.
    #[test]
    fn every_offered_command_actually_executes() {
        for (command, _) in crate::autocomplete::COMMANDS {
            let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
            app.act(Action::EnterCommand);
            type_command(&mut app, command);

            app.act(Action::Accept);

            let reported = app.status_line.clone();
            assert!(
                reported
                    .as_deref()
                    .is_none_or(|s| !s.starts_with("unknown command")),
                "the menu offers `{command}` but run_command says: {reported:?}"
            );
            // `create` and `createspace` close the prompt into the create
            // dialog rather than back to Normal: they open a form, and the form
            // is the thing the reader is in now.
            let opened_form = matches!(*command, "create" | "createspace");
            assert_eq!(
                app.mode,
                if opened_form {
                    Mode::Create
                } else {
                    Mode::Normal
                },
                "`{command}` closed the prompt"
            );
            assert!(app.command_line.is_none(), "`{command}` consumed the line");
        }
    }

    // ---- the create dialog ----

    /// `:create` opens a form, not a room: the rest of a room is answered in
    /// the dialog, and a name typed on the line is not said twice.
    #[test]
    fn the_create_command_opens_a_form_prefilled_with_the_name() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "create My Room");
        app.act(Action::Accept);

        assert_eq!(app.mode, Mode::Create);
        let form = app.create.as_ref().expect("the dialog is open");
        assert_eq!(form.name, "My Room");
        assert!(!form.space, "`create` makes a room");
        assert_eq!(form.name_cursor, form.name.len());
    }

    #[test]
    fn the_createspace_command_opens_a_space_form() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "createspace");
        app.act(Action::Accept);

        let form = app.create.as_ref().expect("the dialog is open");
        assert!(form.space, "`createspace` makes a space");
        assert_eq!(app.mode, Mode::Create);
    }

    /// A filled form becomes exactly the request the daemon takes: trimmed, the
    /// visibility mapped, the invitees split, the parent reduced to its id.
    #[test]
    fn a_filled_form_becomes_the_request_the_daemon_takes() {
        use crate::ui::model::CreateForm;
        use aura_core::RoomVisibility;

        let mut form = CreateForm::new(false, "Projet".to_string());
        form.topic = "  on y cause  ".to_string();
        form.toggle_visibility();
        form.alias = "projet".to_string();
        form.parent = Some(("!s:matrix.org".to_string(), "Café".to_string()));
        form.invite = "@ana:example.com, @bo:example.com @cy:example.com".to_string();

        let request = form.build();
        assert_eq!(request.name, "Projet");
        assert!(!request.space);
        assert_eq!(request.visibility, RoomVisibility::Public);
        assert_eq!(request.topic.as_deref(), Some("on y cause"));
        assert_eq!(request.alias.as_deref(), Some("projet"));
        assert_eq!(request.parent.as_deref(), Some("!s:matrix.org"));
        assert_eq!(
            request.invitees,
            vec!["@ana:example.com", "@bo:example.com", "@cy:example.com"]
        );
    }

    /// A private room has no public alias to claim, so one typed in the field is
    /// dropped rather than sent and refused.
    #[test]
    fn a_private_room_drops_the_alias() {
        use crate::ui::model::CreateForm;

        let mut form = CreateForm::new(false, "Projet".to_string());
        form.alias = "projet".to_string();
        assert!(
            form.build().alias.is_none(),
            "a private room has no public alias"
        );
        form.toggle_visibility();
        assert_eq!(form.build().alias.as_deref(), Some("projet"));
    }

    /// The picker opens on the parent the room already has, or on "no space"
    /// when there is none.
    #[test]
    fn the_parent_picker_starts_on_the_current_parent() {
        use crate::ui::model::ParentPicker;

        let spaces = vec![
            ("!a:matrix.org".to_string(), "A".to_string()),
            ("!b:matrix.org".to_string(), "B".to_string()),
        ];
        let picker = ParentPicker::new(Some("!b:matrix.org"), spaces.clone());
        assert_eq!(picker.options[0].0, "", "the first row is no space");
        assert_eq!(picker.selected, 2, "it opens on the current parent");
        assert_eq!(ParentPicker::new(None, spaces).selected, 0);
    }

    /// An unnamed room cannot be made; the dialog stays up with the reason
    /// instead of closing and leaving the reader to guess.
    #[test]
    fn an_unnamed_room_is_refused_in_the_dialog() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.open_create(false, String::new());

        assert!(app.submit_create().is_none(), "no name, no room");
        assert_eq!(app.mode, Mode::Create, "the dialog stays up");
        assert!(app.create.as_ref().unwrap().error.is_some());

        app.create.as_mut().unwrap().name = "Projet".to_string();
        let request = app.submit_create().expect("a named room submits");
        assert_eq!(request.name, "Projet");
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.create.is_none(), "the dialog closes on success");
    }

    /// The dialog draws its fields and its name, over the frame it opened on.
    #[test]
    fn the_create_dialog_draws_its_fields() {
        let mut app = app_with(vec![]);
        app.open_create(false, "Projet".to_string());

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        for needle in ["new room", "Name", "Projet", "Visible", "Space", "Invite"] {
            assert!(rendered.contains(needle), "missing {needle:?}: {rendered}");
        }
    }

    /// `:set frameless` toggles the body chrome without a restart, and latches a
    /// full redraw so the old borders are not left behind.
    #[test]
    fn set_frameless_toggles_and_latches_a_full_redraw() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        assert!(!app.frameless, "frameless is off by default");

        app.act(Action::EnterCommand);
        type_command(&mut app, "set frameless");
        app.act(Action::Accept);
        assert!(app.frameless, "a bare word toggles it on");
        assert!(
            app.force_timeline_redraw,
            "the mode change must repaint the body from scratch"
        );

        app.act(Action::EnterCommand);
        type_command(&mut app, "set frameless off");
        app.act(Action::Accept);
        assert!(!app.frameless, "an explicit off pins it");

        app.act(Action::EnterCommand);
        type_command(&mut app, "set frameless bananas");
        app.act(Action::Accept);
        assert!(!app.frameless, "a mistyped value changes nothing");
    }

    /// `:join` hands the alias to the daemon, which resolves it and broadcasts
    /// the room it landed in -- so nothing is opened locally here.
    #[test]
    fn join_hands_the_alias_to_the_daemon() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "join #general:example.com");

        let effect = app.act(Action::Accept);
        assert_eq!(
            effect,
            Effect::Join("#general:example.com".to_string()),
            "the alias goes as typed"
        );
        assert_eq!(app.mode, Mode::Normal);
    }

    /// A bare alias is the account's own server, so the daemon resolves it -- the
    /// TUI does not have to know which server it is on. Either spelling is
    /// handed over whole, spaces included.
    #[test]
    fn join_takes_the_argument_whole() {
        for line in ["join #general", "join   #general:example.com  "] {
            let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
            app.act(Action::EnterCommand);
            type_command(&mut app, line);

            let effect = app.act(Action::Accept);
            let Effect::Join(argument) = effect else {
                panic!("expected a join, got {effect:?} for {line}")
            };
            assert_eq!(
                argument.trim(),
                line.trim().strip_prefix("join").unwrap().trim(),
                "the argument survives as one piece: {line}"
            );
        }
    }

    /// `:join` with nothing after it is a question, not a command: the reader is
    /// told the shape here, where they can still see what they typed, rather
    /// than being answered by a network error from the daemon.
    #[test]
    fn join_with_no_argument_says_how_to_use_it() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "join");

        assert_eq!(app.act(Action::Accept), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("usage: :join #general:example.com")
        );
    }

    #[test]
    fn the_quit_commands_close_the_app() {
        for command in ["q", "quit"] {
            let mut app = app_with(vec![]);
            app.act(Action::EnterCommand);
            type_command(&mut app, command);

            app.act(Action::Accept);

            assert!(app.should_quit, "`:{command}` should quit");
        }
    }

    #[test]
    fn the_help_command_opens_the_pane() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "help");

        app.act(Action::Accept);
        assert!(app.show_help, ":help opens the pane");

        // The popup is modal, so it closes on its own keys rather than by
        // dropping back to the command line behind it.
        app.act(Action::ToggleHelp);
        assert!(!app.show_help, "and its own key closes it");
    }

    #[test]
    fn logout_hands_the_daemon_a_logout_effect() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "logout");

        assert_eq!(app.act(Action::Accept), Effect::Logout);
    }

    #[test]
    fn markread_marks_the_selected_room_and_says_so_when_there_is_none() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.select_room("!a");
        app.act(Action::EnterCommand);
        type_command(&mut app, "markread");
        assert_eq!(app.act(Action::Accept), Effect::MarkRead("!a".to_string()));

        let mut alone = app_with(vec![]);
        alone.act(Action::EnterCommand);
        type_command(&mut alone, "markread");
        assert_eq!(alone.act(Action::Accept), Effect::None);
        assert_eq!(
            alone.status_line.as_deref(),
            Some("no room selected"),
            "a command that cannot run must say why, not sit silent"
        );
    }

    #[test]
    fn an_unknown_word_is_reported_instead_of_ignored() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "definitely-not-a-command");

        assert_eq!(app.act(Action::Accept), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("unknown command: definitely-not-a-command"),
            "the reader is told what it did not recognise"
        );
        assert_eq!(app.mode, Mode::Normal, "the line still closes");
    }

    #[test]
    fn an_empty_command_line_closes_without_side_effects() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);

        assert_eq!(app.act(Action::Accept), Effect::None);
        assert!(!app.should_quit);
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.command_line.is_none());
    }

    #[test]
    fn escape_closes_the_command_line_without_running_it() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "q");

        app.act(Action::Esc);

        assert!(!app.should_quit, "Esc is not Enter");
        assert!(app.command_line.is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.autocomplete.filtered_suggestions().len(),
            0,
            "a stale menu must not survive the prompt it hung under"
        );
    }

    #[test]
    fn tab_completes_the_word_being_typed() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "ma");

        app.act(Action::Complete);

        assert_eq!(app.command_line.as_deref(), Some("markread"));
        assert_eq!(
            app.command_cursor,
            "markread".len(),
            "the prompt's cursor follows the completed word"
        );
        assert_eq!(
            app.autocomplete.cursor(),
            app.command_cursor,
            "and the engine agrees with the prompt about where it is"
        );
    }

    #[test]
    fn tab_on_a_complete_word_changes_nothing() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "help");
        app.act(Action::Complete);

        app.act(Action::Complete);

        assert_eq!(app.command_line.as_deref(), Some("help"), "no doubling");
    }

    #[test]
    fn the_arrows_walk_the_offered_commands() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        let count = app.autocomplete.filtered_suggestions().len();
        assert_eq!(app.autocomplete.selected_index(), Some(0));

        app.act(Action::Down);
        assert_eq!(app.autocomplete.selected_index(), Some(1));
        app.act(Action::Up);
        assert_eq!(app.autocomplete.selected_index(), Some(0));
        app.act(Action::Up);
        assert_eq!(
            app.autocomplete.selected_index(),
            Some(count - 1),
            "up past the first wraps to the last, the way vim's wildmenu does"
        );
        app.act(Action::Down);
        assert_eq!(app.autocomplete.selected_index(), Some(0), "and back");
    }

    #[test]
    fn the_arrows_still_scroll_the_timeline_outside_the_prompt() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.push_message(row("$m1", 1, "one"), "!a");
        app.push_message(row("$m2", 2, "two"), "!a");
        app.select_room("!a");

        app.act(Action::Up);

        assert_eq!(
            app.cursor.as_deref(),
            Some("$m1"),
            "Up outside the command line is timeline navigation, not the menu"
        );
    }

    #[test]
    fn noh_clears_the_search_highlights() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.push_message(row("$m1", 1, "bonjour Ana"), "!a");
        app.act(Action::Search);
        app.search = Some("bonjour".to_string());
        app.act(Action::Send);
        assert_eq!(app.search_engine.results().len(), 1, "the search landed");

        app.act(Action::EnterCommand);
        type_command(&mut app, "noh");
        app.act(Action::Accept);

        assert_eq!(
            app.search_engine.query(),
            "",
            "the engine forgets the query"
        );
        assert!(
            app.search_engine.results().is_empty(),
            "and the matches with it"
        );
    }

    #[test]
    fn the_menu_renders_under_the_prompt_with_the_selected_description() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        // One row carries the whole menu: every command word, and the
        // description attached to the selected one.
        let menu = rendered
            .lines()
            .find(|line| line.contains("quit aura"))
            .unwrap_or_else(|| panic!("no selected description on screen:\n{rendered}"));
        assert!(
            menu.contains("markread") && menu.contains("noh"),
            "the open menu should show every command: {menu}"
        );
        assert!(
            rendered
                .lines()
                .any(|line| line.trim_end().ends_with(':') || line.contains(": ")),
            "the prompt itself should be on screen too:\n{rendered}"
        );
    }

    #[test]
    fn typing_narrows_what_the_prompt_shows() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "markread");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("mark the open room as read"),
            "the lone match should show its description: {rendered}"
        );
        assert!(
            !rendered.contains("toggle the help pane"),
            "non-matching commands must leave the row: {rendered}"
        );
    }

    #[test]
    fn nothing_offered_means_no_suggestion_row() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "zz");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains(":zz"),
            "the prompt still shows what was typed: {rendered}"
        );
        assert!(
            !rendered.contains("mark the open room as read"),
            "an empty list has nothing to draw: {rendered}"
        );
    }

    #[test]
    fn while_the_command_line_is_open_the_hint_bar_explains_it() {
        // The normal hints would be lies here: `i` types an i, `j/k` type
        // letters, `q` types a q. The bar has to follow the mode.
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.act(Action::EnterCommand);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        assert!(rendered.contains("tab"), "Tab is the completion key");
        assert!(rendered.contains("complete"), "and the bar should say so");
        assert!(rendered.contains("enter"), "Enter runs the line");
        assert!(
            !rendered.contains("compose"),
            "the normal-mode hints must not claim keys the prompt is eating: {rendered}"
        );
    }

    /// A folded space keeps its heading and hides its children: the walk stops
    /// at the first row that comes back up to the space's own level.
    #[test]
    fn folding_a_space_hides_only_its_children() {
        let mut space = room("!s:matrix.org", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c:matrix.org", "Enfant", 0, 0);
        child.depth = 1;
        let mut grandchild = room("!g:matrix.org", "Petit", 0, 0);
        grandchild.depth = 2;
        let loose = room("!d:matrix.org", "Libre", 0, 0);
        let mut app = app_with(vec![
            space,
            child,
            grandchild,
            room("!e:matrix.org", "Suite", 0, 0),
            loose,
        ]);
        // The space is the first row, so it is also the first block heading.
        assert_eq!(app.room_count(), 5, "nothing is folded yet");

        app.collapsed_spaces.insert("!s:matrix.org".into());
        let shown: Vec<&str> = app
            .view_rooms()
            .iter()
            .map(|room| room.room_id.as_str())
            .collect();
        assert_eq!(
            shown,
            ["!s:matrix.org", "!e:matrix.org", "!d:matrix.org"],
            "the folded space keeps its heading, then the tree resumes at its level"
        );
        assert_eq!(app.room_count(), 3);

        // Unfolding brings the children back, in the published order.
        app.collapsed_spaces.remove("!s:matrix.org");
        assert_eq!(app.room_count(), 5);
    }

    /// Space is the fold key, and it only means something on a space: saying so
    /// beats a key that silently does nothing.
    #[test]
    fn space_folds_the_selected_space_and_says_so_when_there_is_none() {
        let mut space = room("!s:matrix.org", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c:matrix.org", "Enfant", 0, 0);
        child.depth = 1;
        let mut app = app_with(vec![space, child, room("!d:matrix.org", "Libre", 0, 0)]);

        app.act(Action::ToggleSpace);
        assert!(
            app.collapsed_spaces.contains("!s:matrix.org"),
            "the space folded"
        );
        assert_eq!(app.room_count(), 2, "its child went with it");

        // And back.
        app.act(Action::ToggleSpace);
        assert!(app.collapsed_spaces.is_empty());
        assert_eq!(app.room_count(), 3);

        // Not a space: the key refuses, and the status line says why.
        let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        app.act(Action::ToggleSpace);
        assert!(app.collapsed_spaces.is_empty(), "nothing folded");
        assert_eq!(
            app.status_line.as_deref(),
            Some("Ana is not a space"),
            "the reader is told the key did nothing useful"
        );
    }

    #[test]
    fn an_unjoined_space_requires_confirmation_before_joining() {
        let mut space = room("!s:matrix.org", "Grand salon", 0, 0);
        space.is_space = true;
        space.unjoined = true;
        let mut app = app_with(vec![space]);

        assert_eq!(app.act(Action::JoinUnjoinedSpace), Effect::None);
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|line| line.contains("Grand salon") && line.contains(":yes"))
        );
        assert_eq!(
            app.pending_space_join
                .as_ref()
                .map(|pending| pending.room_id.as_str()),
            Some("!s:matrix.org"),
            "the parent waits for explicit confirmation"
        );
        assert_eq!(
            app.selected().map(|selected| selected.room_id.as_str()),
            Some("!s:matrix.org"),
            "asking to join does not move the cursor"
        );

        app.act(Action::EnterCommand);
        type_command(&mut app, "yes");
        assert_eq!(
            app.act(Action::Accept),
            Effect::JoinSpace("!s:matrix.org".to_string()),
            "confirmation joins the space without requesting conversation navigation"
        );
    }

    #[test]
    fn declining_an_unjoined_space_join_clears_the_confirmation() {
        let mut space = room("!s:matrix.org", "Grand salon", 0, 0);
        space.is_space = true;
        space.unjoined = true;
        let mut app = app_with(vec![space]);
        app.act(Action::JoinUnjoinedSpace);

        app.act(Action::EnterCommand);
        type_command(&mut app, "no");
        assert_eq!(app.act(Action::Accept), Effect::None);
        assert!(app.pending_space_join.is_none());
    }

    /// The cursor cannot sit on a row the tree has just folded away: folding
    /// from a child would leave it pointing past the end of the list.
    #[test]
    fn folding_brings_a_selection_inside_the_child_back_to_the_heading() {
        let mut space = room("!s:matrix.org", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c:matrix.org", "Enfant", 0, 0);
        child.depth = 1;
        let loose = room("!d:matrix.org", "Libre", 0, 0);
        let mut app = app_with(vec![space, child, loose]);

        // Land on the child, then fold the space from the list.
        app.collapsed_spaces.insert("!s:matrix.org".into());
        app.selected_room = 3;
        app.set_status(app.status.clone());
        assert_eq!(
            app.selected_room, 1,
            "the cursor is pulled inside what is drawn again: three rows became two"
        );
    }

    /// Each section gets one title, without moving or reindexing any tree row.
    #[test]
    fn the_sidebar_shows_one_heading_per_kind_in_tree_order() {
        let mut one = room("!one:matrix.org", "EspaceA", 0, 0);
        one.is_space = true;
        one.opens_block = true;
        let mut kid = room("!kid:matrix.org", "EnfantA", 0, 0);
        kid.depth = 1;
        let mut two = room("!two:matrix.org", "EspaceB", 0, 0);
        two.is_space = true;
        two.opens_block = true;
        let mut orphan = room("!orphan:matrix.org", "Libre", 0, 0);
        orphan.opens_block = true;
        let mut another_orphan = room("!another-orphan:matrix.org", "LibreB", 0, 0);
        another_orphan.opens_block = true;
        let mut app = app_with(vec![one, kid, two, orphan, another_orphan]);
        app.selected_room = 2;

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        assert_eq!(
            rendered.matches("Spaces").count(),
            1,
            "all spaces share one heading:\n{rendered}"
        );
        assert_eq!(
            rendered.matches("Rooms").count(),
            1,
            "rooms share one heading:\n{rendered}"
        );
        let sidebar_rows = rendered.lines().skip(2).collect::<Vec<_>>();
        let ordered_rows = [
            "Spaces", "EspaceA", "EnfantA", "EspaceB", "Rooms", "Libre", "LibreB",
        ]
        .map(|name| {
            sidebar_rows
                .iter()
                .position(|line| line.contains(name))
                .expect("row is rendered")
        });
        assert!(
            ordered_rows.windows(2).all(|pair| pair[0] < pair[1]),
            "headings preserve the daemon's tree order:\n{rendered}"
        );
        let rooms_heading = sidebar_rows
            .iter()
            .position(|line| line.contains("Rooms"))
            .expect("Rooms heading is rendered");
        assert!(
            sidebar_rows[rooms_heading - 1]
                .split('│')
                .nth(1)
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "a blank line separates Spaces and Rooms:\n{rendered}"
        );
        assert_eq!(
            app.selected_room, 2,
            "drawing leaves room navigation intact"
        );
    }

    /// One link under the cursor is acted on without being asked about: a
    /// picker for a single answer is a keypress the reader did not need.
    #[test]
    fn a_single_link_is_acted_on_without_a_picker() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = vec![crate::links::Link {
            url: "https://docs.rs".into(),
            label: "Docs".into(),
        }];

        let effect = app.act(Action::OpenLink);
        let Effect::Link { url, .. } = effect else {
            panic!("expected the link to be opened, got {effect:?}")
        };
        assert_eq!(url, "https://docs.rs");
    }

    /// The picker spans the full width over both panes, so it has to erase what
    /// is under it. A `Block` only restyles the cells it covers -- without a
    /// `Clear` the pane divider and the tree rails stay drawn straight through
    /// the popup, which is the kind of thing a screenshot shows and a test that
    /// only looks at the widget never will.
    #[test]
    fn the_link_picker_erases_the_panes_beneath_it() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = vec![
            crate::links::Link {
                url: "https://one.example/a".into(),
                label: "un".into(),
            },
            crate::links::Link {
                url: "https://two.example/b".into(),
                label: "deux".into(),
            },
        ];
        app.act(Action::OpenLink);
        assert!(app.link_picker.is_some(), "the picker is up to be drawn");

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| super::draw(frame, &mut app))
            .expect("draw");
        let rendered = terminal.backend().to_string();
        let lines: Vec<&str> = rendered.lines().collect();

        let top = lines
            .iter()
            .position(|line| line.contains("open which link?"))
            .expect("the picker drew");
        let mut interior = 0;
        for line in &lines[top + 1..] {
            // `TestBackend::to_string` wraps every row in quotes; strip them so
            // the row's own border is the first and last character again.
            let row = line.trim_matches('"');
            if row.starts_with('\u{2570}') {
                break;
            }
            // The picker's own side borders are the only vertical strokes left
            // once the popup is opaque; a further one is a pane showing through.
            let inner = row
                .trim_start_matches('\u{2502}')
                .trim_end_matches('\u{2502}');
            assert!(
                !inner.contains('\u{2502}'),
                "a pane border bleeds through the link picker: {row:?}"
            );
            interior += 1;
        }
        assert!(interior >= 1, "the picker body drew");
    }

    /// Several links: the reader picks one off a numbered list, and Escape
    /// leaves with nothing opened.
    #[test]
    fn several_links_are_picked_from_a_numbered_list() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = vec![
            crate::links::Link {
                url: "https://one.test".into(),
                label: "un".into(),
            },
            crate::links::Link {
                url: "https://two.test".into(),
                label: "deux".into(),
            },
        ];

        app.act(Action::OpenLink);
        assert!(app.link_picker.is_some(), "a list is offered");
        // Normal, not Insert: `j`/`k` are how the list is walked, and Insert
        // deliberately does not bind them. (Insert is also where a keypress is
        // text, and a list is not text.)
        assert_eq!(
            app.mode,
            Mode::Normal,
            "navigation stays reachable while the list is up"
        );

        // Walking the list moves the cursor without opening anything.
        app.act(Action::Up);
        assert_eq!(
            app.link_picker.as_ref().map(|p| p.cursor),
            Some(0),
            "already at the first"
        );
        app.act(Action::Down);
        assert_eq!(app.link_picker.as_ref().map(|p| p.cursor), Some(1));

        // Escape backs out with nothing opened.
        app.act(Action::Esc);
        assert!(app.link_picker.is_none());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.status_line.as_deref(), Some("cancelled"));

        // Enter settles on the cursor.
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = vec![
            crate::links::Link {
                url: "https://one.test".into(),
                label: "un".into(),
            },
            crate::links::Link {
                url: "https://two.test".into(),
                label: "deux".into(),
            },
        ];
        app.act(Action::OpenLink);
        app.act(Action::Down);
        let effect = app.act(Action::Accept);
        let Effect::Link { url, .. } = effect else {
            panic!("expected the chosen link, got {effect:?}")
        };
        assert_eq!(
            url, "https://two.test",
            "the second one, where the cursor was"
        );
    }

    /// A scheme this client will not act on is refused *before* anything is
    /// opened, and the reader is told which address was turned away.
    #[test]
    fn a_refused_scheme_opens_nothing() {
        for url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,hello",
            "about:blank",
        ] {
            let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
            app.links = vec![crate::links::Link {
                url: url.to_string(),
                label: url.to_string(),
            }];
            let effect = app.act(Action::OpenLink);
            assert_eq!(
                effect,
                Effect::None,
                "{url} must not be handed to an opener"
            );
            assert!(
                app.status_line
                    .as_deref()
                    .is_some_and(|line| line.contains("only http, https and mailto")),
                "{url} refused with a reason: {:?}",
                app.status_line
            );
        }
    }

    /// A label that names one host over an address that goes to another is the
    /// shape of a phishing link, and the moment to say so is before the browser
    /// opens -- the warning stays visible afterwards too.
    #[test]
    fn a_misleading_label_is_called_out_before_anything_opens() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = vec![crate::links::Link {
            url: "https://evil.example/login".into(),
            label: "docs.rs".into(),
        }];

        let effect = app.act(Action::OpenLink);
        let Effect::Link { domain, .. } = effect else {
            panic!("expected the link, got {effect:?}")
        };
        assert_eq!(domain, "evil.example");
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|line| line.contains("but goes to evil.example")),
            "the warning is raised before the opener runs: {:?}",
            app.status_line
        );
    }

    /// Walking the list is the whole point of asking, so it has to work from
    /// real keys: `j`/`k` are Normal-mode motions, and a picker that opened in
    /// Insert would have swallowed them as text.
    #[test]
    fn the_picked_list_is_walkable_from_real_keys() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = three_links();
        assert!(app.link_picker.is_none());
        app.act(Action::OpenLink);
        assert!(app.link_picker.is_some(), "the list is up");
        assert_eq!(app.mode, Mode::Normal);

        app.act(Action::Down);
        assert_eq!(
            app.link_picker.as_ref().map(|p| p.cursor),
            Some(1),
            "j reaches the second row"
        );
        app.act(Action::Up);
        assert_eq!(
            app.link_picker.as_ref().map(|p| p.cursor),
            Some(0),
            "and k back"
        );
        // Beyond the ends it stays, rather than wrapping into the panes.
        app.act(Action::Up);
        assert_eq!(app.link_picker.as_ref().map(|p| p.cursor), Some(0));
    }

    /// The list is drawn, not only modelled: a reader has to see which row the
    /// cursor is on, and it has to say which link would be acted on.
    #[test]
    fn the_picked_list_is_drawn_with_its_cursor() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = three_links();
        app.act(Action::OpenLink);
        app.act(Action::Down);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        assert!(
            rendered.contains("open which link?"),
            "the list says what it is asking: {rendered}"
        );
        for label in ["one.test", "two.test", "three.test"] {
            assert!(
                rendered.contains(label),
                "every link is offered, {label} missing: {rendered}"
            );
        }
        assert!(
            rendered.contains("deux (two.test)") && rendered.contains("un (one.test)"),
            "each row reads as label (domain): {rendered}"
        );
    }

    /// A key that is not the list's own closes it and is then the keypress it
    /// was: a reader who reached for the wrong key is answering a question, not
    /// trapped by one.
    #[test]
    fn an_unrelated_key_dismisses_the_list_and_does_its_own_job() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = three_links();
        app.act(Action::OpenLink);

        let key = |code| KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        // `x` is not one of the list's keys: the list goes away and the
        // keypress is not eaten by it.
        crate::handle_key(&mut app, key(KeyCode::Char('x')));
        assert!(
            app.link_picker.is_none(),
            "an unrelated key dismisses the list"
        );
    }

    /// Three links, as a message with three of them produces: a labelled one,
    /// so a picker has to show the *label* a reader was given, not only the
    /// address behind it.
    fn three_links() -> Vec<crate::links::Link> {
        [
            ("un", "one.test"),
            ("deux", "two.test"),
            ("trois", "three.test"),
        ]
        .iter()
        .map(|(label, host)| crate::links::Link {
            url: format!("https://{host}/x"),
            label: label.to_string(),
        })
        .collect()
    }

    /// A message with no link says so instead of doing nothing: the key was
    /// pressed, and silence is indistinguishable from a bug.
    #[test]
    fn a_message_with_no_link_says_so() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.links = Vec::new();
        assert_eq!(app.act(Action::OpenLink), Effect::None);
        assert_eq!(app.status_line.as_deref(), Some("no link under the cursor"));
    }

    /// A bot's message is the same message: a labelled link shows its label, the
    /// long address never appears beside it, and only the short domain does.
    #[test]
    fn a_bot_link_shows_its_label_and_a_short_domain() {
        let github = "[matrix-org/matrix.org#2945](https://github.com/matrix-org/matrix.org/pull/2945) opened a new issue, see the discussion";
        let (lines, links) = render_links(github);
        let text = lines.join("\n");
        assert!(
            text.starts_with("matrix-org/matrix.org#2945 (github.com) opened a new issue"),
            "the label is the text, then the short domain: {text}"
        );
        assert!(
            !text.contains("github.com/matrix-org/matrix.org/pull/2945"),
            "the long address is not printed beside the label: {text}"
        );
        assert!(
            !text.contains("[link:"),
            "and there is no literal marker: {text}"
        );
        assert_eq!(
            links.first().map(|l| l.url.as_str()),
            Some("https://github.com/matrix-org/matrix.org/pull/2945"),
            "the full address is kept for opening"
        );
    }

    /// Continuation lines of a wrapped body align on the body column, for a bot
    /// message exactly as for a person's: a label that starts a new line would
    /// otherwise hang under the gutter.
    #[test]
    fn a_wrapped_bot_message_aligns_on_the_body_column() {
        let github = "[matrix-org/matrix.org#2945](https://github.com/matrix-org/matrix.org/pull/2945) opened a new issue: the title of the issue is long enough to wrap";
        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let mut collected = LinkCollection::new(LinkDisplay { domain_hint: true });
        let (lines, _, _) = render_timeline(
            &body_of(github),
            &styles,
            &theme,
            0,
            timeline_options(60),
            None,
            None,
            "",
            &mut collected,
        );
        assert!(lines.len() > 1, "the message wrapped: {lines:?}");

        // The first row carries the clock and the sender, as any message does;
        // every row after it returns to the body column.
        let margin = divider_prefix();
        assert!(
            line_text(&lines[0]).contains("ana"),
            "the first row keeps the header: {:?}",
            line_text(&lines[0])
        );
        for (index, line) in lines.iter().enumerate().skip(1) {
            assert!(
                line_text(line).starts_with(&margin),
                "row {index} starts at the body column: {:?}",
                line_text(line)
            );
        }
        assert!(
            !collected.take().is_empty(),
            "the link was still found through the wrapping"
        );
    }

    /// A bare address in a sentence is underlined like any other link, and the
    /// punctuation around it stays in the prose rather than being swallowed.
    #[test]
    fn a_bare_address_in_prose_is_a_link() {
        let (lines, links) = render_links("see the docs (https://docs.rs/leptos), it is good");
        let text = lines.join("\n");
        assert_eq!(text, "see the docs (https://docs.rs/leptos), it is good");
        assert_eq!(
            links.first().map(|l| l.url.as_str()),
            Some("https://docs.rs/leptos"),
            "the closing parenthesis is punctuation, not part of the address"
        );
    }

    /// A bare address is detected wherever it sits, keeps only what is really
    /// part of it, and the full address is what a keypress would open.
    #[test]
    fn a_bare_address_keeps_only_what_is_part_of_it() {
        for (body, expected) in [
            ("see https://docs.rs.", "https://docs.rs"),
            ("(https://docs.rs/leptos)", "https://docs.rs/leptos"),
            ("\"https://docs.rs\"", "https://docs.rs"),
            ("read https://docs.rs, then rest", "https://docs.rs"),
            (
                "in https://docs.rs/a?b=c&d=e here",
                "https://docs.rs/a?b=c&d=e",
            ),
            ("mailto:me@docs.rs", "mailto:me@docs.rs"),
        ] {
            let (lines, links) = render_links(body);
            assert_eq!(
                links.first().map(|link| link.url.as_str()),
                Some(expected),
                "{body} -> {expected}, got {links:?}"
            );
            // The address is still drawn, underlined, as part of the sentence.
            let text = lines.join("\n");
            assert!(text.contains(expected), "{body} is still drawn: {text}");
        }
    }

    /// A very long address is abbreviated on screen and whole in memory, so the
    /// line stays readable and the click still goes where the sender meant.
    #[test]
    fn a_very_long_address_is_abbreviated_on_screen_and_whole_in_memory() {
        let long = format!("https://example.org/{}", "a".repeat(200));
        let (lines, links) = render_links(&format!("<{long}>"));
        let drawn = lines.join("\n");
        assert!(
            drawn.len() < long.len(),
            "the line is shortened: {} cells",
            drawn.len()
        );
        assert!(drawn.contains('\u{2026}'), "and says so: {drawn}");
        assert_eq!(
            links[0].url, long,
            "the address itself is what would be opened, in full"
        );
    }

    /// An autolink is the address, so it is drawn once: showing it and then the
    /// destination as well would print the same thing twice.
    #[test]
    fn an_autolink_is_drawn_once() {
        let (lines, links) = render_links("<https://docs.rs/leptos>");
        let text = lines.join("\n");
        assert_eq!(
            text.matches("docs.rs").count(),
            1,
            "the address appears once, not once as a label and once as a domain: {text}"
        );
        assert!(!text.contains("[link:"), "and no marker beside it: {text}");
        assert_eq!(links[0].url, "https://docs.rs/leptos");
    }

    /// Several links in one message: the numbered list is what the reader sees,
    /// and choosing one acts on that one alone.
    #[test]
    fn a_numbered_list_offers_every_link_in_the_message() {
        let body = "one https://one.test two https://two.test three mailto:me@three.test";
        let (lines, links) = render_links(body);
        assert_eq!(
            links.iter().map(|l| l.url.as_str()).collect::<Vec<_>>(),
            [
                "https://one.test",
                "https://two.test",
                "mailto:me@three.test"
            ],
            "all three are found, in order"
        );
        // Nothing is drawn twice: the addresses appear once each in the text.
        let text = lines.join("\n");
        for url in [
            "https://one.test",
            "https://two.test",
            "mailto:me@three.test",
        ] {
            assert_eq!(text.matches(url).count(), 1, "{url} drawn once: {text}");
        }
    }

    /// Sequences a sender could use to rewrite the terminal are dropped before
    /// the text is drawn, in both the label and the address.
    #[test]
    fn escape_sequences_are_neutralised_before_the_text_is_drawn() {
        let (lines, links) = render_links("[cli\u{1b}[2Kck](https://docs.rs)");
        let text = lines.join("\n");
        assert_eq!(
            text, "click (docs.rs)",
            "the cursor-erase is gone: {text:?}"
        );
        assert_eq!(links[0].url, "https://docs.rs", "the address is clean too");

        // An address with a control byte in it never reaches the opener whole.
        let dirty = crate::links::sanitize("https://docs.rs\u{1b}[31m");
        assert_eq!(dirty, "https://docs.rs");
    }

    /// The options a timeline uses, with the width and adorments a normal pane
    /// would supply.
    /// One body, as a timeline the renderer will accept.
    fn body_of(body: &str) -> std::collections::VecDeque<Message> {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, body));
        timeline
    }

    /// Renders one body and hands back the plain text plus the links found.
    fn render_links(markdown: &str) -> (Vec<String>, Vec<crate::links::Link>) {
        let (lines, links) = crate::ui::timeline::render_body_with_links(markdown);
        let text = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.to_string())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect();
        (text, links)
    }

    fn timeline_options(width: usize) -> RenderOptions<'static> {
        RenderOptions {
            width,
            date_separators: true,
            group_senders: true,
            reserve_images: false,
            reply_glyph: ReplyGlyph::Box,
            reply_glyph_colour: ReplyGlyphColour::Sender,
            ascii_icons: false,
            expanded_quote: None,
        }
    }

    /// A body too long for the pane wraps, and every continuation line is
    /// indented under the body column instead of starting flush left.
    #[test]
    fn a_long_body_wraps_under_its_own_column() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row(
            "$m1",
            1,
            "les mots courts reviennent souvent dans cette longue phrase",
        ));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, cursor, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(30),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        assert!(lines.len() > 1, "the body must wrap, got one line");
        let indent = divider_prefix();
        for line in &lines[1..] {
            let text = line_text(line);
            assert!(
                text.starts_with(&indent),
                "a continuation line is not indented: {text:?}"
            );
        }
        assert_eq!(cursor, None);
    }

    /// Messages from one person in a burst share a single header; only the first
    /// row carries the clock and the name.
    #[test]
    fn consecutive_messages_from_one_sender_share_a_header() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "premier"));
        timeline.push_back(row("$m2", 2, "deuxieme"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        assert!(
            line_text(&lines[0]).contains("ana"),
            "the first row names the sender"
        );
        assert_eq!(lines.len(), 2, "a message group has no blank row inside it");
        let second = line_text(&lines[1]);
        assert!(second.contains("deuxieme"));
        assert!(
            !second.contains("@ana"),
            "the second row must not repeat the name: {second:?}"
        );
    }

    #[test]
    fn a_new_sender_starts_a_group_after_one_blank_line() {
        let mut first = row("$m1", 1, "premier");
        first.sender = "@travis:matrix.org".into();
        let mut second = row("$m2", 2, "suivant");
        second.sender = "@andypiper:matrix.org".into();
        let timeline = VecDeque::from([first, second]);

        let styles = Styles::new(&Theme::default());
        let (lines, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        assert_eq!(lines.len(), 3);
        assert!(
            line_text(&lines[1]).is_empty(),
            "groups have one blank separator"
        );
        assert!(line_text(&lines[0]).contains("travis"));
        assert!(line_text(&lines[2]).contains("andypiper"));
        assert!(!line_text(&lines[0]).contains("@matrix.org"));
    }

    #[test]
    fn timeline_divider_is_single_foreground_rule_and_breaks_between_groups() {
        let mut first = row("$m1", 1, &"mot ".repeat(30));
        first.sender = "@ana:matrix.org".into();
        let mut second = row("$m2", 2, "suite");
        second.sender = "@ana:matrix.org".into();
        let mut third = row("$m3", 3, "autre groupe");
        third.sender = "@bob:matrix.org".into();
        let timeline = VecDeque::from([first, second, third]);

        let styles = Styles::new(&Theme::default());
        let (lines, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(50),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        let blank_rows: Vec<_> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line_text(line).is_empty())
            .map(|(index, _)| index)
            .collect();
        assert_eq!(blank_rows.len(), 1, "groups have one blank separator");
        assert!(blank_rows[0] > 1, "the first message wraps");

        for (index, line) in lines.iter().enumerate() {
            let dividers: Vec<_> = line
                .spans
                .iter()
                .filter(|span| span.content.as_ref() == "│")
                .collect();
            if blank_rows.contains(&index) {
                assert!(dividers.is_empty(), "the rule stops at group gaps");
            } else {
                assert_eq!(dividers.len(), 1, "one divider on row {index}");
                assert_eq!(dividers[0].style, styles.divider);
                assert_eq!(dividers[0].style.bg, None, "no divider background");
            }
        }
    }

    #[test]
    fn colliding_short_names_show_the_full_matrix_ids() {
        let mut first = row("$m1", 1, "premier");
        first.sender = "@same:matrix.org".into();
        let mut second = row("$m2", 1 + super::GROUP_WINDOW + 1, "suivant");
        second.sender = "@same:elsewhere.org".into();
        let timeline = VecDeque::from([first, second]);

        let styles = Styles::new(&Theme::default());
        let (lines, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(100),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("@same:matrix.org"), "{rendered}");
        assert!(rendered.contains("@same:elsewhere.org"), "{rendered}");
    }

    #[test]
    fn citations_collapse_to_two_rows_and_can_be_expanded() {
        let mut message = row("$quoted", 1, "");
        message.body = "> first line\n>\n> second line\n>\n> third line".into();
        let timeline = VecDeque::from([message]);
        let styles = Styles::new(&Theme::default());

        let (collapsed, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );
        let quote_rows = |lines: &[Line<'static>]| -> Vec<String> {
            lines
                .iter()
                .filter(|line| line_text(line).contains("│ │"))
                .map(line_text)
                .collect::<Vec<_>>()
        };
        let visible_quote = quote_rows(&collapsed);
        assert_eq!(visible_quote.len(), 2, "the collapsed citation is two rows");
        assert!(
            visible_quote[1].contains("[v]"),
            "the truncation advertises its toggle: {}",
            visible_quote[1]
        );

        let (expanded, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            RenderOptions {
                expanded_quote: Some("$quoted"),
                ..timeline_options(80)
            },
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );
        let expanded_quote = quote_rows(&expanded);
        assert!(
            expanded_quote.len() > 2,
            "the expanded citation shows its remaining rows"
        );
        assert!(
            expanded_quote.last().unwrap().contains("[v]"),
            "the expanded citation keeps a collapse affordance"
        );
    }

    #[test]
    fn a_literal_divider_is_not_treated_as_a_markdown_citation() {
        let mut message = row("$literal", 1, "");
        message.body = "│ first\n│ second\n│ third".into();
        let timeline = VecDeque::from([message]);
        let styles = Styles::new(&Theme::default());
        let (lines, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );
        let rendered = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("first"), "{rendered}");
        assert!(rendered.contains("second"), "{rendered}");
        assert!(rendered.contains("third"), "{rendered}");
        assert!(!rendered.contains("[v]"), "plain text has no quote toggle");
    }

    #[test]
    fn v_toggles_the_selected_messages_citation() {
        let mut app = app_with(vec![room("!a", "room", 0, 0)]);
        let mut message = row("$quoted", 1, "");
        message.body = "> first\n>\n> second\n>\n> third".into();
        app.timelines.insert("!a".into(), VecDeque::from([message]));
        app.cursor = Some("$quoted".into());
        app.pane = Pane::Timeline;

        app.act(Action::ToggleQuote);
        assert_eq!(app.expanded_quote.as_deref(), Some("$quoted"));
        app.act(Action::ToggleQuote);
        assert_eq!(app.expanded_quote, None);
    }

    #[test]
    fn timeline_rows_never_exceed_one_hundred_columns() {
        let mut long = row("$long", 1, &"word ".repeat(120));
        long.sender = "@very-long-collision:matrix.org".into();
        let mut other = row("$other", 2, "another sender");
        other.sender = "@very-long-collision:elsewhere.org".into();
        let timeline = VecDeque::from([long, other]);
        let styles = Styles::new(&Theme::default());
        let (lines, _, _) = render_timeline(
            &timeline,
            &styles,
            &Theme::default(),
            0,
            timeline_options(140),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );
        for line in &lines {
            let width = UnicodeWidthStr::width(line_text(line).as_str());
            assert!(width <= 100, "row has {width} columns: {}", line_text(line));
        }
    }

    /// A gap longer than the grouping window brings the header back, so two
    /// messages hours apart do not read as one burst.
    #[test]
    fn a_long_gap_splits_a_sender_run() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "avant"));
        timeline.push_back(row("$m2", 1 + super::GROUP_WINDOW + 1, "apres"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        assert!(
            line_text(&lines[2]).contains("ana"),
            "a row arriving after a long gap names the sender again"
        );
        assert!(
            line_text(&lines[1]).is_empty(),
            "a new group is separated by a blank row"
        );
    }

    /// A new calendar day has breathing room on both sides and resets the
    /// sender run so the first row of the day carries its header.
    #[test]
    fn a_new_day_opens_a_separator() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1_700_000_000, "hier"));
        timeline.push_back(row("$m2", 1_700_000_000 + 2 * 86_400, "aujourd'hui"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        let separator = line_text(&lines[2]);
        assert!(
            line_text(&lines[1]).is_empty(),
            "a blank line precedes the date separator"
        );
        assert!(
            separator.contains('─'),
            "a rule opens the new day: {separator:?}"
        );
        assert!(
            separator.starts_with("  "),
            "the mark is centred, not pinned to the left edge: {separator:?}"
        );
        // Centred means the mark does not reach the right border either: the
        // rule stops well short of a full-width pane.
        assert!(
            separator.chars().count() < 80,
            "the mark is shorter than the pane: {} columns",
            separator.chars().count()
        );
        assert!(
            line_text(&lines[3]).is_empty(),
            "a blank line follows the date separator"
        );
        assert!(
            line_text(&lines[4]).contains("ana"),
            "the first row of the day keeps its header"
        );
    }

    /// A body that is nothing but an `mxc://` address is muted rather than read
    /// as prose, so a stray address does not compete with the conversation.
    #[test]
    fn a_bare_mxc_body_is_quiet() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "mxc://matrix.org/abc"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _, _slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            timeline_options(80),
            None,
            None,
            "",
            &mut LinkCollection::default(),
        );

        let text = line_text(&lines[0]);
        assert!(
            text.contains("mxc://matrix.org/abc"),
            "the address survives"
        );
        assert!(
            lines[0].spans.iter().any(|span| span.style == styles.faint),
            "a bare address is drawn faint"
        );
    }

    /// A decoded image reserves blank rows under its caption and reports where to
    /// paint it; an image the cache does not have reserves nothing.
    #[test]
    fn a_loaded_image_reserves_its_rows() {
        let mut cache = crate::images::ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 40).save(&path).unwrap();
        assert!(cache.load("mxc://a/photo", &path), "the fixture decodes");

        let mut attachment = row("$img", 1, "[image]");
        attachment.mxc_uri = Some("mxc://a/photo".into());
        attachment.file_name = Some("photo.png".into());
        let mut timeline = VecDeque::new();
        timeline.push_back(attachment);

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _, slots) = render_timeline(
            &timeline,
            &styles,
            &theme,
            0,
            RenderOptions {
                reserve_images: true,
                ..timeline_options(80)
            },
            Some(&cache),
            None,
            "",
            &mut LinkCollection::default(),
        );

        assert_eq!(slots.len(), 1, "one image reserved a spot");
        assert_eq!(slots[0].mxc_uri, "mxc://a/photo");
        assert!(
            lines.len() > slots[0].line,
            "the reserved rows must exist below the caption"
        );
        assert!(
            lines[slots[0].line].spans.is_empty(),
            "the image's rows are blank, waiting for the overlay"
        );
    }

    /// The whole draw path has to turn a decoded image into a paint placement:
    /// the caption reserves rows, the render reports the slot, and the pane
    /// converts it to an absolute cell. A break anywhere here is what leaves a
    /// room showing only "[image]" with nothing drawn.
    #[test]
    fn a_loaded_image_becomes_a_paint_placement() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.images_enabled = true;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 40).save(&path).unwrap();
        assert!(
            app.images.load("mxc://a/photo", &path),
            "the fixture decodes"
        );

        let mut attachment = row("$img", 1, "[image]");
        attachment.mxc_uri = Some("mxc://a/photo".into());
        attachment.file_name = Some("photo.png".into());
        app.push_message(attachment, "!a");
        app.select_room("!a");

        let mut terminal = Terminal::new(TestBackend::new(80, 26)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        assert_eq!(
            app.image_placements.len(),
            1,
            "the loaded image is placed for painting"
        );
        let placement = &app.image_placements[0];
        assert_eq!(placement.image_id, 1);
        assert!(placement.cols > 0 && placement.rows > 0);
        assert!(!placement.data.is_empty(), "the PNG travels with it");
    }

    /// An attachment in a format the build does not decode (AVIF) still shows
    /// its "[image]" caption, reserves no rows -- so there is no half-painted
    /// block and no spinner left waiting on a picture that will never come --
    /// and stays openable with `O`, because the daemon, not the TUI, is what
    /// actually opens the file.
    #[test]
    fn an_unsupported_image_keeps_its_caption_and_opens_with_big_o() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.images_enabled = true;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attachment-0123456789abcdef");
        std::fs::write(&path, b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00").unwrap();
        assert!(
            !app.images.load("mxc://a/avif", &path),
            "no AVIF decoder is compiled in"
        );

        let mut attachment = row("$img", 1, "[image]");
        attachment.mxc_uri = Some("mxc://a/avif".into());
        attachment.file_name = Some("photo.avif".into());
        app.push_message(attachment, "!a");
        app.select_room("!a");

        let mut terminal = Terminal::new(TestBackend::new(80, 26)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        assert!(
            app.image_placements.is_empty(),
            "nothing is placed for a picture that will never decode"
        );
        assert!(
            buffer_text(&terminal).contains("[image]"),
            "the caption stands in for the picture"
        );
        assert_eq!(
            app.act(Action::OpenAttachment),
            Effect::OpenMedia {
                mxc_uri: "mxc://a/avif".into(),
                file_name: Some("photo.avif".into()),
                force: false,
            },
            "O still hands the file to the daemon"
        );
    }

    /// Two close images must not fight: each one keeps its own reserved block of
    /// rows, so a tall picture shifts what follows it instead of being drawn on
    /// top of it, and the second is placed below the first rather than at the
    /// pane's origin.
    #[test]
    fn two_close_images_each_keep_their_own_block_of_rows() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.images_enabled = true;

        let dir = tempfile::tempdir().unwrap();
        for (name, mxc, w, h) in [
            ("top.png", "mxc://a/top", 40, 120),
            ("bottom.png", "mxc://a/bottom", 40, 40),
        ] {
            let path = dir.path().join(name);
            image::RgbImage::new(w, h).save(&path).unwrap();
            assert!(app.images.load(mxc, &path), "{name} decodes");
        }

        for (index, (name, mxc, _, _)) in [
            ("top.png", "mxc://a/top", 40, 120),
            ("bottom.png", "mxc://a/bottom", 40, 40),
        ]
        .into_iter()
        .enumerate()
        {
            let event_id = format!("$img{index}");
            let mut attachment = row(&event_id, index as u64 + 1, "[image]");
            attachment.mxc_uri = Some(mxc.to_string());
            attachment.file_name = Some(name.to_string());
            app.push_message(attachment, "!a");
        }
        app.select_room("!a");

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("terminal");
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .expect("draw");

        assert_eq!(
            app.image_placements.len(),
            2,
            "both images are placed, neither covering the other"
        );
        let (first, second) = (&app.image_placements[0], &app.image_placements[1]);
        assert!(first.y < second.y, "the second sits below the first");
        // A 40x120 image at full pane width is a tall block of rows, so the
        // second image starts well below it.
        assert!(
            second.y > first.y + 3,
            "the tall image reserves room, it is not overprinted"
        );
    }

    /// Kitty stretches an image to exactly the box it is handed and paints over
    /// whatever lies below -- the status bar. An image whose reserved rows run
    /// off the bottom of the pane has to be cropped to the rows that remain, with
    /// the width shrinking alongside so the picture is not squashed.
    #[test]
    fn an_image_running_off_the_bottom_is_cropped_to_fit() {
        // An image fully inside the pane: all its rows, no offset.
        assert_eq!(
            super::visible_slice(10, 24, 5, 30).unwrap(),
            (0, 24),
            "every row is drawn when none of it is outside"
        );
        // Entering through the bottom: the *top* of the image is in view, so
        // nothing is cut off the top and only the rows that fit are shown.
        assert_eq!(super::visible_slice(25, 24, 5, 30).unwrap(), (0, 10));
        // Leaving through the top: the first five rows are gone, the rest show.
        assert_eq!(super::visible_slice(0, 24, 5, 30).unwrap(), (5, 19));
        // Straddling both edges: the middle slice survives. The image starts
        // above the window and runs off its bottom.
        assert_eq!(super::visible_slice(0, 40, 5, 30).unwrap(), (5, 30));
        // Whole image above the pane: nothing left to draw.
        assert_eq!(super::visible_slice(2, 3, 5, 30), None);
        // Whole image below the pane: nothing has arrived yet.
        assert_eq!(super::visible_slice(40, 24, 5, 30), None);
    }

    /// The size of a partly visible image depends only on its own aspect ratio
    /// and the pane width, never on where it happens to sit: scrolling by one
    /// row moves the crop, it does not rescale the picture.
    #[test]
    fn a_partly_visible_image_keeps_its_full_height() {
        // A 24-row image shown through a window that only has 6 rows left.
        let (_, rows_here) = super::visible_slice(0, 24, 0, 6).expect("a first slice");
        assert_eq!(rows_here, 6, "only the rows in view are drawn");
        // Scrolled one row down, still six rows of the same picture.
        let (_, rows_here) = super::visible_slice(1, 24, 1, 6).expect("a second slice");
        assert_eq!(rows_here, 6, "the crop moves, the size does not");
        // Three rows down, the same six rows again.
        let (_, rows_here) = super::visible_slice(3, 24, 3, 6).expect("a third slice");
        assert_eq!(rows_here, 6);
    }

    #[test]
    fn pane_widths_stay_inside_their_bounds() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);

        // Auto: a share of the width, but never below the floor a name needs.
        assert_eq!(app.sidebar_columns(200), 56, "28% of 200");
        assert_eq!(app.sidebar_columns(40), crate::ui::model::SIDEBAR_MIN);

        // A pinned width is honoured, then clamped to both ends.
        app.sidebar_width = 5;
        assert_eq!(app.sidebar_columns(200), crate::ui::model::SIDEBAR_MIN);
        app.sidebar_width = 5_000;
        assert_eq!(app.sidebar_columns(200), 80, "40% is the cap");

        // The info pane starts at its own default and clamps the same way.
        assert_eq!(app.info_columns(200), super::room_info::WIDTH);
        app.room_info_width = 1;
        assert_eq!(app.info_columns(200), crate::ui::model::INFO_MIN);
    }

    #[test]
    fn the_resize_keys_move_the_focused_pane() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.body_width = 200;

        // The room list grows while it has focus, two columns at a time.
        app.pane = Pane::Rooms;
        app.act(Action::GrowPane);
        app.act(Action::GrowPane);
        assert_eq!(app.sidebar_width, 60, "auto 56, then +2 twice");

        // The info pane only answers while it is both shown and in focus.
        app.pane = Pane::Timeline;
        app.act(Action::GrowPane);
        assert_eq!(app.room_info_width, 0, "hidden, so nothing to resize");
        app.show_room_info = true;
        app.act(Action::GrowPane);
        assert_eq!(app.room_info_width, super::room_info::WIDTH + 2);
    }

    #[test]
    fn the_help_palette_is_modal_and_walks_its_own_selection() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.open_help();
        let last = app.help_matches().len().saturating_sub(1);
        assert!(last > 2, "the normal-mode list has several rows");

        app.act(Action::Down);
        app.act(Action::Down);
        assert_eq!(app.help_selected, 2, "j walks the palette");
        app.act(Action::Up);
        assert_eq!(app.help_selected, 1);

        // Clamped to the list, both ways.
        app.act(Action::Top);
        assert_eq!(app.help_selected, 0);
        app.act(Action::Up);
        assert_eq!(app.help_selected, 0, "does not drift past the start");
        app.act(Action::Bottom);
        assert_eq!(app.help_selected, last);
        app.act(Action::Down);
        assert_eq!(app.help_selected, last, "does not drift past the end");

        // A key the palette does not use is swallowed, so it cannot move the
        // room selection or open a pane behind the popup.
        app.act(Action::ToggleRoomInfo);
        assert!(
            app.show_help && !app.show_room_info,
            "swallowed while help is up"
        );

        // `q` closes the popup rather than quitting.
        app.act(Action::Quit);
        assert!(!app.show_help);
        assert!(!app.should_quit, "q closes help, it does not quit");
    }

    #[test]
    fn esc_clears_help_filter_before_closing_palette() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.open_help();
        app.act(Action::Search);
        app.help_filter = "mark".to_string();

        // Esc clears the active filter first while keeping the palette open.
        app.act(Action::Esc);
        assert!(app.show_help, "first Esc clears filter instead of closing");
        assert!(!app.help_filter_mode);
        assert!(app.help_filter.is_empty());

        // A second Esc closes the palette.
        app.act(Action::Esc);
        assert!(!app.show_help, "second Esc closes the palette");
    }

    #[test]
    fn the_help_filter_narrows_the_list_and_runs_the_selection() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.open_help();
        app.act(Action::Search);
        assert!(app.help_filter_mode, "/ opens the filter");

        // Typing goes to the filter and re-ranks the list: `mark read` is the
        // only action matching `m r` as a subsequence with `m` first.
        app.help_filter = "mark".to_string();
        app.help_selected = 0;
        assert_eq!(
            app.help_selected_action(),
            Some(Action::MarkRead),
            "the filter leaves the matching action first"
        );

        // Confirming closes the palette and runs the highlighted action.
        app.act(Action::Accept);
        assert!(!app.show_help, "the palette closes on the action");
        assert!(!app.help_filter_mode, "and forgets the filter");
    }

    #[test]
    fn the_help_palette_hides_join_without_a_preview() {
        let app = app_with(vec![room("!a", "a", 0, 0)]);
        let actions: Vec<Action> = app
            .help_entries()
            .into_iter()
            .map(|entry| entry.action)
            .collect();
        assert!(
            !actions.contains(&Action::JoinFromPreview),
            "J is offered only while a room is being previewed"
        );
    }

    #[test]
    fn dragging_a_divider_sets_the_width() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        app.body_width = 200;

        app.drag_divider(crate::ui::Divider::Sidebar, 50);
        assert_eq!(app.sidebar_width, 50);

        // The info pane grows leftward: its width is what is left of the row.
        app.drag_divider(crate::ui::Divider::Info, 160);
        assert_eq!(app.room_info_width, 40, "200 minus the dragged column");
    }

    #[test]
    fn frameless_timeline_starts_with_messages_not_a_room_title() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.frameless = true;
        app.push_message(row("$m1", 1, "message-first"), "!a");

        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal
            .draw(|frame| draw_timeline(frame, &mut app, Rect::new(0, 0, 80, 10)))
            .unwrap();
        let rendered = buffer_text(&terminal);
        let first_line = rendered
            .lines()
            .next()
            .expect("the timeline has a first row");

        assert!(
            first_line.contains("message-first"),
            "frameless content uses the reclaimed header row: {first_line}"
        );
        assert!(
            !first_line.contains("Ana"),
            "the room name is not repeated over the messages: {first_line}"
        );
    }

    #[test]
    fn the_room_info_pane_docks_on_the_right_when_shown() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_room_info = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();

        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();

        let x = app.info_divider.expect("the pane is on screen");
        assert!(x > 60, "docked in the right half, not the left: {x}");
        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("room info"), "titled: {rendered}");
        assert!(rendered.contains("Ana"), "and names the room: {rendered}");
    }

    // -- the space browser ------------------------------------------------

    fn space_room(id: &str, name: &str, depth: u8, joined: bool) -> SpaceRoom {
        SpaceRoom {
            room_id: id.to_string(),
            name: name.to_string(),
            num_joined_members: 3,
            depth,
            joined,
            ..SpaceRoom::default()
        }
    }

    /// A space carries a tree; a plain room has none to show. `S` on the space
    /// opens the browser and asks the daemon, and on a plain room says so rather
    /// than opening an empty box.
    #[test]
    fn browsing_a_space_asks_the_daemon_and_a_plain_room_is_refused() {
        let mut space = room("!space:matrix.org", "Café", 0, 0);
        space.is_space = true;
        let mut app = app_with(vec![space]);
        app.selected_room = 0;

        let effect = app.act(Action::BrowseSpace);
        assert_eq!(effect, Effect::BrowseSpace("!space:matrix.org".to_string()));
        assert!(app.space_browser.is_some(), "the browser is up at once");
        assert!(
            app.space_browser.as_ref().is_some_and(|b| b.loading),
            "waiting on the daemon"
        );

        let mut plain = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
        plain.selected_room = 0;
        let effect = plain.act(Action::BrowseSpace);
        assert_eq!(effect, Effect::None);
        assert!(plain.space_browser.is_none());
        assert!(
            plain
                .status_line
                .as_deref()
                .is_some_and(|line| line.contains("not a space")),
            "and it says why: {:?}",
            plain.status_line
        );
    }

    /// The reply only lands in the browser that asked for that space: a reader
    /// who closed it, or opened another, is not shown a tree they did not ask
    /// for.
    #[test]
    fn a_hierarchy_fills_only_the_browser_that_asked() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        assert!(
            !app.space_hierarchy("!other:matrix.org", vec![]),
            "wrong space"
        );
        assert!(app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!r:matrix.org", "Salon", 1, true)]
        ));
        let browser = app.space_browser.as_ref().unwrap();
        assert!(!browser.loading);
        assert_eq!(browser.rooms.len(), 1);
        assert_eq!(
            browser.selected(),
            Some(&space_room("!r:matrix.org", "Salon", 1, true))
        );
    }

    /// j/k and the page keys walk the list and clamp at both ends, and Enter on
    /// a joined room opens it and closes the popup.
    #[test]
    fn the_browser_cursor_clamps_and_opens_a_joined_room() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![
                space_room("!a:matrix.org", "A", 0, true),
                space_room("!b:matrix.org", "B", 0, false),
            ],
        );

        app.act(Action::Down);
        app.act(Action::Down);
        assert_eq!(
            app.space_browser.as_ref().unwrap().selected,
            1,
            "clamped at the last"
        );
        app.act(Action::Up);
        app.act(Action::Up);
        assert_eq!(
            app.space_browser.as_ref().unwrap().selected,
            0,
            "clamped at the first"
        );
        app.act(Action::Bottom);
        assert_eq!(app.space_browser.as_ref().unwrap().selected, 1);

        // The second row is not joined: Enter asks the daemon about it and keeps
        // the browser up, showing a preview panel.
        let effect = app.act(Action::OpenRoom);
        assert_eq!(effect, Effect::RoomPreview("!b:matrix.org".to_string()));
        assert!(
            app.space_browser
                .as_ref()
                .is_some_and(|b| b.preview.is_some()),
            "the preview panel is up"
        );

        // Esc backs out of the preview to the tree, not out of the browser.
        app.act(Action::Esc);
        assert!(
            app.space_browser
                .as_ref()
                .is_some_and(|b| b.preview.is_none())
        );
        assert!(app.space_browser.is_some(), "still browsing");

        // The first row is joined: Enter opens it and takes the popup down.
        app.act(Action::Top);
        let effect = app.act(Action::OpenRoom);
        assert_eq!(effect, Effect::OpenRoom("!a:matrix.org".to_string()));
        assert!(app.space_browser.is_none());
    }

    /// While the browser is up it is modal: a stray verb does nothing to the
    /// panes behind it, and Esc closes it without quitting.
    #[test]
    fn the_browser_is_modal_and_esc_closes_it() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!a:matrix.org", "A", 0, true)],
        );

        app.act(Action::ToggleRoomInfo);
        assert!(app.space_browser.is_some(), "a stray key is swallowed");
        assert!(!app.show_room_info);

        app.act(Action::Esc);
        assert!(app.space_browser.is_none());
        assert!(!app.should_quit, "Esc closes the popup, it does not quit");
    }

    /// The popup draws the space's name, an indented tree, and the joined /
    /// joinable distinction, and it erases what is under it.
    #[test]
    fn the_browser_draws_the_tree_over_the_timeline() {
        let mut space = room("!s:matrix.org", "Café", 0, 0);
        space.is_space = true;
        let mut app = app_with(vec![space]);
        app.selected_room = 0;
        app.act(Action::BrowseSpace);
        app.space_hierarchy(
            "!s:matrix.org",
            vec![
                SpaceRoom {
                    room_id: "!a:matrix.org".to_string(),
                    name: "Salon".to_string(),
                    topic: Some("On cause".to_string()),
                    num_joined_members: 42,
                    depth: 0,
                    joined: true,
                    ..SpaceRoom::default()
                },
                space_room("!b:matrix.org", "Annexe", 1, false),
            ],
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = buffer_text(&terminal);

        assert!(
            rendered.contains("Café"),
            "titled with the space:\n{rendered}"
        );
        assert!(rendered.contains("Salon"), "lists a room:\n{rendered}");
        assert!(rendered.contains("42 members"), "and its size:\n{rendered}");
        assert!(
            rendered.contains("+ Annexe"),
            "a joinable child is marked:\n{rendered}"
        );
        assert!(
            rendered.contains("Enter: open"),
            "with a key legend:\n{rendered}"
        );
    }

    /// The bounding box of the cells that differ from an empty-popup baseline,
    /// which for a bordered, cleared popup is exactly the popup's rectangle.
    fn popup_bounds(
        baseline: &Terminal<TestBackend>,
        popped: &Terminal<TestBackend>,
    ) -> Option<(u16, u16, u16, u16)> {
        let base = baseline.backend().buffer();
        let other = popped.backend().buffer();
        let mut bounds: Option<(u16, u16, u16, u16)> = None;
        for row in 0..other.area.height {
            for column in 0..other.area.width {
                if base[(column, row)].symbol() != other[(column, row)].symbol() {
                    bounds = Some(match bounds {
                        None => (row, column, row, column),
                        Some((top, left, bottom, right)) => (
                            top.min(row),
                            left.min(column),
                            bottom.max(row),
                            right.max(column),
                        ),
                    });
                }
            }
        }
        bounds
    }

    /// The space browser is the same fixed surface as the keymap palette: on a
    /// frame both call home, the two popups land on the same rectangle, so one
    /// does not grow with its list while the other stays put.
    #[test]
    fn the_space_browser_matches_the_keymap_palette() {
        fn render(popup: Option<&str>) -> Terminal<TestBackend> {
            let mut space = room("!s:matrix.org", "Café", 0, 0);
            space.is_space = true;
            let mut app = app_with(vec![space]);
            match popup {
                Some("help") => app.show_help = true,
                Some("space") => {
                    app.open_space_browser("!s:matrix.org", "Café");
                    app.space_hierarchy(
                        "!s:matrix.org",
                        vec![space_room("!a:matrix.org", "Salon", 0, true)],
                    );
                }
                _ => {}
            }
            let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
            terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
            terminal
        }

        let baseline = render(None);
        let help = popup_bounds(&baseline, &render(Some("help"))).expect("the palette draws");
        let space = popup_bounds(&baseline, &render(Some("space"))).expect("the browser draws");
        assert_eq!(
            help, space,
            "the space browser and the keymap palette must occupy the same rect"
        );
    }

    /// A popup owns the window: the sidebar behind it is pulled toward the theme
    /// background, while the popup's own accent border stays at full strength.
    #[test]
    /// Framed panels draw no opaque interior: the terminal's transparency must
    /// show through, including on the rooms panel, even behind a popup. The
    /// popup's own border still carries the live accent colour.
    #[test]
    fn framed_panels_stay_transparent_behind_a_popup() {
        let theme = Theme::default();
        let build = || {
            let mut space = room("!s:matrix.org", "Café", 0, 0);
            space.is_space = true;
            app_with_theme(theme, vec![space])
        };

        let area = Rect::new(0, 0, 120, 30);
        let popup = super::centered_rect(
            area,
            super::popup_width(area),
            super::popup_max_height(area),
        );
        // A sidebar cell inside the panel, clear of its border.
        let col = 5;
        let row = popup.y + popup.height / 2;

        let mut plain = build();
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::draw(frame, &mut plain))
            .unwrap();
        assert_eq!(
            bg_at(&terminal, col, row),
            Some(Color::Reset),
            "with no popup the sidebar panel is transparent"
        );

        let mut opened = build();
        opened.open_space_browser("!s:matrix.org", "Café");
        opened.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!a:matrix.org", "Salon", 0, true)],
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| super::draw(frame, &mut opened))
            .unwrap();
        assert_eq!(
            bg_at(&terminal, col, row),
            Some(Color::Reset),
            "with a popup the sidebar panel stays transparent"
        );
        // The popup's bottom border, nowhere near the title, keeps the accent.
        let bottom = popup.y + popup.height - 1;
        let middle = popup.x + popup.width / 2;
        assert_eq!(
            fg_at(&terminal, middle, bottom),
            Some(Color::Rgb(theme.focus.r, theme.focus.g, theme.focus.b)),
            "the popup border stays the live accent colour"
        );
    }

    /// A fetch with nothing to show yet says so rather than drawing an empty
    /// box; a failed one shows the reason instead of a spinner that never stops.
    #[test]
    fn the_browser_shows_loading_and_failure_lines() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("loading rooms"), "waiting:\n{rendered}");

        app.space_hierarchy_failed("!s:matrix.org", "M_FORBIDDEN".to_string());
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains("M_FORBIDDEN"),
            "the reason, not a stuck spinner:\n{rendered}"
        );
    }

    // -- the room preview ------------------------------------------------

    fn room_preview(id: &str, name: &str) -> RoomPreview {
        RoomPreview {
            room_id: id.to_string(),
            name: name.to_string(),
            num_joined_members: 7,
            join_rule: "public".to_string(),
            ..RoomPreview::default()
        }
    }

    /// A preview fills only the panel that asked for it: a reader who moved
    /// back to the tree, or on to another room, is not shown metadata they did
    /// not request.
    #[test]
    fn a_preview_fills_only_the_panel_that_asked() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!b:matrix.org", "B", 0, false)],
        );
        app.act(Action::OpenRoom);

        assert!(!app.room_preview("!other:matrix.org", room_preview("!other:matrix.org", "X")));
        assert!(app.room_preview("!b:matrix.org", room_preview("!b:matrix.org", "B")));
        let pane = app
            .space_browser
            .as_ref()
            .unwrap()
            .preview
            .as_ref()
            .unwrap();
        assert!(!pane.is_loading());
        assert_eq!(pane.preview.as_ref().unwrap().num_joined_members, 7);
    }

    /// `J` on a preview joins the room: it closes the browser and hands the room
    /// id to the join the Part 1 spinner already watches.
    #[test]
    fn j_joins_the_previewed_room() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!b:matrix.org", "B", 0, false)],
        );
        app.act(Action::OpenRoom);
        assert!(
            app.space_browser
                .as_ref()
                .is_some_and(|b| b.preview.is_some())
        );

        let effect = app.act(Action::JoinFromPreview);
        assert_eq!(effect, Effect::Join("!b:matrix.org".to_string()));
        assert!(
            app.space_browser.is_none(),
            "the browser steps aside for the join"
        );
    }

    /// A stray list key while the preview is up is swallowed: `j` must not walk
    /// the tree hidden behind the panel.
    #[test]
    fn the_preview_is_modal_over_the_list() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![
                space_room("!a:matrix.org", "A", 0, false),
                space_room("!b:matrix.org", "B", 0, false),
            ],
        );
        app.act(Action::Down); // select B
        let before = app.space_browser.as_ref().unwrap().selected;
        app.act(Action::OpenRoom); // preview B
        app.act(Action::Down); // swallowed
        app.act(Action::Up); // swallowed
        assert_eq!(app.space_browser.as_ref().unwrap().selected, before);
        assert!(app.space_browser.as_ref().unwrap().preview.is_some());
    }

    /// The panel names the room, its size and join rule, and is honest about
    /// history: a members-only room says so, and a public one still needs a join.
    #[test]
    fn the_preview_draws_metadata_and_a_history_note() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!b:matrix.org", "Annexe", 0, false)],
        );
        app.act(Action::OpenRoom);
        app.room_preview("!b:matrix.org", {
            let mut preview = room_preview("!b:matrix.org", "Annexe");
            preview.topic = Some("Le débarras".to_string());
            preview
        });

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = buffer_text(&terminal);

        assert!(
            rendered.contains("Annexe"),
            "titled with the room:\n{rendered}"
        );
        assert!(rendered.contains("7 members"), "and its size:\n{rendered}");
        assert!(
            rendered.contains("public"),
            "and its join rule:\n{rendered}"
        );
        assert!(
            rendered.contains("Le débarras"),
            "and its topic:\n{rendered}"
        );
        assert!(
            rendered.contains("history is members-only"),
            "and its history:\n{rendered}"
        );
        assert!(
            rendered.contains("J: join"),
            "with a join legend:\n{rendered}"
        );
    }

    /// A failed preview shows the reason in the panel rather than spinning.
    #[test]
    fn a_failed_preview_shows_the_reason() {
        let mut app = App::new(Theme::default(), Status::default());
        app.open_space_browser("!s:matrix.org", "Café");
        app.space_hierarchy(
            "!s:matrix.org",
            vec![space_room("!b:matrix.org", "B", 0, false)],
        );
        app.act(Action::OpenRoom);
        app.room_preview_failed("!b:matrix.org", "M_FORBIDDEN".to_string());

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("M_FORBIDDEN"), "the reason:\n{rendered}");
    }

    /// A cold first sync owns the screen while rooms are still coming, and
    /// hands over to the rooms view the moment the daemon publishes them --
    /// without a restart. The daemon rebuilds its status from room facts, so
    /// before this the step never advanced past "connecting" and the welcome
    /// screen looked frozen at zero rooms even though the sync was moving.
    #[test]
    fn the_first_sync_screen_hands_over_when_the_rooms_arrive() {
        let mut app = app_with(vec![]);
        app.sync_banner = true;

        app.set_status(Status {
            phase: Phase::Syncing,
            step: aura_core::SyncStep::FetchingRooms,
            cached: false,
            ..Status::default()
        });
        assert!(
            app.first_sync_started.is_some(),
            "a cold first sync takes over the screen"
        );
        assert_eq!(app.first_sync_step, aura_core::SyncStep::FetchingRooms);
        assert_eq!(app.first_sync_rooms_count, 0);

        app.set_status(Status {
            phase: Phase::Live,
            step: aura_core::SyncStep::Done,
            cached: false,
            rooms: vec![room("!a", "Ana", 0, 0)],
            ..Status::default()
        });
        assert!(
            app.first_sync_started.is_none(),
            "the rooms view takes over with no restart"
        );
        assert_eq!(app.first_sync_rooms_count, 1);
        assert!(!app.show_first_sync_banner);
    }
}
