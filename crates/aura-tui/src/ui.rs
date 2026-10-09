//! Application state and the draw pass.
//!
//! # Draw discipline
//!
//! The event loop redraws only when [`App::dirty`] is set — an incoming event, a
//! keypress, a resize, or a theme change. A polling loop that redraws at 60 fps
//! burns CPU and makes the UI feel sluggish next to native apps for no benefit;
//! Aura's state only changes on those events.

use std::collections::{HashMap, VecDeque};

use aura_core::{Phase, RoomKind, RoomSummary, Snapshot, Status};
use aura_theme::Theme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::autocomplete::Autocomplete;
use crate::keymap::{Action, Keymap, Mode};
use crate::markdown::markdown_to_lines;
use crate::search::TimelineSearch;
use crate::style::Styles;

fn draw_login(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let popup_area = Rect {
        x: (area.width / 2).saturating_sub(30),
        y: (area.height / 2).saturating_sub(4),
        width: 60.min(area.width),
        height: 9.min(area.height),
    };
    let block = Block::default()
        .title(" login ")
        .borders(Borders::ALL)
        .style(styles.surface);
    frame.render_widget(Clear, popup_area);
    frame.render_widget(block, popup_area);
    let inner = popup_area.inner(Margin {
        vertical: 1,
        horizontal: 2,
    });
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Length(2),
        ])
        .split(inner);
    // User label
    frame.render_widget(Paragraph::new("Matrix ID (@user:server):"), layout[0]);
    let user_rect = Rect {
        x: layout[0].x,
        y: layout[0].y + 1,
        width: layout[0].width,
        height: 1,
    };
    let user_style = if app.login_focus == LoginFocus::User {
        styles.surface_alt
    } else {
        styles.foreground
    };
    frame.render_widget(
        Paragraph::new(app.login_user.as_str()).style(user_style),
        user_rect,
    );
    if app.login_focus == LoginFocus::User {
        frame.set_cursor_position(ratatui::layout::Position {
            x: user_rect.x + UnicodeWidthStr::width(app.login_user.as_str()) as u16,
            y: user_rect.y,
        });
    }
    // Pass label
    frame.render_widget(Paragraph::new("Password:"), layout[1]);
    let pass_rect = Rect {
        x: layout[1].x,
        y: layout[1].y + 1,
        width: layout[1].width,
        height: 1,
    };
    let pass_style = if app.login_focus == LoginFocus::Pass {
        styles.surface_alt
    } else {
        styles.foreground
    };
    let masked: String = "*".repeat(app.login_pass.chars().count());
    frame.render_widget(Paragraph::new(masked.as_str()).style(pass_style), pass_rect);
    if app.login_focus == LoginFocus::Pass {
        frame.set_cursor_position(ratatui::layout::Position {
            x: pass_rect.x + (app.login_pass.chars().count() as u16),
            y: pass_rect.y,
        });
    }
    let help = "Tab/Shift-Tab: switch  Enter: login  Esc: cancel";
    frame.render_widget(Paragraph::new(help).style(styles.help_text), layout[2]);
}

/// Which pane takes keystrokes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Rooms,
    Timeline,
    Composer,
}

/// Set when the daemon is not attached, so the UI can say why instead of
/// looking empty.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Live/Connecting become reachable once the socket lands.
pub enum Connection {
    Connecting,
    /// The daemon is talking to the homeserver but the first full sync has not
    /// landed yet. Its own variant rather than `Connecting`, because an account
    /// restoring a big history looks identical to a stuck daemon if "connecting
    /// to the network" and "mid-initial-sync" share a label.
    Syncing,
    Live,
    /// Socket or daemon missing.
    Offline(String),
    /// Fixture data, waiting for a real daemon to take over.
    ///
    /// Its own variant rather than `Live`, because "connected to nothing" and
    /// "showing a demo" look identical if you only have `connected` to go on, and
    /// a preview that claimed to be live would be lying about the data on screen.
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFocus {
    User,
    Pass,
}

/// How far PageUp/PageDown move, in lines.
const PAGE: u16 = 10;

/// How many messages are kept per room.
///
/// A bounded window, not a full history: this is a live client whose job is to
/// show what is happening now. Holding an entire scrollback per room would grow
/// without limit for as long as the daemon runs, in a process whose memory the
/// user notices.
const HISTORY: usize = 500;

/// How many annotations may wait for a message that has not arrived.
///
/// The same bound as [`HISTORY`], for the same reason: a waiting reaction is a
/// message the TUI is holding on to. It is bounded on its own because reactions
/// arrive for every joined room while only one is open, so the wait table would
/// otherwise grow with the account rather than with what is on screen.
const PENDING_REACTIONS: usize = 500;

/// How many corrections may wait for a message that has not arrived.
///
/// The same bound as [`PENDING_REACTIONS`], for the same reason: an edit
/// arrives for every joined room while only one is open, so a table that grew
/// with the account would outlive whatever it was waiting for.
const PENDING_EDITS: usize = 500;

/// The reaction `r` sends and toggles.
///
/// A hard-coded default, not a picker: it is the most common reaction in every
/// room and it works without any UI for choosing another one. Choosing a key
/// at all is Phase 2 work.
const REACTION_KEY: &str = "👍";

/// How many annotations a single message may hold.
///
/// A ceiling rather than a policy: `key` is client-defined, so one hostile
/// client can emit as many distinct annotations for one message as it likes.
/// Sixty-four is far past what a room ever shows -- the render groups by key, so
/// the line stays one line -- and past it the row is being spammed rather than
/// discussed.
const REACTIONS_PER_MESSAGE: usize = 64;

/// One annotation on a message.
///
/// Kept on the message it annotates rather than as a row of its own: a reaction
/// has no body and no place in the conversation's order, so a standalone row
/// would read as someone having said something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    /// The reaction event's own id.
    ///
    /// The same annotation is delivered again after any resync, and this is what
    /// stops it from becoming a second thumbs-up.
    pub event_id: String,
    pub sender: String,
    pub key: String,
    pub is_own: bool,
}

/// One correction to an already-rendered message.
///
/// Carried on its own rather than as a row, which is the whole point: the
/// reader wants the *same* line showing different text, and a second line from
/// the same author is what a message-shaped edit renders as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// The edit event's own id, so a resync redelivering it is a no-op.
    pub event_id: String,
    pub sender: String,
    /// The replacement text, already unwrapped from the edit marker.
    pub body: String,
    /// Whether the replacement itself was readable. An edit applied to a row
    /// that failed to decrypt has to clear that row's placeholder, or the new
    /// text is written and never shown.
    pub decrypted: bool,
}

/// One rendered line in the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Identity on the wire, used to merge backfill with what already arrived.
    /// Never rendered: it is `$abc:matrix.org`, not something a reader wants.
    pub event_id: String,
    pub sender: String,
    pub body: String,
    pub timestamp: u64,
    /// False when E2EE decryption failed. The body is then empty, and the UI
    /// shows a placeholder rather than the ciphertext.
    pub decrypted: bool,
    pub is_own: bool,
    /// Optional thread root event ID (for messages in a thread)
    pub thread_root: Option<String>,
    /// The quoted half of this row's reply, when it answers an earlier message.
    pub reply: Option<aura_core::ReplyQuote>,
    /// Annotations applied to this message, in arrival order.
    ///
    /// A reaction can arrive before its target whenever a resync races the
    /// timeline, so [`App::apply_reaction`] also keeps a side table; this field
    /// only holds what has actually been attached.
    pub reactions: Vec<Reaction>,
}

impl Message {
    /// Adds an annotation to this message, or replaces the one it supersedes.
    ///
    /// Two distinct checks, because they are two distinct failures. A resync
    /// redelivers the same event id, and a redaction-and-resend arrives with a
    /// new one under the same sender and key. The first must not become a second
    /// thumbs-up, and the second must not become a count of two either.
    ///
    /// The ceiling exists because `key` is client-defined: an event that keeps
    /// inventing new keys would otherwise grow this row without limit, and one
    /// message is not worth unbounded memory.
    pub fn attach(&mut self, reaction: Reaction) {
        // The exact same event, delivered again: a resync redelivers the whole
        // batch, and a second copy here would show as two reactions from one
        // person.
        if self
            .reactions
            .iter()
            .any(|queued| queued.event_id == reaction.event_id)
        {
            return;
        }

        // Same person, same emoji, a different event: the annotation was
        // redacted and re-sent. Replacing rather than appending is what keeps
        // the rendered count equal to the number of people who actually
        // reacted.
        if let Some(queued) = self
            .reactions
            .iter_mut()
            .find(|queued| queued.sender == reaction.sender && queued.key == reaction.key)
        {
            *queued = reaction;
            return;
        }

        if self.reactions.len() >= REACTIONS_PER_MESSAGE {
            return;
        }
        self.reactions.push(reaction);
    }

    /// Replaces this message's text with a later version of it.
    ///
    /// The event id is deliberately untouched: the row is still the same
    /// event, and identity is what a second edit or a resync has to find it by.
    pub fn rewrite(&mut self, edit: Edit) {
        // Never downgrade a row that already decrypted. An edit that arrived
        // readable is the one that can clear a placeholder, not the reverse.
        self.decrypted |= edit.decrypted;
        self.body = edit.body;
    }

    /// Builds a message from a daemon event.
    ///
    /// Takes a reference so the caller can also read the room id off the same
    /// event without cloning the body first.
    pub fn from_event(event: &aura_core::Event) -> Option<Self> {
        match event {
            aura_core::Event::Message {
                event_id,
                sender,
                body,
                decrypted,
                timestamp,
                is_own,
                thread_root,
                reply,
                ..
            } => Some(Self {
                event_id: event_id.clone(),
                sender: sender.clone(),
                body: body.clone(),
                timestamp: *timestamp,
                decrypted: *decrypted,
                is_own: *is_own,
                thread_root: thread_root.clone(),
                reply: reply.clone(),
                reactions: Vec::new(),
            }),
            _ => None,
        }
    }

    /// Builds a row from a backfilled entry.
    ///
    /// The same shape as [`Message::from_event`] because backfill and live events
    /// must render through one path: a room where the first fifty rows arrived
    /// one way and the rest another is exactly the sort of difference that only
    /// shows up on a slow connection.
    pub fn from_timeline_message(message: &aura_core::TimelineMessage) -> Self {
        Self {
            event_id: message.event_id.clone(),
            sender: message.sender.clone(),
            body: message.body.clone(),
            timestamp: message.timestamp,
            decrypted: message.decrypted,
            is_own: message.is_own,
            thread_root: None, // Backfill doesn't include thread info currently
            reply: message.reply.clone(),
            reactions: Vec::new(),
        }
    }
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

pub struct App {
    pub theme: Theme,
    pub styles: Styles,
    pub keymap: Keymap,

    pub mode: Mode,
    pub pane: Pane,
    pub dirty: bool,

    pub status: Status,
    pub connection: Connection,

    pub selected_room: usize,
    /// Scroll offset from the bottom, 0 meaning "pinned to the newest message".
    pub scrollback: u16,
    /// Latched by a cursor motion and consumed by the render pass, which is the
    /// only place the window height is known. When it is set and the cursor
    /// lands outside the visible window, the view re-anchors on it.
    pub view_follows_cursor: bool,
    /// The message the cursor points at, when the timeline pane is focused.
    ///
    /// Its own field rather than a viewport index because the timeline mutates
    /// under it: a merge or a HISTORY trim must not leave the selection pointing
    /// at the wrong row, and an event id is the only stable identity a message
    /// has across those changes.
    pub cursor: Option<String>,
    /// Whether the user moved the cursor themselves, so new messages stop
    /// pulling it.
    ///
    /// Before the first movement the cursor "follows the conversation": every
    /// message landing in the open room becomes the selection. One press of
    /// `k` changes that forever, because yanking a selection the user made back
    /// to the bottom would be the UI overruling them.
    pub cursor_pinned: bool,
    pub composer: String,
    pub composer_cursor: usize,
    /// What the composer is doing, when it is more than a plain new message.
    pub composer_note: Option<ComposerNote>,
    pub command_line: Option<String>,
    pub command_cursor: usize,
    /// Completions for the `:` line: what matches what is typed, and which
    /// match Tab would take. Kept in step by the prompt's handlers -- typed
    /// into from the text entry, reset when the line closes or executes.
    pub autocomplete: Autocomplete,
    /// The `/` prompt's buffer, present only while the prompt is open.
    ///
    /// An open prompt is the invariant that sends keystrokes to the search
    /// rather than the composer; the *committed* query lives in
    /// [`App::search_engine`], which outlives the prompt so highlights and
    /// `n`/`N` keep working after Enter.
    pub search: Option<String>,
    pub search_cursor: usize,
    /// The active timeline search: committed query plus its results.
    ///
    /// Re-run from [`App::refresh_search`] whenever the frame is drawn, so
    /// result indices never point at rows a room switch, backfill or live
    /// message has moved.
    pub search_engine: TimelineSearch,
    pub show_help: bool,
    pub show_room_info: bool,

    /// Timeline per room, oldest first.
    ///
    /// Bounded by [`HISTORY`] so a room that never gets opened cannot grow the
    /// process without limit.
    pub timelines: HashMap<String, VecDeque<Message>>,

    /// Reactions whose target message has not arrived yet, in arrival order.
    ///
    /// Without this, an annotation delivered before its target -- the common case
    /// on first attach, where a live reaction arrives before `/sync` brings the
    /// message it points at -- would be dropped, and the user's own reaction would
    /// vanish with no explanation. Attached by [`App::push_message`] and
    /// [`App::merge_history`] once the row exists.
    ///
    /// Bounded by [`PENDING_REACTIONS`] rather than unbounded: reactions arrive
    /// for every joined room, not only the one on screen, so an annotation whose
    /// message never arrives would otherwise accumulate for as long as the TUI
    /// runs. Oldest first, which is the right direction -- the newest reactions
    /// are the ones a live conversation still needs.
    pending_reactions: VecDeque<(String, Reaction)>,
    /// Corrections waiting on a row, keyed by the message they rewrite.
    ///
    /// Same shape as the reaction table for the same reason: an edit can arrive
    /// before the message it points at, and dropping it would leave the row
    /// showing text the sender has already retracted.
    pending_edits: VecDeque<(String, Edit)>,

    /// Room the user last opened, sent to the daemon so it knows what is on
    /// screen and can suppress the matching notification.
    pub focused_room: Option<String>,

    /// The focus the daemon last confirmed through a successful send, in the
    /// shape it was sent.
    ///
    /// `None` means "never reported", which is not the same as "reported no
    /// room": after a reconnect the daemon has forgotten everything, and the
    /// first pass must send again even when there is nothing to focus. A
    /// duplicate of the current value is never re-sent, because the daemon
    /// answering every focus with a status event and every status event
    /// starting another pass kept both processes spinning in a loop.
    pub last_reported_focus: Option<Option<String>>,

    /// Transient one-line message at the bottom, e.g. errors.
    pub status_line: Option<String>,
    /// Active verification transaction, if any.
    pub verification_transaction_id: Option<String>,
    /// Effect produced by the last action, drained by the event loop.
    pub pending: Option<Effect>,
    /// Set by the event loop so the next frame parks the real cursor in the
    /// composer instead of only showing a highlight.
    pub focus_composer: bool,
    pub should_quit: bool,
    /// Rendering only: never send anything to the daemon.
    ///
    /// Not merely a courtesy. Reporting focus suppresses the daemon's
    /// notifications, marking read clears the user's real unread counters, and
    /// sending posts a message -- none of which a window someone opened to look
    /// at the layout should be able to do. Incoming events are still applied, so
    /// a preview follows a live daemon.
    pub read_only: bool,
    /// Whether the read-only notice has already replaced the status line.
    pub read_only_warned: bool,
    pub login_user: String,
    pub login_pass: String,
    pub login_user_cursor: usize,
    pub login_pass_cursor: usize,
    pub login_focus: LoginFocus,
}

impl App {
    pub fn new(theme: Theme, status: Status) -> Self {
        Self {
            styles: Styles::new(&theme),
            theme,
            keymap: crate::keymap::defaults(),
            mode: Mode::Normal,
            pane: Pane::Rooms,
            dirty: true,
            status,
            connection: Connection::Connecting,
            selected_room: 0,
            scrollback: 0,
            view_follows_cursor: false,
            cursor: None,
            cursor_pinned: false,
            timelines: HashMap::new(),
            pending_reactions: VecDeque::new(),
            pending_edits: VecDeque::new(),
            focused_room: None,
            last_reported_focus: None,
            composer: String::new(),
            composer_cursor: 0,
            composer_note: None,
            command_line: None,
            command_cursor: 0,
            autocomplete: Autocomplete::new(),
            search: None,
            search_cursor: 0,
            search_engine: TimelineSearch::new(),
            show_help: false,
            show_room_info: false,
            status_line: None,
            verification_transaction_id: None,
            pending: None,
            focus_composer: false,
            should_quit: false,
            read_only: false,
            read_only_warned: false,
            login_user: String::new(),
            login_pass: String::new(),
            login_user_cursor: 0,
            login_pass_cursor: 0,
            login_focus: LoginFocus::User,
        }
    }

    /// Marks the frame for redraw.
    #[allow(dead_code)] // used by the IPC event handler
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.styles = Styles::new(&theme);
        self.theme = theme;
        self.dirty = true;
    }

    /// Applies daemon-published status and republishes the totals.
    ///
    /// `recompute_totals` is called here rather than trusting the daemon, so a
    /// bug upstream cannot leave the badge disagreeing with the room list.
    /// Puts the login screen up, ready for a username.
    ///
    /// One door for every way in: the `L` binding, `--login` at startup, a
    /// logout that just happened, and a daemon that answered a command with
    /// "not logged in". The username is prefilled from the last known account
    /// so a re-login is a password away; the password field is emptied, because
    /// it only ever holds the digits of one attempt.
    pub fn open_login_screen(&mut self) {
        self.mode = Mode::Login;
        if self.login_user.is_empty() {
            self.login_user = self.status.user_id.clone();
        }
        self.login_pass.clear();
        // Both cursors are byte indices into the texts above, so they are
        // re-derived here rather than left where the last attempt ended: a
        // stale one puts the next `String::insert` mid-string, which panics.
        self.login_user_cursor = self.login_user.len();
        self.login_pass_cursor = 0;
        self.login_focus = LoginFocus::User;
        self.dirty = true;
    }

    pub fn set_status(&mut self, mut status: Status) {
        status.recompute_totals();
        // The phase is the daemon's own word for where it is, so the header
        // follows it rather than guessing from "the room list is empty" or
        // "the socket came up a moment ago". A live socket with a still-empty
        // room list is an initial sync, not a stalled connection.
        match status.phase {
            Phase::Connecting => self.connection = Connection::Connecting,
            Phase::Syncing => self.connection = Connection::Syncing,
            Phase::Live => self.connection = Connection::Live,
            Phase::Error => {
                let reason = status
                    .warnings
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "the daemon stopped syncing".to_string());
                self.connection = Connection::Offline(reason);
            }
        }
        // The selection follows the room the user is reading, by id. The list
        // reorders constantly -- mentions first, then unread, then recency --
        // so an index into it would silently point at a different conversation
        // after every publish.
        let open = self.selected().map(|room| room.room_id.clone());
        self.status = status;
        let last = self.status.rooms.len().saturating_sub(1);
        self.selected_room = match &open {
            Some(room_id) => self
                .status
                .rooms
                .iter()
                .position(|room| &room.room_id == room_id)
                // Gone from the list: left the room, or another account logged
                // in. Fall back to the old clamp rather than a dangling index.
                .unwrap_or_else(|| self.selected_room.min(last)),
            None => self.selected_room.min(last),
        };
        self.dirty = true;
    }

    pub fn set_connection(&mut self, connection: Connection) {
        self.connection = connection;
        self.dirty = true;
    }

    pub fn selected(&self) -> Option<&RoomSummary> {
        self.status.rooms.get(self.selected_room)
    }

    /// Applies a full snapshot from the daemon.
    pub fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.set_status(snapshot.status);

        // Restore where the user was, but only if that room is still in the list:
        // an index into a shorter list is how a TUI ends up showing the wrong
        // conversation without any visible error.
        if let Some(room_id) = snapshot.active_room
            && let Some(index) = self
                .status
                .rooms
                .iter()
                .position(|room| room.room_id == room_id)
        {
            self.selected_room = index;
        }
        self.dirty = true;
    }

    /// Appends a message, returning the room it belongs to.
    ///
    /// The room id comes back because the caller needs it to decide whether to
    /// report focus, and looking it up twice would be wasteful on the hot path.
    pub fn push_message(&mut self, mut message: Message, room_id: &str) {
        self.attach_waiting_reactions(&mut message);
        self.attach_waiting_edits(&mut message);

        // The cursor follows the conversation only in the room the user is
        // reading; notifications arriving in a room on the list must not move
        // a selection that is pointing elsewhere. Checked before the entry
        // borrow, and followed after it ends.
        let is_open_room = self.selected().is_some_and(|room| room.room_id == room_id);
        let timeline = self.timelines.entry(room_id.to_string()).or_default();
        timeline.push_back(message);
        while timeline.len() > HISTORY {
            timeline.pop_front();
        }
        if is_open_room {
            self.follow_newest(room_id);
        }
        self.dirty = true;
    }

    /// Attaches every reaction waiting on this message, leaving the rest queued.
    ///
    /// Draining the whole table rather than scanning for matches: the row may
    /// have several annotations waiting on it, and leaving the unmatched ones
    /// behind is what keeps the next row from finding its own.
    fn attach_waiting_reactions(&mut self, message: &mut Message) {
        if self.pending_reactions.is_empty() {
            return;
        }

        let mut still_waiting = VecDeque::new();
        let mut waited = std::mem::take(&mut self.pending_reactions);
        for (target, reaction) in waited.drain(..) {
            if target == message.event_id {
                message.attach(reaction);
            } else {
                still_waiting.push_back((target, reaction));
            }
        }
        self.pending_reactions = still_waiting;
    }

    /// Rewrites this message with every correction waiting on it, leaving the
    /// rest queued.
    ///
    /// Draining rather than matching once: several corrections can point at the
    /// same row, and they are applied in arrival order so the last one wins --
    /// which is the only order the sender's successive edits ever had.
    fn attach_waiting_edits(&mut self, message: &mut Message) {
        if self.pending_edits.is_empty() {
            return;
        }

        let mut still_waiting = VecDeque::new();
        let mut waited = std::mem::take(&mut self.pending_edits);
        for (target, edit) in waited.drain(..) {
            if target == message.event_id {
                message.rewrite(edit);
            } else {
                still_waiting.push_back((target, edit));
            }
        }
        self.pending_edits = still_waiting;
    }

    /// Applies an annotation, now or as soon as the message it points at lands.
    ///
    /// Reactions are delivered before the message they annotate on a first
    /// attach: the live event has already been forwarded while `/sync` is still
    /// filling in what came before it. Dropping it here would make the user's own
    /// reaction disappear the moment they close and reopen the room, which reads
    /// as the reaction never having been sent.
    pub fn apply_reaction(&mut self, target: &str, reaction: Reaction) {
        if let Some(message) = self
            .timelines
            .values_mut()
            .flat_map(|timeline| timeline.iter_mut())
            .find(|message| message.event_id == target)
        {
            message.attach(reaction);
            self.dirty = true;
            return;
        }

        // Already queued for the same message: a resync redelivering an
        // annotation would otherwise push a second copy into the table, and both
        // would then land on the row when it finally arrives.
        if self
            .pending_reactions
            .iter()
            .any(|(waiting, queued)| waiting == target && queued.event_id == reaction.event_id)
        {
            return;
        }

        self.pending_reactions
            .push_back((target.to_string(), reaction));
        // Oldest first: an annotation nobody ever claims is worth less than one
        // arriving right now, and neither is worth holding forever.
        while self.pending_reactions.len() > PENDING_REACTIONS {
            self.pending_reactions.pop_front();
        }
    }

    /// Rewrites a message, now or as soon as the message it points at lands.
    ///
    /// An edit for a row nobody has is not a mistake: the row it corrects can be
    /// older than the sync window, or still in flight from backfill. Queuing it
    /// is what stops an edit arriving a moment early from disappearing.
    pub fn apply_edit(&mut self, target: &str, edit: Edit) {
        if let Some(message) = self
            .timelines
            .values_mut()
            .flat_map(|timeline| timeline.iter_mut())
            .find(|message| message.event_id == target)
        {
            message.rewrite(edit);
            self.dirty = true;
            return;
        }

        // Already queued for the same correction: a resync redelivering an edit
        // would otherwise push a second copy, and both would then be applied to
        // the row when it finally arrives. Harmless, but it costs a scan of the
        // table on every redelivery.
        if self
            .pending_edits
            .iter()
            .any(|(waiting, queued)| waiting == target && queued.event_id == edit.event_id)
        {
            return;
        }

        self.pending_edits.push_back((target.to_string(), edit));
        // Oldest first: a correction nobody ever claims is worth less than one
        // arriving right now, and neither is worth holding forever.
        while self.pending_edits.len() > PENDING_EDITS {
            self.pending_edits.pop_front();
        }
    }

    /// Messages for a room, oldest first.
    pub fn messages(&self, room_id: &str) -> Option<&VecDeque<Message>> {
        self.timelines.get(room_id)
    }

    /// Whether this room already has rows on screen.
    ///
    /// Decides whether a room switch needs a backfill at all: a room that already
    /// has history was either backfilled before or is being read live, and asking
    /// again would re-fetch messages the TUI is already showing.
    pub fn has_history(&self, room_id: &str) -> bool {
        self.timelines
            .get(room_id)
            .is_some_and(|timeline| !timeline.is_empty())
    }

    /// Merges a backfill batch into a room, oldest first.
    ///
    /// Deduplicated by event id and re-sorted by timestamp, because the batch
    /// overlaps whatever arrived live while it was in flight. Without the merge, a
    /// slow homeserver would show the same conversation twice.
    ///
    /// On a conflict the row already on screen wins. A live row carries a
    /// decryption state that backfill cannot know, so replacing it with an older
    /// copy of the same event is a downgrade -- the visible symptom would be a
    /// message that suddenly reads "cannot decrypt".
    pub fn merge_history(&mut self, room_id: &str, incoming: Vec<Message>) {
        if incoming.is_empty() {
            return;
        }

        // Waiting annotations attach here rather than only in `push_message`,
        // because backfill is what usually brings the message an earlier live
        // reaction was pointing at.
        let mut incoming = incoming;
        for message in &mut incoming {
            self.attach_waiting_reactions(message);
        }

        let mut rows = {
            let timeline = self.timelines.entry(room_id.to_string()).or_default();
            let merged: Vec<Message> = timeline.drain(..).chain(incoming).collect();

            // First occurrence wins for the row itself. The live rows come first
            // in the chain, so a backfilled copy of an event the TUI already has
            // is the one dropped -- but its annotations are not dropped with it,
            // since the two copies can have been annotated independently before
            // they met here.
            let mut seen: HashMap<String, usize> = HashMap::with_capacity(merged.len());
            let mut rows: Vec<Message> = Vec::with_capacity(merged.len());
            for message in merged {
                match seen.get(&message.event_id) {
                    Some(&index) => {
                        for reaction in message.reactions {
                            rows[index].attach(reaction);
                        }
                    }
                    None => {
                        seen.insert(message.event_id.clone(), rows.len());
                        rows.push(message);
                    }
                }
            }

            // Stable, so two events sharing a timestamp keep their arrival order.
            rows.sort_by_key(|message| message.timestamp);
            rows
        };

        // Backfill is the usual thing that finally supplies a row an earlier
        // live correction was pointing at, so the wait table is drained here
        // too. After the dedup, not before: a correction applied to a copy that
        // then loses the merge would leave the surviving row showing the old
        // text, and there would be no second chance to apply it.
        for message in &mut rows {
            self.attach_waiting_edits(message);
        }

        // History landing is a conversation moving too: the room was opened, so
        // the cursor points at the newest row it brought. The borrow ends before
        // the follow, which reads the timeline we just wrote.
        let is_open_room = self.selected().is_some_and(|room| room.room_id == room_id);
        let timeline = self.timelines.entry(room_id.to_string()).or_default();
        timeline.extend(rows);
        while timeline.len() > HISTORY {
            timeline.pop_front();
        }
        if is_open_room {
            self.follow_newest(room_id);
        }
        self.dirty = true;
    }

    /// Records which room is on screen, so the caller can tell the daemon.
    pub fn set_focused_room(&mut self, room_id: Option<String>) {
        if self.focused_room != room_id {
            self.focused_room = room_id;
            self.dirty = true;
        }
    }

    /// Selects a room by id, used when the daemon opens one on our behalf.
    pub fn select_room(&mut self, room_id: &str) -> bool {
        match self
            .status
            .rooms
            .iter()
            .position(|room| room.room_id == room_id)
        {
            Some(index) => {
                self.selected_room = index;
                self.pane = Pane::Timeline;
                self.scrollback = 0;
                // A fresh room: the cursor follows again, pointing at the newest
                // message the timeline already holds.
                self.cursor_pinned = false;
                self.follow_newest(room_id);
                self.dirty = true;
                true
            }
            None => {
                self.status_line = Some(format!("unknown room {room_id}"));
                self.dirty = true;
                false
            }
        }
    }

    /// Points the cursor at the newest message of a room, unless the user has
    /// taken over.
    ///
    /// Called at the places a conversation moves: a room opening, a message
    /// arriving, history landing. The one place it is not called is after the
    /// user moves the cursor, because a follow that fights the user is worse
    /// than no follow at all.
    fn follow_newest(&mut self, room_id: &str) {
        if self.cursor_pinned {
            return;
        }
        let newest = self
            .timelines
            .get(room_id)
            .and_then(|timeline| timeline.back().map(|message| message.event_id.clone()));
        if let Some(event_id) = newest {
            self.cursor = Some(event_id);
        }
    }

    /// Moves the cursor one message older (negative) or newer (positive),
    /// staying inside the room's timeline.
    fn move_cursor(&mut self, step: isize) {
        let Some(room) = self.selected() else { return };
        let Some(timeline) = self.timelines.get(&room.room_id) else {
            return;
        };
        if timeline.is_empty() {
            self.cursor = None;
            return;
        }

        // The first press anchors wherever the cursor already is; before that,
        // movement starts from the newest message, which is what the cursor is
        // showing.
        let index = timeline
            .iter()
            .position(|message| Some(&message.event_id) == self.cursor.as_ref())
            .unwrap_or_else(|| timeline.len() - 1);
        let next = (index as isize + step).clamp(0, timeline.len() as isize - 1) as usize;

        self.cursor = Some(timeline[next].event_id.clone());
        self.cursor_pinned = true;
        self.view_follows_cursor = true;
        self.dirty = true;
    }

    /// Points the cursor at a specific message in the room's timeline.
    ///
    /// Like [`move_cursor`], this pins the cursor and asks the render pass to
    /// re-anchor the view on it.
    fn move_cursor_to(&mut self, index: usize) {
        let Some(room) = self.selected() else { return };
        let Some(timeline) = self.timelines.get(&room.room_id) else {
            return;
        };
        if timeline.is_empty() {
            return;
        }
        let index = index.min(timeline.len() - 1);
        self.cursor = Some(timeline[index].event_id.clone());
        self.cursor_pinned = true;
        self.view_follows_cursor = true;
        self.dirty = true;
    }

    /// `g`: the oldest message we hold.
    fn move_cursor_to_first(&mut self) {
        self.move_cursor_to(0);
    }

    /// `G`: the newest message we hold.
    fn move_cursor_to_last(&mut self) {
        let Some(room_id) = self.selected().map(|room| room.room_id.clone()) else {
            return;
        };
        let last = self
            .timelines
            .get(&room_id)
            .map_or(0, |timeline| timeline.len().saturating_sub(1));
        self.move_cursor_to(last);
    }

    /// The message the cursor points at, with its room.
    fn cursor_message(&self) -> Option<(String, &Message)> {
        let room = self.selected()?;
        let target = self.cursor.as_ref()?;
        let message = self
            .messages(&room.room_id)?
            .iter()
            .find(|m| m.event_id == *target)?;
        Some((room.room_id.clone(), message))
    }

    /// Re-runs `query` against the room on screen.
    ///
    /// The engine is taken out of `self` for the duration: matching needs the
    /// timeline borrow, and both fields belong to the same struct. An absent
    /// room still sets the query (with no results), so a search made while no
    /// room is selected comes alive when one is.
    fn refresh_search_with(&mut self, query: &str) {
        if query.is_empty() {
            self.search_engine.clear();
            return;
        }
        let room_id = self.selected().map(|room| room.room_id.clone());
        let mut engine = std::mem::take(&mut self.search_engine);
        match room_id.as_deref().and_then(|id| self.messages(id)) {
            Some(timeline) => engine.search(query, timeline),
            None => engine.search(query, std::iter::empty::<&Message>()),
        }
        self.search_engine = engine;
    }

    /// Re-runs the active search against the room as it is now.
    ///
    /// An open prompt drives it from what is being typed; a committed query
    /// re-runs unchanged, because room switches, backfill and live messages
    /// all move the rows its result indices point at. Called once per frame
    /// and before any jump, so no index is ever acted on after the timeline
    /// moved underneath it.
    fn refresh_search(&mut self) {
        let query = match &self.search {
            Some(buffer) => buffer.clone(),
            None => self.search_engine.query().to_string(),
        };
        self.refresh_search_with(&query);
    }

    /// Closes an open `/` prompt: the query stays on as the active search and
    /// the view jumps to its best match.
    ///
    /// An empty query instead drops the search, which is how committed
    /// highlights are turned off -- `/` then Enter with nothing typed.
    fn submit_search(&mut self) -> Effect {
        let query = self.search.take().unwrap_or_default();
        self.search_cursor = 0;
        self.mode = Mode::Normal;
        if query.trim().is_empty() {
            self.search_engine.clear();
            return Effect::None;
        }
        self.refresh_search_with(&query);
        let best = self
            .search_engine
            .results()
            .first()
            .map(|found| found.message_index);
        // A result index is only a jump if the timeline still has that row;
        // refresh_search just ran, but a torn frame deserves the check.
        let room_id = self.selected().map(|room| room.room_id.clone());
        let lands = best.filter(|&index| {
            room_id
                .as_deref()
                .and_then(|id| self.messages(id))
                .is_some_and(|timeline| index < timeline.len())
        });
        match lands {
            Some(index) => self.move_cursor_to(index),
            None => self.status_line = Some("no matches".to_string()),
        }
        Effect::None
    }

    /// Moves to the next (`n`) or previous (`N`) message the search matched.
    ///
    /// Navigation is chronological, not by score: `n` walks down the
    /// conversation from where the cursor already is, wrapping at the end.
    fn jump_search(&mut self, forward: bool) -> Effect {
        if self.search_engine.query().is_empty() {
            return Effect::None;
        }
        self.refresh_search();
        let current = {
            let room_id = self.selected().map(|room| room.room_id.clone());
            room_id
                .as_deref()
                .and_then(|id| self.messages(id))
                .and_then(|timeline| {
                    timeline.iter().position(|message| {
                        Some(message.event_id.as_str()) == self.cursor.as_deref()
                    })
                })
        };
        let indices: Vec<usize> = self
            .search_engine
            .results()
            .iter()
            .map(|found| found.message_index)
            .collect();
        let step = |index: &usize| match current {
            Some(cursor) if forward => *index > cursor,
            Some(cursor) => *index < cursor,
            None => true,
        };
        // Fall back to the far end when nothing lies in that direction: a
        // cursor past the last match wraps to the first, and vice versa.
        let next = if forward {
            indices
                .iter()
                .copied()
                .filter(step)
                .min()
                .or_else(|| indices.iter().copied().min())
        } else {
            indices
                .iter()
                .copied()
                .filter(step)
                .max()
                .or_else(|| indices.iter().copied().max())
        };
        if let Some(index) = next {
            self.move_cursor_to(index);
        }
        Effect::None
    }

    /// Executes the `:` line.
    ///
    /// Every word here is offered by [`crate::autocomplete::COMMANDS`]; the
    /// `every_suggestion_is_a_real_command` test runs each one through here
    /// and fails if the two lists ever part ways. An unknown word is reported
    /// rather than ignored -- a command line that silently does nothing is
    /// how a user concludes the whole feature is broken.
    fn run_command(&mut self) -> Effect {
        let line = self.command_line.take().unwrap_or_default();
        self.command_cursor = 0;
        self.autocomplete.reset();
        self.mode = Mode::Normal;
        let command = line.split_whitespace().next().unwrap_or_default();
        match command {
            "" => Effect::None,
            "q" | "quit" => {
                self.should_quit = true;
                Effect::None
            }
            "help" => {
                self.show_help = !self.show_help;
                Effect::None
            }
            "logout" => Effect::Logout,
            "markread" => match self.selected() {
                Some(room) => Effect::MarkRead(room.room_id.clone()),
                None => {
                    self.status_line = Some("no room selected".to_string());
                    Effect::None
                }
            },
            "noh" => {
                self.search_engine.clear();
                Effect::None
            }
            unknown => {
                self.status_line = Some(format!("unknown command: {unknown}"));
                Effect::None
            }
        }
    }

    /// Takes the selected suggestion from under the `:` line and writes it
    /// into the prompt.
    fn complete_command(&mut self) -> Effect {
        if let Some(completed) = self.autocomplete.apply_selected() {
            self.command_line = Some(completed);
            self.command_cursor = self.autocomplete.cursor();
        }
        Effect::None
    }

    /// Applies an action. Returns the effect the outer loop should perform, so
    /// the draw code stays free of side effects.
    pub fn act(&mut self, action: Action) -> Effect {
        self.dirty = true;
        self.pending = None;
        match action {
            Action::Quit => {
                self.should_quit = true;
                Effect::None
            }
            Action::ForceQuit => {
                self.should_quit = true;
                Effect::None
            }
            Action::Insert => {
                // Entering Insert mode is the whole point of `i`: the composer
                // takes focus *and* keys become text.
                self.pane = Pane::Composer;
                self.mode = Mode::Insert;
                Effect::FocusComposer
            }
            Action::Append | Action::NewLine => {
                self.pane = Pane::Composer;
                self.mode = Mode::Insert;
                Effect::FocusComposer
            }
            Action::Esc => {
                // Leaving an edit or reply abandons it entirely: keeping the
                // draft in the composer would re-send it as a fresh message the
                // next time Enter is pressed in a plain composer. A plain draft
                // is kept, as it has always been.
                if self.composer_note.take().is_some() {
                    self.composer = String::new();
                    self.composer_cursor = 0;
                }
                self.mode = Mode::Normal;
                self.command_line = None;
                self.command_cursor = 0;
                self.autocomplete.reset();
                // An abandoned `/` prompt drops the whole search with it. A
                // committed query -- prompt already closed, highlights on --
                // survives, so leaving a mode never costs the reader their
                // matches; it takes `/` then Enter with nothing typed to clear
                // those.
                if self.search.is_some() {
                    self.search_engine.clear();
                }
                self.search = None;
                self.search_cursor = 0;
                self.pane = if self.pane == Pane::Composer {
                    Pane::Rooms
                } else {
                    self.pane
                };
                Effect::None
            }
            // In the timeline `j`/`k` move the message cursor; everywhere else
            // they keep their list behaviour. A chat keymap where `j` still moved
            // rooms while the conversation was focused would be worse than
            // useless -- no motion key would ever reach the messages.
            Action::Down => {
                if self.mode == Mode::Command && self.command_line.is_some() {
                    self.autocomplete.next();
                } else if self.pane == Pane::Timeline {
                    self.move_cursor(1);
                } else {
                    self.move_selection(1);
                }
                Effect::None
            }
            Action::Up => {
                if self.mode == Mode::Command && self.command_line.is_some() {
                    self.autocomplete.prev();
                } else if self.pane == Pane::Timeline {
                    self.move_cursor(-1);
                } else {
                    self.move_selection(-1);
                }
                Effect::None
            }
            Action::NextRoom => {
                self.move_selection(1);
                Effect::None
            }
            Action::PrevRoom => {
                self.move_selection(-1);
                Effect::None
            }
            Action::FocusLeft => {
                self.pane = Pane::Rooms;
                Effect::None
            }
            Action::FocusRight => {
                self.pane = Pane::Timeline;
                Effect::None
            }
            Action::OpenRoom => {
                let id = self.selected().map(|room| room.room_id.clone());
                match id {
                    Some(room_id) => Effect::OpenRoom(room_id),
                    None => Effect::None,
                }
            }
            Action::EnterCommand => {
                self.mode = Mode::Command;
                self.command_line = Some(String::new());
                self.command_cursor = 0;
                // An empty line matches every command, so opening `:` shows
                // the whole menu -- the prompt is also how a user learns the
                // commands exist.
                self.autocomplete.update_input("", 0);
                Effect::None
            }
            Action::Search => {
                self.mode = Mode::Insert;
                self.pane = Pane::Timeline;
                // Prefill with the committed query, so `/` then a few keys
                // refines the last search the way vim's `/` does.
                let committed = self.search_engine.query().to_string();
                self.search = Some(committed);
                self.search_cursor = self.search.as_ref().map_or(0, |query| query.len());
                Effect::None
            }
            Action::ToggleHelp => {
                self.show_help = !self.show_help;
                Effect::None
            }
            Action::ToggleRoomInfo => {
                self.show_room_info = !self.show_room_info;
                Effect::None
            }
            Action::MarkRead => match self.selected() {
                Some(room) => Effect::MarkRead(room.room_id.clone()),
                None => Effect::None,
            },
            // Enter on an open `/` prompt submits the search; only the
            // composer sends. The two share a mode and a key, so the open
            // prompt is what tells them apart.
            Action::Send if self.search.is_some() => self.submit_search(),
            Action::SearchNext => self.jump_search(true),
            Action::SearchPrev => self.jump_search(false),
            Action::Send => self.send_composer(),
            // `:` line: Enter runs what is written, Tab takes the selected
            // suggestion under it.
            Action::Accept => self.run_command(),
            Action::Complete => self.complete_command(),
            Action::Resync => Effect::Resync,
            Action::Relogin => Effect::Relogin,
            Action::Logout => Effect::Logout,
            Action::OpenLogin => {
                self.open_login_screen();
                Effect::None
            }
            // scrollback counts lines *away* from the newest message, so
            // PageUp (towards the present) has to subtract. The cursor rides
            // along on a page hop, so the selection never points at thin air
            // once the view settles.
            Action::PageDown => {
                self.scrollback = self.scrollback.saturating_add(PAGE);
                if self.pane == Pane::Timeline {
                    self.move_cursor(-(PAGE as isize));
                }
                Effect::None
            }
            Action::PageUp => {
                self.scrollback = self.scrollback.saturating_sub(PAGE);
                if self.pane == Pane::Timeline {
                    self.move_cursor(PAGE as isize);
                }
                Effect::None
            }
            Action::Top => {
                // `g` jumps to the oldest message we hold.
                self.scrollback = u16::MAX;
                if self.pane == Pane::Timeline {
                    self.move_cursor_to_first();
                }
                Effect::None
            }
            Action::Bottom => {
                // `G` jumps to the newest message we hold.
                self.scrollback = 0;
                if self.pane == Pane::Timeline {
                    self.move_cursor_to_last();
                }
                Effect::None
            }
            Action::DeleteMessage => self.delete_cursor_message(),
            Action::EditMessage => self.edit_cursor_message(),
            Action::ReplyToMessage => self.reply_to_cursor_message(),
            Action::ReactToMessage => self.react_to_cursor_message(),
            _ => Effect::None,
        }
    }

    /// Reacts to the message the cursor points at, or removes the reaction.
    ///
    /// The same key does both: the reader's own annotation on a message is a
    /// toggle, and a second `r` has to take the first back. Removal goes
    /// through redaction because that is the only way Matrix has to unpublish
    /// one of your own events -- there is no "unreact".
    fn react_to_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press r".to_string());
            self.dirty = true;
            return Effect::None;
        };

        match message
            .reactions
            .iter()
            .find(|reaction| reaction.is_own && reaction.key == REACTION_KEY)
        {
            Some(own) => Effect::Redact {
                room_id,
                event_id: own.event_id.clone(),
            },
            None => Effect::React {
                room_id,
                target_event_id: message.event_id.clone(),
                key: REACTION_KEY.to_string(),
            },
        }
    }

    /// Redacts the message the cursor points at, when it is the user's own.
    ///
    /// The authorship check is duplicated here and in the SDK's edit path for a
    /// reason: redaction has no such check, and pressing `d` on someone else's
    /// message would otherwise round-trip to the server only to be refused --
    /// confusing just when the user is sure they did nothing wrong.
    fn delete_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press d".to_string());
            self.dirty = true;
            return Effect::None;
        };
        if !message.is_own {
            self.status_line = Some("only your own messages can be deleted".to_string());
            self.dirty = true;
            return Effect::None;
        }
        Effect::Redact {
            room_id,
            event_id: message.event_id.clone(),
        }
    }

    /// Starts rewriting the message under the cursor, if it is the user's own.
    ///
    /// The old body becomes the draft so the user edits what is on screen
    /// instead of retyping it. Enter then sends an edit (see
    /// [`App::send_composer`]); Esc throws the draft away.
    fn edit_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press e".to_string());
            self.dirty = true;
            return Effect::None;
        };
        if !message.is_own {
            self.status_line = Some("only your own messages can be edited".to_string());
            self.dirty = true;
            return Effect::None;
        }

        // Copy the row out before borrowing `self` mutably below: the cursor
        // borrow ends here, so the draft and the target are owned strings.
        let draft = message.body.clone();
        let event_id = message.event_id.clone();
        self.composer = draft.clone();
        // A byte offset, like every cursor in the app: `chars().count()`
        // points inside the last character as soon as the draft holds an
        // accent or an emoji, and the next typed character panics on it.
        self.composer_cursor = self.composer.len();
        self.composer_note = Some(ComposerNote::Editing { room_id, event_id });
        self.pane = Pane::Composer;
        self.mode = Mode::Insert;
        Effect::FocusComposer
    }

    /// Starts answering the message under the cursor.
    ///
    /// The composer starts empty; Enter sends the reply and Esc cancels it.
    fn reply_to_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press R".to_string());
            self.dirty = true;
            return Effect::None;
        };

        // Own the target before touching `self` mutably: `cursor_message`
        // borrows `self`, and the composer write below needs it exclusively.
        let target_event_id = message.event_id.clone();
        let sender = message.sender.clone();
        self.composer = String::new();
        self.composer_cursor = 0;
        self.composer_note = Some(ComposerNote::Reply {
            room_id,
            target_event_id,
            sender,
        });
        self.pane = Pane::Composer;
        self.mode = Mode::Insert;
        Effect::FocusComposer
    }

    /// Label shown before the draft when the composer is rewriting or answering
    /// a message, so an edit is not mistaken for a fresh send.
    fn composer_note_label(&self) -> Option<String> {
        match &self.composer_note {
            Some(ComposerNote::Editing { .. }) => Some("editing: ".to_string()),
            Some(ComposerNote::Reply { sender, .. }) => Some(format!("reply to {sender}: ")),
            None => None,
        }
    }

    /// Emits a send effect for whatever is in the composer.
    ///
    /// The draft is cleared here rather than after the daemon acks, because the
    /// message still shows up in the timeline on the next sync: keeping the text
    /// around "until it works" would mean retyping a message the user can
    /// already see on screen. Refusing an empty send is the same rule the daemon
    /// applies, so Enter on an empty composer does not leave Insert mode.
    fn send_composer(&mut self) -> Effect {
        let note_room = self.composer_note.as_ref().map(ComposerNote::room_id);
        let Some(room) = note_room
            .map(str::to_string)
            .or_else(|| self.selected().map(|room| room.room_id.clone()))
        else {
            self.status_line = Some("no room selected".to_string());
            return Effect::None;
        };

        let body = std::mem::take(&mut self.composer);
        self.composer_cursor = 0;
        if body.trim().is_empty() {
            return Effect::None;
        }

        // Back to Normal on a real send only: the user is done typing and
        // leaving the cursor in the composer would invite a second message.
        self.mode = Mode::Normal;
        match self.composer_note.take() {
            // The target room and event are the ones recorded when the edit or
            // reply started, not whichever room is selected now.
            Some(ComposerNote::Editing { room_id, event_id }) => Effect::Edit {
                room_id,
                event_id,
                new_body: body,
            },
            Some(ComposerNote::Reply {
                room_id,
                target_event_id,
                ..
            }) => Effect::Reply {
                room_id,
                target_event_id,
                body,
            },
            None => Effect::Send {
                room_id: room,
                body,
            },
        }
    }

    /// Moves the room selection, clamped to the list.
    ///
    /// Clamping rather than wrapping: vim's `j` at the last line sticks, and a
    /// room list that silently wraps makes it easy to send a message to the
    /// wrong conversation.
    fn move_selection(&mut self, delta: isize) {
        if self.status.rooms.is_empty() {
            self.selected_room = 0;
            return;
        }
        let last = self.status.rooms.len() - 1;
        let next = self.selected_room as isize + delta;
        self.selected_room = next.clamp(0, last as isize) as usize;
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
    /// Answer a message the cursor points at.
    Reply {
        room_id: String,
        target_event_id: String,
        body: String,
    },
    Resync,
    Relogin,
    Logout,
    Login {
        user: String,
        password: String,
    },
    /// Move the terminal cursor into the composer, so typing feels immediate
    /// instead of having to infer the insertion point from the highlight.
    FocusComposer,
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    // Re-run the search before anything is laid out: an open prompt drives it
    // from what is being typed, a committed query from itself, and both need
    // the current timeline for highlights, counts and any later jump.
    app.refresh_search();

    let area = frame.area();
    let styles = app.styles;

    // Paint the whole background first, otherwise terminal padding between
    // cells shows through as the default background and the UI looks broken on
    // light themes.
    let backdrop = Block::default().style(styles.background);
    frame.render_widget(backdrop, area);

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vertical_constraints(app))
        .split(area);

    draw_header(frame, app, rows[0]);
    draw_body(frame, app, rows[1]);

    // The prompt row only exists when there is something to type into, and
    // the suggestion row only under an open `:` line with something to show.
    // Both conditions come from the same helpers that shaped the layout, so
    // the rows cannot point at the wrong strip.
    let last = rows.len() - 1;
    if shows_prompt(app) {
        let offset = if shows_suggestions(app) { 2 } else { 1 };
        draw_prompt(frame, app, rows[last - offset]);
        if shows_suggestions(app) {
            draw_suggestions(frame, app, rows[last - 1]);
        }
    }

    draw_hint_bar(frame, app, rows[last]);

    if app.mode == Mode::Login {
        draw_login(frame, app, area);
        return;
    }
    if app.show_help {
        draw_help(frame, app, area);
    }
}

/// Whether the frame has a row for the composer, `:` line or `/` prompt.
fn shows_prompt(app: &App) -> bool {
    app.pane == Pane::Composer || app.command_line.is_some() || app.search.is_some()
}

/// Whether the frame has a row of suggestions under the prompt.
fn shows_suggestions(app: &App) -> bool {
    app.command_line.is_some() && !app.autocomplete.filtered_suggestions().is_empty()
}

/// Header, body, optional prompt, optional suggestions, hint bar.
fn vertical_constraints(app: &App) -> Vec<Constraint> {
    let mut out = vec![Constraint::Length(1), Constraint::Min(0)];
    if shows_prompt(app) {
        out.push(Constraint::Length(1));
    }
    if shows_suggestions(app) {
        out.push(Constraint::Length(1));
    }
    out.push(Constraint::Length(1));
    out
}

/// The composer, `:` line and `/` prompt.
fn draw_prompt(frame: &mut Frame, app: &mut App, area: Rect) {
    let styles = &app.styles;
    let (marker, text, cursor, focused) = if let Some(query) = &app.search {
        ("/", query, app.search_cursor, true)
    } else if let Some(command) = &app.command_line {
        (":", command, app.command_cursor, true)
    } else {
        let composing = app.mode == Mode::Insert;
        ("", &app.composer, app.composer_cursor, composing)
    };

    let mut spans = vec![Span::styled(marker, styles.accent)];
    // An edit or reply spends the whole composing pass in a second mode; the
    // label says so up front, instead of leaving a bare draft that could pass
    // for a new message.
    let note = if marker.is_empty() {
        app.composer_note_label()
    } else {
        None
    };
    let note_width = note
        .as_ref()
        .map(|label| UnicodeWidthStr::width(label.as_str()))
        .unwrap_or(0);
    if let Some(label) = &note {
        spans.push(Span::styled(label.clone(), styles.muted));
    }
    if !focused && text.is_empty() {
        spans.push(Span::styled(
            if marker.is_empty() {
                "press i to write a message"
            } else {
                "type a command"
            },
            styles.faint,
        ));
    } else {
        spans.push(Span::styled(text.clone(), styles.foreground));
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

    // Park the real cursor in the prompt while it is focused, so a blinking
    // cursor confirms where the next character will land.
    if !focused {
        return;
    }
    let prefix = &text[..cursor.min(text.len())];
    let cells = UnicodeWidthStr::width(marker) + note_width + UnicodeWidthStr::width(prefix);
    let x = (area.x as usize + cells).min(area.x as usize + area.width.saturating_sub(1) as usize)
        as u16;
    frame.set_cursor_position((x, area.y));
    app.focus_composer = false;
}

/// The commands matching what is typed, on the row under the `:` prompt.
///
/// The selected word carries its description so the list teaches while it
/// completes; the rest are bare faint words, wide apart enough to read as
/// separate options rather than a sentence.
fn draw_suggestions(frame: &mut Frame, app: &App, area: Rect) {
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
        Connection::Syncing => Span::styled("synchro initiale…", styles.muted),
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

fn draw_body(frame: &mut Frame, app: &mut App, area: Rect) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(28),
            Constraint::Min(0),
            Constraint::Length(1), // focus bar
        ])
        .split(area);

    draw_room_list(frame, app, columns[0]);
    draw_timeline(frame, app, columns[1]);

    // A single-column bar on the left edge of the timeline marks focus without
    // needing a thick border.
    if app.pane == Pane::Timeline {
        frame.render_widget(Block::default().style(app.styles.focus_bar), columns[2]);
    }
}

fn draw_room_list(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    let focused = app.pane == Pane::Rooms;

    let border = if focused {
        styles.focus_border
    } else {
        styles.normal_border
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(border)
        .title(Span::styled(" rooms ", styles.muted))
        .style(styles.surface);

    if app.status.rooms.is_empty() {
        let hint = match &app.connection {
            Connection::Offline(reason) => format!("no rooms\n\n{reason}"),
            _ => "no rooms".to_string(),
        };
        frame.render_widget(Paragraph::new(hint).block(block).style(styles.faint), area);
        return;
    }

    let items: Vec<ListItem> = app
        .status
        .rooms
        .iter()
        .enumerate()
        .map(|(index, room)| room_item(app, index, room, focused))
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_style(if focused {
            styles.selection_focused
        } else {
            styles.selection
        })
        .highlight_symbol("");

    let mut state = ratatui::widgets::ListState::default();
    state.select(Some(app.selected_room));
    frame.render_stateful_widget(list, area, &mut state);
}

/// How deep the sidebar indents. Beyond this the tree still nests in order,
/// but the indent stops growing: at 28% of the width a name has to stay
/// readable, and space-inside-space-inside-space chains are vanishingly rare.
const MAX_TREE_DEPTH: usize = 4;

fn room_item<'a>(app: &App, index: usize, room: &'a RoomSummary, focused: bool) -> ListItem<'a> {
    let styles = &app.styles;

    // Vim-style room numbers: the first nine rooms get a jump target.
    // They stay in one column no matter how deep the row nests, so the digits
    // never wander as the tree grows.
    let number = match index {
        0..=8 => format!("{} ", index + 1),
        _ => "  ".to_string(),
    };

    // A space is a heading, not a conversation: the folder says so before the
    // name does. Everything else falls back to the kind glyph.
    let glyph = if room.is_space {
        "\u{f07b}"
    } else {
        match room.kind {
            RoomKind::Direct => "\u{f1013}",
            RoomKind::Group => "\u{f10b6}",
            RoomKind::LowPriority => "\u{f1012}",
        }
    };

    // The daemon published `depth`; the sidebar only draws it, so the tree
    // has exactly one implementation (and one set of tests).
    let indent = "  ".repeat((room.depth as usize).min(MAX_TREE_DEPTH));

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
        Span::styled(indent, styles.faint),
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

    let _ = focused;
    ListItem::new(Line::from(spans))
}

fn draw_timeline(frame: &mut Frame, app: &mut App, area: Rect) {
    let styles = &app.styles;
    let focused = app.pane == Pane::Timeline;

    let border = if focused {
        styles.focus_border
    } else {
        styles.normal_border
    };
    let title = match app.selected() {
        Some(room) => format!(" {} ", room.name),
        None => " timeline ".to_string(),
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(border)
        .title(Span::styled(title, styles.muted))
        .style(styles.background);

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Real messages when the daemon has sent any, and the room's preview
    // otherwise. The fallback matters for a TUI that attaches mid-sync: showing
    // "no messages yet" for a room with forty unread would read as data loss,
    // and the preview is already in the status the daemon published.
    let available = inner.height as usize;

    let (body, cursor_line) = match selected_messages(app) {
        Some(messages) if !messages.is_empty() => {
            let (body, cursor_line) = render_messages(
                messages,
                styles,
                &app.theme,
                available,
                app.cursor.as_deref(),
                app.search_engine.query(),
            );
            (body, cursor_line)
        }
        _ => {
            (
                match app.selected() {
                    // Aligned to the same gutter as a real message row, so the text starts
                    // where the timeline would have started. The label used to be the bare
                    // word "preview", which read as a sender name and collided with the
                    // "preview" connection indicator in the header.
                    Some(room) if !room.preview.is_empty() => {
                        let blank = Span::styled(" ".repeat(CLOCK_COLUMNS + 1), styles.faint);
                        let label = Span::styled(
                            format!("{:<SENDER_COLUMNS$}  ", "last message"),
                            styles.muted,
                        );
                        let text = Span::styled(room.preview.clone(), styles.foreground);
                        vec![Line::from(vec![blank, label, text])]
                    }
                    Some(_) => vec![Line::from(Span::styled(
                        "no messages yet — scroll up once the daemon catches up",
                        styles.faint,
                    ))],
                    None => vec![Line::from(Span::styled(
                        "select a room on the left",
                        styles.faint,
                    ))],
                },
                None,
            )
        }
    };

    // While scrolled back, skip the newest lines off the top. Scrollback counts
    // backwards from the bottom, so the window walks toward older messages.
    // A pane shorter than its own content still has to draw something, so the
    // window start is clamped rather than allowed to underflow.
    let window = body.len().min(available);
    let skipped = (app.scrollback as usize).min(body.len().saturating_sub(window));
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
                app.scrollback = (body.len() - window - line) as u16;
            } else if line >= start + window {
                // Cursor below the window: push the view down to it, cursor on
                // the bottom line. `start + window` is the row after the last
                // visible one, so a cursor at the very bottom edge already sits
                // inside the window and needs no fix.
                let anchored = line
                    .saturating_add(1)
                    .saturating_sub(window)
                    .min(body.len().saturating_sub(window));
                app.scrollback = (body.len() - window - anchored) as u16;
            }
        }
        // Consumed here, whether or not the cursor needed moving: the motion
        // that latched it has already been answered.
        app.view_follows_cursor = false;
    }
    let skipped = (app.scrollback as usize).min(body.len().saturating_sub(window));
    let start = body.len() - window - skipped;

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

    frame.render_widget(Paragraph::new(visible).style(styles.background), inner);
}

/// The messages for the selected room, if the daemon has sent any.
fn selected_messages(app: &App) -> Option<&VecDeque<Message>> {
    let room = app.selected()?;
    app.messages(&room.room_id)
}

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

/// Width of the sender column, so message bodies all start at the same column.
const SENDER_COLUMNS: usize = 12;
/// Width of the clock column: "HH:MM" plus the gap after it.
const CLOCK_COLUMNS: usize = 5;

/// Pads or truncates to `width` display columns.
fn pad_to(text: &str, width: usize) -> String {
    if text.chars().count() >= width {
        return text
            .chars()
            .take(width.saturating_sub(1))
            .collect::<String>()
            + "…";
    }
    format!("{text}{}", " ".repeat(width - text.chars().count()))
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
fn clock_label(timestamp: u64) -> String {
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

fn utc_label(timestamp: u64) -> String {
    format!(
        "{:02}:{:02}",
        (timestamp / 3600) % 24,
        (timestamp / 60) % 60
    )
}

/// Formats messages into styled lines, newest last.
///
/// A message body is rendered as one line per source line: wrapping would need
/// the pane width, which changes with every terminal resize, and a viewport that
/// shifts under the cursor is worse than a long line the user can scroll.
/// Reactions grouped by key, in first-seen order, with a count.
///
/// Grouped rather than listed: three people reacting 👍 is one glyph with a
/// number, not three identical emoji in a row. Order is first-seen rather than
/// alphabetical so the line does not reorder itself when a new key arrives.
fn reaction_summary(reactions: &[Reaction]) -> Vec<(&str, usize)> {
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
/// Resolved against the rows on screen first: a reply sent by this client
/// carries no fallback text, and the message it answers is almost always the
/// row just above it. The daemon-parsed fallback covers the other case -- a
/// reply whose target was never backfilled, or fell out of history.
///
/// A target that failed to decrypt is not quoted: its body is a placeholder,
/// and the fallback the *sending* client wrote (which decrypts as part of this
/// reply) is the only readable text left.
fn reply_quote(message: &Message, messages: &VecDeque<Message>) -> Option<String> {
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

    let quoted = body.lines().next().unwrap_or("").trim();
    match (author.is_empty(), quoted.is_empty()) {
        (true, true) => None,
        (false, true) => Some(author),
        (true, false) => Some(format!("\"{quoted}\"")),
        (false, false) => Some(format!("{author}: \"{quoted}\"")),
    }
}

fn render_messages(
    messages: &VecDeque<Message>,
    styles: &Styles,
    theme: &Theme,
    height: usize,
    cursor: Option<&str>,
    search_query: &str,
) -> (Vec<Line<'static>>, Option<usize>) {
    let mut lines = Vec::new();
    let mut cursor_line = None;

    // Blank gutter matching "HH:MM " plus the padded sender field and its gap.
    let indent = " ".repeat(CLOCK_COLUMNS + SENDER_COLUMNS + 3);
    let indent_span = Span::styled(indent.clone(), styles.muted);

    for message in messages {
        let label = if message.is_own {
            "you"
        } else {
            &message.sender
        };

        let selected = cursor == Some(message.event_id.as_str());

        // Render message body with markdown
        let body_lines = if message.decrypted {
            markdown_to_lines(&message.body, theme)
        } else {
            // An undecryptable message must be visibly different
            vec![Line::from(vec![Span::styled(
                "message could not be decrypted",
                styles.danger,
            )])]
        };

        // Fixed-width columns, so every message body starts on the same column
        // and a wrapped line lines up under its own first line.
        let clock = clock_label(message.timestamp);
        let sender_field = pad_to(label, SENDER_COLUMNS);
        let clock_span = Span::styled(format!("{clock} "), styles.faint);
        let sender_span = Span::styled(format!("{sender_field}  "), styles.muted);

        // Where this row starts: the cursor highlight and the thread marker
        // both land on the first line, whether that is a quote or the body.
        let first_line_idx = lines.len();

        if let Some(quote) = reply_quote(message, messages) {
            // `HH:MM  sender │ author: "quoted line"`, then the answer itself
            // indented under the `│`: the quote reads as one column, the
            // reply as the next, and neither overlaps the other.
            lines.push(Line::from(vec![
                clock_span.clone(),
                sender_span.clone(),
                Span::styled("│ ", styles.muted),
                Span::styled(quote, styles.faint),
            ]));
            for md_line in &body_lines {
                lines.push(Line::from(
                    std::iter::once(indent_span.clone())
                        .chain(md_line.spans.iter().cloned())
                        .collect::<Vec<_>>(),
                ));
            }
        } else {
            for (index, md_line) in body_lines.iter().enumerate() {
                let line = if index == 0 {
                    let mut spans = vec![clock_span.clone(), sender_span.clone()];
                    // Append markdown-rendered spans
                    spans.extend(md_line.spans.iter().cloned());
                    Line::from(spans)
                } else {
                    // Continuation lines are indented
                    let mut spans = vec![indent_span.clone()];
                    spans.extend(md_line.spans.iter().cloned());
                    Line::from(spans)
                };
                lines.push(line);
            }
        }

        // The cursor highlight lands on the message's first line.
        if selected && lines.len() > first_line_idx {
            cursor_line = Some(first_line_idx);
        }

        // Reactions on their own line, grouped under the row they annotate.
        if !message.reactions.is_empty() {
            let mut spans = vec![
                indent_span.clone(),
                Span::styled("└── [Reactions: ", styles.muted),
            ];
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

        // Thread marker on the row's first line, wherever the body ended.
        if message.thread_root.is_some()
            && let Some(first_line) = lines.get_mut(first_line_idx)
        {
            first_line.spans.push(Span::styled(" 🧵", styles.muted));
        }
    }

    // Trimming from the front keeps the newest visible
    if height > 0 && lines.len() > height * 2 {
        let trimmed = lines.len() - height * 2;
        lines.drain(..trimmed);
        cursor_line = cursor_line.and_then(|index| index.checked_sub(trimmed));
    }

    // The query glows wherever it appears -- body, quote, reaction line --
    // because all of them are text the reader sees. Applied after trimming so
    // only rows that will be drawn pay for the scan.
    if !search_query.is_empty() {
        for line in &mut lines {
            highlight_query(line, search_query, styles.search_match);
        }
    }

    (lines, cursor_line)
}

/// Byte ranges where `query` occurs in `text`, ignoring ASCII case.
///
/// Case folding that changed byte lengths would shift every later offset, so
/// text whose lowercase form differs in length is left unhighlighted rather
/// than highlighted in the wrong place. An empty query would match at every
/// position forever, so it is refused outright.
fn query_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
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
fn highlight_query(line: &mut Line, query: &str, style: Style) {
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

fn draw_hint_bar(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;

    // The `:` line and the `/` prompt have their own row (see `draw_prompt`),
    // so the hint bar keeps showing shortcuts underneath them rather than
    // repeating the prompt.
    let mode = app.mode;
    let mut spans = vec![
        Span::styled(format!(" {} ", mode.label()), styles.mode(mode)),
        Span::raw(" "),
    ];
    if app.command_line.is_some() {
        // While the `:` line is open every ordinary key is text: the bar
        // advertises the keys that still act instead of ones that would just
        // type themselves into the line.
        spans.extend([
            Span::styled("enter", styles.help_key),
            Span::styled(" run  ", styles.help_text),
            Span::styled("tab", styles.help_key),
            Span::styled(" complete  ", styles.help_text),
            Span::styled("up/down", styles.help_key),
            Span::styled(" pick  ", styles.help_text),
            Span::styled("esc", styles.help_key),
            Span::styled(" cancel  ", styles.help_text),
            // Ctrl-c is intercepted before the keymap, so it keeps quitting
            // even here.
            Span::styled("Ctrl-c", styles.help_key),
            Span::styled(" quit", styles.help_text),
        ]);
    } else {
        spans.extend([
            Span::styled("i", styles.help_key),
            Span::styled(" compose  ", styles.help_text),
            Span::styled("/", styles.help_key),
            Span::styled(" search  ", styles.help_text),
            Span::styled(":", styles.help_key),
            Span::styled(" command  ", styles.help_text),
            Span::styled("j/k", styles.help_key),
            Span::styled(" rooms  ", styles.help_text),
            Span::styled("?", styles.help_key),
            Span::styled(" help  ", styles.help_text),
            // Both are real, for different reasons. `q` is the keymap binding
            // in Normal mode; Ctrl-c is handled before the keymap so it quits
            // in every mode. The earlier bar showed only Ctrl-c, which reads
            // as "the only way out is a control chord" -- and the preview
            // banner already said `q`.
            Span::styled("q", styles.help_key),
            Span::styled("/", styles.help_key),
            Span::styled("Ctrl-c", styles.help_key),
            Span::styled(" quit", styles.help_text),
        ]);
    }

    // `n` only means "next match" while a search is active to walk; on a
    // closed timeline the key does nothing and the hint would be a lie. An
    // open prompt of either kind eats the keystroke as text, so the hint
    // disappears with them.
    if app.search.is_none() && app.command_line.is_none() && !app.search_engine.query().is_empty() {
        spans.push(Span::styled("n", styles.help_key));
        spans.push(Span::styled(" next match  ", styles.help_text));
    }

    if let Some(line) = &app.status_line {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(line.clone(), styles.danger));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(styles.background),
        area,
    );
}

/// Width of the key column in the help popup.
const HELP_KEY_COLUMN: usize = 12;
/// Number of binding columns in the help popup.
const HELP_COLUMNS: usize = 2;

/// The key as a user would write it, for the help popup and `aura keymap`.
pub fn render_key(key: &crate::keymap::Key) -> String {
    match key {
        crate::keymap::Key::Char(c) => c.to_string(),
        crate::keymap::Key::Named(name) => name.clone(),
        crate::keymap::Key::Modified { modifier, key } => format!("{modifier}-{key}"),
    }
}

/// Lays the help out, category by category, in `HELP_COLUMNS` columns per
/// group (top to bottom then across).
///
/// A single ungrouped column overflowed the popup and silently dropped most of
/// the bindings: ratatui clips the overflow, so the last few keys simply did
/// not exist as far as anyone reading the help could tell. Grouping keeps each
/// category compact enough to stay out of the popup's overflow while staying
/// browsable.
fn help_lines(
    groups: &[(
        crate::keymap::Category,
        Vec<(crate::keymap::Key, crate::keymap::Action)>,
    )],
    styles: &Styles,
    column_width: usize,
) -> Vec<Line<'static>> {
    let key_width = HELP_KEY_COLUMN.min(column_width.saturating_sub(1));
    let text_width = column_width.saturating_sub(key_width + 1);

    let mut lines = vec![
        Line::from(Span::styled(" keys", styles.accent)),
        Line::from(Span::raw("")),
    ];

    for (category, bindings) in groups {
        if bindings.is_empty() {
            continue;
        }
        lines.push(Line::from(Span::styled(
            format!(" {}", category.label()),
            styles.accent,
        )));

        let per_column = bindings.len().div_ceil(HELP_COLUMNS).max(1);
        for row in 0..per_column {
            let mut spans = Vec::new();
            for column in 0..HELP_COLUMNS {
                let Some((key, action)) = bindings.get(row + column * per_column) else {
                    break;
                };
                if column > 0 {
                    // Pad out the previous cell before opening the next one, so the
                    // second column starts at a fixed offset.
                    let used = key_width + text_width;
                    spans.push(Span::raw(" ".repeat(column_width.saturating_sub(used))));
                }
                spans.push(Span::styled(
                    format!("{:<key_width$}", render_key(key)),
                    styles.help_key,
                ));
                spans.push(Span::styled(
                    format!("{:<text_width$}", action.describe()),
                    styles.help_text,
                ));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(Span::raw("")));
    }

    lines
}

fn draw_help(frame: &mut Frame, app: &App, area: Rect) {
    let styles = &app.styles;
    // A grouped listing: a header row per category plus its entries, so the
    // height depends on the rendered lines rather than a flat binding count.
    let width = area.width.saturating_sub(4).max(20);
    let column_width =
        usize::from(width.saturating_sub(2) / HELP_COLUMNS as u16).max(HELP_KEY_COLUMN + 2);
    let lines = help_lines(
        &app.keymap.bindings_by_category(app.mode),
        styles,
        column_width,
    );
    // The border eats two rows on top of the lines themselves.
    let wanted = lines.len() + 2;
    let height = (wanted as u16).min(area.height.saturating_sub(2).max(8));
    let popup = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    // Clear so the popup does not show the room list through its own background,
    // and give the paragraph the surface itself so every row of text sits on an
    // opaque fill even where the border alone would not carry one.
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).style(styles.surface).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(ratatui::widgets::BorderType::Rounded)
                .border_style(styles.focus_border)
                .title(Span::styled(
                    format!(" {} mode ", app.mode_label()),
                    styles.accent,
                ))
                .style(styles.surface),
        ),
        popup,
    );
}

impl App {
    fn mode_label(&self) -> &'static str {
        match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
            Mode::Login => "login",
        }
    }
}

/// `1234` stays `1234`, but `1500` becomes `1.5k` so the badge never widens the
/// bar unpredictably.
fn compact(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=9_999 => format!("{:.1}k", value as f64 / 1000.0),
        _ => format!("{}k", value / 1000),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        App, Connection, Edit, Effect, HISTORY, LoginFocus, Message, PAGE, PENDING_EDITS,
        PENDING_REACTIONS, Pane, Reaction, Styles, compact, query_ranges, render_messages,
    };
    use crate::keymap::{Action, Key, Mode};
    use crate::ui::REACTION_KEY;
    use aura_core::{Phase, RoomCounts, RoomKind, RoomSummary, Status};
    use aura_theme::Theme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::text::Line;
    use std::collections::VecDeque;

    fn room(id: &str, name: &str, unread: u64, mentions: u64) -> RoomSummary {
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
        }
    }

    fn app_with(rooms: Vec<RoomSummary>) -> App {
        App::new(
            Theme::default(),
            Status {
                connected: true,
                rooms,
                ..Status::default()
            },
        )
    }

    /// Flattens a `TestBackend` into text so assertions can look for a message.
    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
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

    fn message(sender: &str, body: &str, decrypted: bool) -> Message {
        Message {
            event_id: format!("$e-{sender}-{body}"),
            sender: sender.into(),
            body: body.into(),
            timestamp: 1,
            decrypted,
            is_own: sender == "@me:matrix.org",
            thread_root: None,
            reply: None,
            reactions: Vec::new(),
        }
    }

    /// A row with an explicit id and timestamp, for merge tests.
    fn row(event_id: &str, timestamp: u64, body: &str) -> Message {
        Message {
            event_id: event_id.into(),
            sender: "@ana:matrix.org".into(),
            body: body.into(),
            timestamp,
            decrypted: true,
            is_own: false,
            thread_root: None,
            reply: None,
            reactions: Vec::new(),
        }
    }

    /// A row that answers `in_reply_to`, the way this client's own replies
    /// arrive: relation without fallback text.
    fn reply_row(event_id: &str, timestamp: u64, body: &str, in_reply_to: &str) -> Message {
        let mut message = row(event_id, timestamp, body);
        message.reply = Some(aura_core::ReplyQuote {
            in_reply_to: in_reply_to.into(),
            author: None,
            body: None,
        });
        message
    }

    fn daemon_message(room_id: &str, sender: &str, body: &str) -> aura_core::Event {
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

    fn reaction(event_id: &str, sender: &str, key: &str, is_own: bool) -> Reaction {
        Reaction {
            event_id: event_id.into(),
            sender: sender.into(),
            key: key.into(),
            is_own,
        }
    }

    fn edit(event_id: &str, body: &str) -> Edit {
        Edit {
            event_id: event_id.into(),
            sender: "@ana:matrix.org".into(),
            body: body.into(),
            decrypted: true,
        }
    }

    /// Flatten one rendered line back to text, for assertions on layout.
    fn line_text(line: &ratatui::text::Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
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
        assert_eq!(app.scrollback, u16::MAX, "g shows the oldest lines");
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
            }
        );
        assert_eq!(app.composer_note, None);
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
        let indent = " ".repeat(super::CLOCK_COLUMNS + super::SENDER_COLUMNS + 3);
        assert_eq!(
            annotations,
            format!("{indent}└── [Reactions: 👍 2, ❤️ 1]"),
            "one line, one style, grouped counts"
        );
        assert!(
            lines[1].spans.iter().all(|span| span.style == styles.muted),
            "no own-vs-other distinction any more"
        );
        assert!(
            !annotations.contains("salut"),
            "reactions are their own line, not spliced into the body"
        );
    }

    /// A reply built by this client has no fallback text on the wire; the
    /// quote has to come from the target sitting right above it.
    #[test]
    fn a_reply_quotes_the_target_above_it_and_indents_its_body() {
        let mut timeline = VecDeque::new();
        timeline.push_back(row("$m1", 1, "On se voit à quelle heure ?"));
        timeline.push_back(reply_row("$m2", 2, "À 15h devant le café !", "$m1"));

        let styles = Styles::new(&Theme::default());
        let theme = Theme::default();
        let (lines, _) = render_messages(&timeline, &styles, &theme, 0, None, "");

        assert_eq!(
            lines.len(),
            3,
            "the target row, then the quote line and the answer"
        );
        let quote_line = line_text(&lines[1]);
        assert!(
            quote_line.contains("│ @ana:matrix.org: \"On se voit à quelle heure ?\""),
            "the quote names who said it, got: {quote_line}"
        );

        let indent = " ".repeat(super::CLOCK_COLUMNS + super::SENDER_COLUMNS + 3);
        let body_line = line_text(&lines[2]);
        assert!(
            body_line.starts_with(&indent),
            "the answer sits under the │, got: {body_line}"
        );
        assert!(body_line.contains("À 15h devant le café !"));
        assert!(
            !quote_line.contains("À 15h"),
            "the answer does not share the quote's line"
        );

        // The cursor highlights the row's first line, the quote, not the body.
        let (_, cursor_line) = render_messages(&timeline, &styles, &theme, 0, Some("$m2"), "");
        assert_eq!(cursor_line, Some(1), "the quote line is the row");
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

        let quote_line = line_text(&lines[1]);
        assert!(
            quote_line.contains("│ you: \"je fais les courses\""),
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

        assert_eq!(lines.len(), 2, "quote line and answer line");
        assert!(
            line_text(&lines[0]).contains("│ @bob:matrix.org: \"On se voit à quelle heure ?\""),
            "got: {}",
            line_text(&lines[0])
        );
    }

    /// Neither the target nor a fallback is readable: showing a bare `│`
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
        assert!(!line_text(&lines[0]).contains('│'));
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
        app.scrollback = u16::MAX;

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
        // The draft is dropped either way: the daemon would ignore it, and
        // leaving it on screen implies there is something to resend.
        assert!(app.composer.is_empty());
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
    /// the window manager put behind the terminal instead of on the theme. The
    /// backdrop paints the whole screen first, which is what makes the UI work
    /// on such a terminal; this guards against any later widget -- most easily
    /// the `Clear` in the help popup -- clearing a patch back to the default.
    #[test]
    fn every_drawn_cell_has_an_opaque_background() {
        let mut app = app_with(vec![room("!a", "Ana", 3, 1)]);
        app.show_help = true;
        app.search = Some("h".to_string());

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();

        let buffer = terminal.backend().buffer();
        let transparent: Vec<String> = buffer
            .content()
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.bg == ratatui::style::Color::Reset)
            .map(|(index, cell)| format!("{index}: {:?}", cell.symbol()))
            .collect();
        assert!(
            transparent.is_empty(),
            "{} cells have no background, so a transparent terminal would \
             show through: {}",
            transparent.len(),
            transparent
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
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
            rendered.contains("synchro initiale"),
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

    #[test]
    fn draws_the_room_list_and_marks_unread_rooms() {
        let mut app = app_with(vec![room("!a", "Ana", 3, 1), room("!b", "Quartier", 2, 0)]);
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();

        let rendered = terminal.backend().to_string();
        assert!(rendered.contains("Ana"), "room name should render");
        assert!(rendered.contains("Quartier"));
        // Both badge and hint bar are exercised.
        assert!(rendered.contains("rooms"));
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
    fn draws_the_help_popup_over_the_content() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        // The popup border proves it drew over the room list rather than
        // beside it.
        assert!(rendered.contains("keys"));
        assert!(rendered.contains("normal mode"));
        // Whatever fits in the window must be a real binding/description pair,
        // not a truncated fragment.
        assert!(
            rendered.contains("scroll down") || rendered.contains("scroll up"),
            "expected at least one binding description in the popup"
        );
    }

    #[test]
    fn help_popup_is_grouped_by_category() {
        let mut app = app_with(vec![room("!a", "Ana", 0, 0)]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 60)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        // Every category that has at least one binding must appear as a
        // header, in display order, so the popup is browsable rather than one
        // long alphabetical list.
        for category in crate::keymap::Category::all() {
            assert!(
                rendered.contains(category.label()),
                "help should show the {} group",
                category.label()
            );
        }
    }

    #[test]
    fn help_popup_scrolls_when_the_binding_list_overflows() {
        // Every normal-mode binding is listed; a short terminal must clip
        // rather than panic or silently drop the whole popup.
        let mut app = app_with(vec![]);
        app.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        assert!(terminal.backend().to_string().contains("keys"));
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
    fn keymap_lookup_reaches_the_action() {
        let app = app_with(vec![]);
        assert_eq!(
            app.keymap.lookup(Mode::Normal, &Key::Char('j')),
            Some(Action::Down)
        );
    }

    #[test]
    fn the_login_screen_prefills_the_account_and_forgets_the_password() {
        // Every way in shares one door: after a logout or a rejected session
        // the last username is the likely next one, while the password of the
        // attempt that just failed has no business surviving it.
        let mut app = App::new(
            Theme::default(),
            Status {
                user_id: "@me:matrix.org".to_string(),
                ..Status::default()
            },
        );
        app.login_pass = "stale".to_string();
        app.login_pass_cursor = 5;
        app.login_focus = LoginFocus::Pass;

        app.open_login_screen();

        assert_eq!(app.mode, Mode::Login);
        assert_eq!(app.login_user, "@me:matrix.org");
        assert!(
            app.login_pass.is_empty(),
            "the password of the failed attempt must not survive it"
        );
        assert_eq!(
            app.login_user_cursor,
            app.login_user.len(),
            "the prefilled account is counted at its end, in bytes"
        );
        assert_eq!(
            app.login_pass_cursor, 0,
            "and the emptied one takes its cursor down with it"
        );
        assert_eq!(app.login_focus, LoginFocus::User, "back to the top");
        assert!(app.dirty, "the screen has changed");
    }

    #[test]
    fn the_login_screen_keeps_a_username_already_typed() {
        // Opening the screen twice -- Escape and L again -- must not throw
        // away what was half-typed the first time.
        let mut app = App::new(
            Theme::default(),
            Status {
                user_id: "@me:matrix.org".to_string(),
                ..Status::default()
            },
        );
        app.login_user = "@elsewhere:matrix.org".to_string();
        app.login_user_cursor = app.login_user.len();

        app.open_login_screen();

        assert_eq!(
            app.login_user, "@elsewhere:matrix.org",
            "a typed username beats the prefilled one"
        );
        assert_eq!(
            app.login_user_cursor,
            app.login_user.len(),
            "still a byte index into the same text"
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
            assert_eq!(app.mode, Mode::Normal, "`{command}` closed the prompt");
            assert!(app.command_line.is_none(), "`{command}` consumed the line");
        }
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
    fn the_help_command_toggles_the_pane() {
        let mut app = app_with(vec![]);
        app.act(Action::EnterCommand);
        type_command(&mut app, "help");

        app.act(Action::Accept);
        assert!(app.show_help, ":help opens the pane");

        app.act(Action::EnterCommand);
        type_command(&mut app, "help");
        app.act(Action::Accept);
        assert!(!app.show_help, "and :help closes it again");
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
        type_command(&mut app, "join");

        assert_eq!(app.act(Action::Accept), Effect::None);
        assert_eq!(
            app.status_line.as_deref(),
            Some("unknown command: join"),
            "the local set does not include :join yet"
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

    #[test]
    fn the_sidebar_nests_rooms_under_their_space() {
        // Only room rows carry a kind/folder glyph, so a line with a glyph
        // and a room name is a sidebar row -- the header and the timeline
        // title reuse the names but never draw the glyphs.
        fn sidebar_row<'a>(rendered: &'a str, name: &str) -> &'a str {
            rendered
                .lines()
                .find(|line| {
                    line.contains(name) && (line.contains('\u{f07b}') || line.contains('\u{f1013}'))
                })
                .unwrap_or_else(|| panic!("no sidebar row for {name}:\n{rendered}"))
        }

        // Measure up to the glyph, not to the name: the folder and the
        // conversation glyphs have different widths, so the name column
        // would differ even at the same depth. Everything before the glyph
        // (border, number, indent) is glyph-width independent.
        fn indent_before_glyph(row: &str) -> usize {
            row.find(['\u{f07b}', '\u{f1013}', '\u{f10b6}'])
                .expect("the row carries its glyph")
        }

        let mut space = room("!s", "Projets", 0, 0);
        space.is_space = true;
        let mut child = room("!c", "Enfant", 0, 0);
        child.depth = 1;
        let mut app = app_with(vec![space, child, room("!d", "Libre", 0, 0)]);

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| super::draw(frame, &mut app)).unwrap();
        let rendered = terminal.backend().to_string();

        let projets = sidebar_row(&rendered, "Projets");
        let enfant = sidebar_row(&rendered, "Enfant");
        let libre = sidebar_row(&rendered, "Libre");

        assert!(
            projets.contains('\u{f07b}'),
            "the space wears a folder, not a conversation glyph: {projets}"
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
}
