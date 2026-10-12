//! The application model: the state the UI reads and the actions it serves.
//!
//! [`App`] owns the rooms, the messages per room, the cursor, the drafts and the
//! queues of edits and reactions still waiting on the daemon. It is deliberately
//! free of drawing: the panes read it, the event loop mutates it, and every
//! mutation that matters sets [`App::dirty`] so the next frame knows to redraw.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use aura_core::{Phase, RoomSummary, Snapshot, Status};
use aura_theme::{Choice, Theme};

use crate::autocomplete::{Autocomplete, MatchOn, Suggestion};
use crate::images::ImageCache;
use crate::keymap::{Action, Keymap, Mode};
use crate::search::TimelineSearch;
use crate::style::Styles;
use crate::ui::Verification;
use crate::ui::login::LoginFocus;
use crate::ui::room_info;
use crate::ui::timeline::{IMAGE_REQUESTS_PER_DRAW, LinkPicker};
use crate::ui::{ComposerNote, Effect, Pane, Recovery, ThemePicker, selected_messages};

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

/// How far PageUp/PageDown move, in lines.
pub(crate) const PAGE: u16 = 10;

/// How long a plain confirmation stays on the bottom line.
///
/// A confirmation is read once and then is in the way: "theme: burnt-orange"
/// over a hint the reader may still be consulting is noise. Long enough to
/// catch the eye, short enough not to need a keypress to get rid of.
pub const STATUS_INFO_TTL: Duration = Duration::from_secs(3);
/// How long a complaint stays up. Longer than a confirmation on purpose: an
/// error is a thing the reader may act on, or may want to quote, and a
/// complaint that vanishes in the same second as the success it produced reads
/// as if it never happened.
pub const STATUS_ERROR_TTL: Duration = Duration::from_secs(6);

/// What kind of one-line message is on the bottom bar, which is also how it is
/// drawn: see [`Styles`](crate::style::Styles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    /// A confirmation: something worked, or something is in progress.
    #[default]
    Info,
    /// A refusal or a failure.
    Error,
    /// The reader owes an answer before anything else happens.
    Ask,
}

/// The room list's share of the body width until the reader nudges it.
pub(crate) const SIDEBAR_PERCENT: u16 = 28;
/// Narrow enough to still show a `#` and a truncated name, wide enough not to
/// hide the unread badge.
pub(crate) const SIDEBAR_MIN: u16 = 16;
/// A cap in percent, not columns, so a wide terminal cannot give the list more
/// than the conversation. The list is an index, the conversation is the point.
pub(crate) const SIDEBAR_MAX_PERCENT: u16 = 40;

/// The room info pane's own floor: its longest field is a room id.
pub(crate) const INFO_MIN: u16 = 24;
pub(crate) const INFO_MAX_PERCENT: u16 = 50;

/// How many columns one keypress adds or removes.
pub(crate) const RESIZE_STEP: i16 = 2;

/// Which divider a drag is holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Divider {
    /// Between the room list and the conversation.
    Sidebar,
    /// Between the conversation and the room info pane.
    Info,
}


/// How many messages are kept per room.
///
/// A bounded window, not a full history: this is a live client whose job is to
/// show what is happening now. Holding an entire scrollback per room would grow
/// without limit for as long as the daemon runs, in a process whose memory the
/// user notices.
pub(crate) const HISTORY: usize = 500;

/// How many committed searches the `/` prompt offers back.
///
/// A short list, newest first: this is a recall aid for the queries just run,
/// not a search log. Bounded for the same reason as [`HISTORY`] -- a session
/// runs for as long as the daemon does.
pub(crate) const SEARCH_HISTORY: usize = 50;

/// How many annotations may wait for a message that has not arrived.
///
/// The same bound as [`HISTORY`], for the same reason: a waiting reaction is a
/// message the TUI is holding on to. It is bounded on its own because reactions
/// arrive for every joined room while only one is open, so the wait table would
/// otherwise grow with the account rather than with what is on screen.
pub(crate) const PENDING_REACTIONS: usize = 500;

/// How many corrections may wait for a message that has not arrived.
///
/// The same bound as [`PENDING_REACTIONS`], for the same reason: an edit
/// arrives for every joined room while only one is open, so a table that grew
/// with the account would outlive whatever it was waiting for.
pub(crate) const PENDING_EDITS: usize = 500;

/// The reaction `r` sends and toggles.
///
/// A hard-coded default, not a picker: it is the most common reaction in every
/// room and it works without any UI for choosing another one. Choosing a key
/// at all is Phase 2 work.
pub(crate) const REACTION_KEY: &str = "👍";

/// How many annotations a single message may hold.
///
/// A ceiling rather than a policy: `key` is client-defined, so one hostile
/// client can emit as many distinct annotations for one message as it likes.
/// Sixty-four is far past what a room ever shows -- the render groups by key, so
/// the line stays one line -- and past it the row is being spammed rather than
/// discussed.
pub(crate) const REACTIONS_PER_MESSAGE: usize = 64;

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
    /// Content URI of an attachment, when this row is an image or file. The
    /// TUI cannot fetch it itself -- the daemon owns the access token -- so it
    /// is only ever an address handed back to the daemon to open.
    pub mxc_uri: Option<String>,
    /// Suggested file name for the attachment, shown as a label.
    pub file_name: Option<String>,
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
                mxc_uri,
                file_name,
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
                mxc_uri: mxc_uri.clone(),
                file_name: file_name.clone(),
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
            thread_root: message.thread_root.clone(),
            mxc_uri: message.mxc_uri.clone(),
            file_name: message.file_name.clone(),
            reply: message.reply.clone(),
            reactions: Vec::new(),
        }
    }

    /// The label for an attachment row, if this is one.
    ///
    /// The body already reads "[image]" (or "[file]"); the file name is the
    /// part that tells two attachments apart, so it is appended when known.
    pub fn attachment_label(&self) -> Option<String> {
        self.mxc_uri.as_ref()?;
        match self.file_name.as_deref() {
            Some(name) if !name.is_empty() => Some(format!("{} — {name}", self.body)),
            _ => Some(self.body.clone()),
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
    /// Spaces the reader has folded away, by room id.
    ///
    /// Ids rather than indexes: the list reorders on every publish, and an
    /// index would silently fold a different space after the next one.
    pub collapsed_spaces: HashSet<String>,
    /// The list the reader picks a link from, when a message carried several.
    pub link_picker: Option<LinkPicker>,
    /// A leave waiting for confirmation, as `(room_id, name)`.
    ///
    /// Held rather than sent immediately because leaving is irreversible for the
    /// room: `:leave` typed a key away from something else is one keystroke, and
    /// the confirmation is a second, different word. Anything other than `:yes`
    /// cancels it, so a reader who changes their mind is not stuck.
    pub pending_leave: Option<(String, String)>,
    /// A key the reader pressed that starts a two-key sequence, waiting for its
    /// second half.
    ///
    /// Only `g` starts one, and it is held for one keypress: a prefix that
    /// outlived the reader's attention would swallow the next command. Vim's
    /// `g`-sequences (`gg`, `gx`, `gy`) need somewhere to wait, and the keymap
    /// is deliberately single-key.
    pub pending_prefix: Option<char>,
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
    /// Recent committed searches, newest first, for the `/` prompt's
    /// autocomplete. Bounded by [`SEARCH_HISTORY`] so the list cannot grow
    /// without limit over a long session.
    pub search_history: Vec<String>,
    /// The active timeline search: committed query plus its results.
    ///
    /// Re-run from [`App::refresh_search`] whenever the frame is drawn, so
    /// result indices never point at rows a room switch, backfill or live
    /// message has moved.
    pub search_engine: TimelineSearch,
    pub show_help: bool,
    /// First help line shown, and the largest that offset may take. Written by
    /// the draw (which knows how many rows fit) and read by the scroll keys.
    pub help_scroll: u16,
    pub help_max_scroll: u16,
    pub show_room_info: bool,

    /// Columns the room list is drawn in, or `0` for "auto": a share of the
    /// body width, so the default keeps its proportion across resizes. A nudge
    /// or a drag pins a concrete value.
    pub sidebar_width: u16,
    /// Same, for the room info pane on the right.
    pub room_info_width: u16,
    /// The body width from the last draw, so a resize key can clamp against the
    /// window it is actually drawing in.
    pub body_width: u16,
    /// The divider columns from the last draw, so a mouse drag can grab one
    /// without recomputing the layout. `None` when the pane is off screen.
    pub sidebar_divider: Option<u16>,
    pub info_divider: Option<u16>,
    /// Which divider a drag in progress is holding, if any.
    pub dragging: Option<Divider>,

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
    pub(crate) pending_reactions: VecDeque<(String, Reaction)>,
    /// Corrections waiting on a row, keyed by the message they rewrite.
    ///
    /// Same shape as the reaction table for the same reason: an edit can arrive
    /// before the message it points at, and dropping it would leave the row
    /// showing text the sender has already retracted.
    pub(crate) pending_edits: VecDeque<(String, Edit)>,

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

    /// Decoded inline images, keyed by `mxc://` address. The bytes come from the
    /// daemon, which owns the access token; see [`crate::images`].
    pub images: ImageCache,
    /// Whether the terminal can draw inline images at all. Detected once, so a
    /// terminal without the Kitty protocol never pays for a download it cannot
    /// show.
    pub images_enabled: bool,
    /// Attachments the daemon should fetch next, drained by the run loop.
    ///
    /// Filled while drawing the open room rather than during an event, so only
    /// the images actually on screen cost a round trip; a fetch is I/O, and the
    /// event path must stay free of it too.
    pub image_requests: Vec<(String, Option<String>)>,
    /// How links are shown, and what opens them: the reader's settings, not
    /// something the render pass gets to decide.
    pub link_options: crate::links::Options,
    /// Which glyph opens a quoted message, and the rail that carries a long
    /// one down to a second row. `ReplyGlyph::Box` unless the reader said
    /// otherwise, or the terminal has no UTF-8 locale to draw it in.
    pub reply_glyph: aura_core::config::ReplyGlyph,
    /// What colour the reply glyphs are drawn in.
    pub reply_glyph_colour: aura_core::config::ReplyGlyphColour,
    /// The links the open room is showing, in the order they appear.
    ///
    /// Kept beside the messages rather than re-derived on a keypress: the
    /// renderer is the only place that knows where a markdown label ended, and
    /// asking it to find the links again would mean parsing twice.
    pub links: Vec<crate::links::Link>,
    /// Images to paint over the frame just drawn, rebuilt by the render pass and
    /// consumed right after the frame is flushed.
    pub image_placements: Vec<crate::images::Placement>,
    /// What the terminal is already showing, as the last set of overlay writes
    /// that actually went out.
    ///
    /// Comparing against this is what keeps a redraw from making the overlay
    /// churn: a frame can be drawn twenty times a second, and re-issuing a
    /// delete followed by a placement for an image that has not moved makes the
    /// terminal recomposite it every time -- which reads as text tearing against
    /// a picture, and as letters that seem to flicker or stand still.
    pub painted_placements: Vec<crate::images::Placement>,

    /// Transient one-line message at the bottom, e.g. errors.
    pub status_line: Option<String>,
    /// How the bottom line is drawn: a complaint in `danger`, a plain
    /// confirmation in `muted`, an action the reader still owes in `accent`.
    pub status_tone: Tone,
    /// When `status_line` goes away on its own, or `None` for "until something
    /// replaces it". The poll timeout is 250 ms, so a TTL is never more than a
    /// quarter of a second late.
    pub status_expires: Option<Instant>,
    /// The device-verification flow this client is part of, if any.
    pub verification: Verification,
    /// Key backup / recovery, including the recovery key while it is on screen.
    pub recovery: Recovery,
    /// The theme the reader chose, as a config value: a built-in slug, or
    /// `omarchy`/`auto` to follow the system theme.
    pub theme_choice: String,
    /// Every theme that can be chosen, resolved once at startup.
    pub theme_choices: Vec<Choice>,
    /// The open theme picker, when the reader is choosing one.
    pub theme_picker: Option<ThemePicker>,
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
            collapsed_spaces: HashSet::new(),
            pending_prefix: None,
            link_picker: None,
            pending_leave: None,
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
            search_history: Vec::new(),
            search_engine: TimelineSearch::new(),
            show_help: false,
            help_scroll: 0,
            help_max_scroll: 0,
            show_room_info: false,
            sidebar_width: 0,
            room_info_width: 0,
            body_width: 0,
            sidebar_divider: None,
            info_divider: None,
            dragging: None,
            images: ImageCache::new(),
            image_requests: Vec::new(),
            image_placements: Vec::new(),
            painted_placements: Vec::new(),
            link_options: crate::links::Options::default(),
            reply_glyph: aura_core::config::ReplyGlyph::default(),
            reply_glyph_colour: aura_core::config::ReplyGlyphColour::default(),
            links: Vec::new(),
            status_line: None,
            status_tone: Tone::Info,
            status_expires: None,

            verification: Verification::default(),
            recovery: Recovery::default(),
            theme_choice: "auto".to_string(),
            theme_choices: Vec::new(),
            theme_picker: None,
            pending: None,
            focus_composer: false,
            should_quit: false,
            read_only: false,
            read_only_warned: false,
            images_enabled: crate::images::supported(),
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

    /// Puts a confirmation on the bottom line and starts its countdown.
    ///
    /// The bottom line was permanent once: it held the last thing that was ever
    /// said and was only replaced by the next thing, so a complaint about a
    /// problem the reader had already got past sat there, in red, for the rest
    /// of the session. Every line now goes away on its own.
    pub fn say(&mut self, line: impl Into<String>) {
        self.status_line = Some(line.into());
        self.status_tone = Tone::Info;
        self.status_expires = Some(Instant::now() + STATUS_INFO_TTL);
        self.dirty = true;
    }

    /// Puts a refusal or a failure on the bottom line, in accent-coloured
    /// danger, for longer than a confirmation.
    pub fn complain(&mut self, line: impl Into<String>) {
        self.status_line = Some(line.into());
        self.status_tone = Tone::Error;
        self.status_expires = Some(Instant::now() + STATUS_ERROR_TTL);
        self.dirty = true;
    }

    /// Puts a request on the bottom line that stays until something replaces it.
    ///
    /// For the handful of lines that are a question rather than an outcome --
    /// `:leave` waiting for its `:yes` above all. A countdown on those would
    /// make the answer seem to have been accepted, which is the one thing a
    /// confirmation must never do.
    pub fn ask(&mut self, line: impl Into<String>) {
        self.status_line = Some(line.into());
        self.status_tone = Tone::Ask;
        self.status_expires = None;
        self.dirty = true;
    }

    /// Appends to the bottom line, keeping the tone of whatever is already on
    /// it.
    ///
    /// Only for the case where two things happened and both matter: a link
    /// whose label did not match its destination, which opened anyway. The
    /// warning is why the reader cares, the success is what they asked for, and
    /// a warning that outlives the thing it warned about -- in red -- is the
    /// only trace of what they clicked.
    pub fn keep_warning(&mut self, line: impl Into<String>) {
        let text = line.into();
        let previous = match &self.status_line {
            Some(existing) if self.status_tone == Tone::Error => {
                format!("{existing} — {text}")
            }
            _ => text,
        };
        if self.status_tone == Tone::Error {
            self.complain(previous);
        } else {
            self.say(previous);
        }
    }

    /// Drops the bottom line once its time is up.
    ///
    /// Called from the run loop, which wakes every 250 ms whether or not a key
    /// was pressed. Doing it here rather than in the draw means the deadline
    /// holds even while the reader is idle, and the line goes away while the
    /// screen is being looked at rather than on the keystroke after it.
    pub fn tick_status(&mut self) {
        if self
            .status_expires
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.status_line = None;
            self.status_expires = None;
            self.dirty = true;
        }
    }

    /// Drops a complaint, leaving a confirmation or a question alone.
    ///
    /// A reconnect is the answer to every complaint about the socket being
    /// down, so the line that said so should go the moment it arrives. A
    /// confirmation is not a complaint and is left to its own countdown.
    pub fn clear_complaint(&mut self) {
        if self.status_tone == Tone::Error {
            self.status_line = None;
            self.status_expires = None;
            self.dirty = true;
        }
    }

    /// The keys that mean something while the help popup is up. Scrolling and
    /// closing are the whole vocabulary; everything else is a no-op rather than
    /// a keypress that acts on a pane the reader cannot see.
    fn act_help(&mut self, action: Action) -> Effect {
        match action {
            Action::Down => self.scroll_help(1),
            Action::Up => self.scroll_help(-1),
            Action::PageDown => self.scroll_help(PAGE as i16),
            Action::PageUp => self.scroll_help(-(PAGE as i16)),
            Action::Top => self.help_scroll = 0,
            Action::Bottom => self.help_scroll = self.help_max_scroll,
            // `?`, `esc` and `q` all back out of the popup. A reader's instinct
            // on a `q`-to-close popup is right far more often than a wish to
            // quit the app mid-help, and `Q`/Ctrl-c still get out.
            Action::ToggleHelp | Action::Esc | Action::Quit => self.show_help = false,
            Action::ForceQuit => self.should_quit = true,
            _ => {}
        }
        Effect::None
    }

    /// Walks the help list by `delta` rows, clamped to the range the draw last
    /// reported. Before the first draw the ceiling is unknown and zero, so the
    /// first press is a no-op rather than a scroll into nowhere.
    fn scroll_help(&mut self, delta: i16) {
        let next = self.help_scroll as i16 + delta;
        self.help_scroll = next.clamp(0, self.help_max_scroll as i16) as u16;
    }

    /// The room list's width for a body `width`, honouring a pinned nudge and
    /// keeping the list inside its bounds.
    pub(crate) fn sidebar_columns(&self, width: u16) -> u16 {
        let auto = width * SIDEBAR_PERCENT / 100;
        let cap = (width * SIDEBAR_MAX_PERCENT / 100).max(SIDEBAR_MIN);
        let wanted = if self.sidebar_width == 0 {
            auto
        } else {
            self.sidebar_width
        };
        wanted.clamp(SIDEBAR_MIN, cap)
    }

    /// The room info pane's width for a body `width`, same rules.
    pub(crate) fn info_columns(&self, width: u16) -> u16 {
        let cap = (width * INFO_MAX_PERCENT / 100).max(INFO_MIN);
        let wanted = if self.room_info_width == 0 {
            room_info::WIDTH
        } else {
            self.room_info_width
        };
        wanted.clamp(INFO_MIN, cap)
    }

    /// Widens or narrows the pane the cursor is in: the room list when the list
    /// has focus, the info pane when the timeline has it and the pane is shown.
    /// The step is in columns; the sign is the direction of the nudge.
    pub(crate) fn resize_focused(&mut self, delta: i16) {
        let width = self.body_width;
        let (current, min, max, sidebar) = match self.pane {
            Pane::Rooms => {
                let cap = (width * SIDEBAR_MAX_PERCENT / 100).max(SIDEBAR_MIN);
                (self.sidebar_columns(width), SIDEBAR_MIN, cap, true)
            }
            Pane::Timeline if self.show_room_info => {
                let cap = (width * INFO_MAX_PERCENT / 100).max(INFO_MIN);
                (self.info_columns(width), INFO_MIN, cap, false)
            }
            _ => return,
        };
        let next = (current as i16 + delta).clamp(min as i16, max as i16) as u16;
        if sidebar {
            self.sidebar_width = next;
        } else {
            self.room_info_width = next;
        }
        self.dirty = true;
    }

    /// Sets a divider to an absolute column, as a mouse drag does. The column
    /// is measured from the body's left edge, which is the frame's, because the
    /// body spans the whole width.
    pub fn drag_divider(&mut self, divider: Divider, column: u16) {
        match divider {
            Divider::Sidebar => {
                let cap = (self.body_width * SIDEBAR_MAX_PERCENT / 100).max(SIDEBAR_MIN);
                self.sidebar_width = column.clamp(SIDEBAR_MIN, cap);
            }
            Divider::Info => {
                let cap = (self.body_width * INFO_MAX_PERCENT / 100).max(INFO_MIN);
                // The pane grows leftward, so its width is the distance from the
                // dragged column to the right edge.
                self.room_info_width = self.body_width.saturating_sub(column).clamp(INFO_MIN, cap);
            }
        }
        self.dirty = true;
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.styles = Styles::new(&theme);
        self.theme = theme;
        self.dirty = true;
    }

    /// Whether the active choice follows the system (Omarchy) theme.
    ///
    /// The theme watcher only repaints on an Omarchy switch when this is true,
    /// so a reader who pinned a built-in keeps it across `omarchy-theme-set`.
    pub fn follows_system_theme(&self) -> bool {
        matches!(
            self.theme_choice.as_str(),
            "" | "auto" | "omarchy" | "system"
        )
    }

    /// Opens the theme picker at the current choice.
    ///
    /// The list is resolved once, before any of this, so a machine with no
    /// themes to offer gets a line of feedback rather than an empty overlay.
    pub fn open_theme_picker(&mut self) {
        if self.theme_choices.is_empty() {
            self.complain("no themes available".to_string());
            self.dirty = true;
            return;
        }
        self.theme_picker = Some(ThemePicker::new(
            self.theme_choices.clone(),
            &self.theme_choice,
        ));
        self.dirty = true;
    }

    pub(crate) fn theme_picker_next(&mut self) -> bool {
        if let Some(picker) = self.theme_picker.as_mut() {
            picker.next();
        }
        self.dirty = true;
        true
    }

    pub(crate) fn theme_picker_prev(&mut self) -> bool {
        if let Some(picker) = self.theme_picker.as_mut() {
            picker.prev();
        }
        self.dirty = true;
        true
    }

    pub(crate) fn theme_picker_select(&mut self, index: usize) -> bool {
        if let Some(picker) = self.theme_picker.as_mut() {
            picker.select(index);
        }
        self.dirty = true;
        true
    }

    pub(crate) fn close_theme_picker(&mut self) -> bool {
        self.theme_picker = None;
        self.dirty = true;
        true
    }

    /// Applies the highlighted choice: closes the picker and queues the switch.
    ///
    /// The effect is what actually repaints and saves; this only reads the
    /// cursor out of the list, so the picker has no opinion about where the
    /// theme comes from.
    pub(crate) fn confirm_theme(&mut self) -> bool {
        if let Some(picker) = self.theme_picker.take()
            && let Some(slug) = picker.selected_slug()
        {
            self.pending = Some(Effect::SetTheme(slug.to_string()));
        }
        self.theme_picker = None;
        self.dirty = true;
        true
    }

    /// True when a `:theme <slug>` argument names something that can be applied.
    fn is_known_theme(&self, slug: &str) -> bool {
        aura_theme::is_builtin(slug)
            || matches!(slug, "auto" | "omarchy" | "system")
            || self.theme_choices.iter().any(|choice| choice.slug == slug)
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
        let last = self.view_rooms().len().saturating_sub(1);
        self.selected_room = match &open {
            Some(room_id) => self
                .view_rooms()
                .iter()
                .position(|room| room.room_id == *room_id)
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
        self.view_rooms().into_iter().nth(self.selected_room)
    }

    /// The rooms the sidebar draws, in the order it draws them.
    ///
    /// A collapsed space keeps its own heading and hides its children: every
    /// row deeper than it is skipped until the tree comes back up to that
    /// level. Everything that navigates the room list -- `j`, `k`, `Tab`, the
    /// vim digits, `select_room` -- walks this view rather than the raw
    /// published list, so a folded space is one line rather than a whole
    /// subtree, for the reader and for the cursor alike.
    pub fn view_rooms(&self) -> Vec<&RoomSummary> {
        let mut out: Vec<&RoomSummary> = Vec::with_capacity(self.status.rooms.len());
        // The published list is depth-first, so everything below a collapsed
        // space is a row deeper than it, and the first row at its own level or
        // shallower ends the fold.
        let mut hidden_depth: Option<u8> = None;
        for room in &self.status.rooms {
            if let Some(cut) = hidden_depth {
                if room.depth > cut {
                    continue;
                }
                hidden_depth = None;
            }
            if room.is_space && self.collapsed_spaces.contains(&room.room_id) {
                hidden_depth = Some(room.depth);
            }
            out.push(room);
        }
        out
    }

    /// Applies a full snapshot from the daemon.
    pub fn apply_snapshot(&mut self, snapshot: Snapshot) {
        self.set_status(snapshot.status);

        // Restore where the user was, but only if that room is still in the list:
        // an index into a shorter list is how a TUI ends up showing the wrong
        // conversation without any visible error.
        if let Some(room_id) = snapshot.active_room
            && let Some(index) = self
                .view_rooms()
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
    pub(crate) fn attach_waiting_reactions(&mut self, message: &mut Message) {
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
    pub(crate) fn attach_waiting_edits(&mut self, message: &mut Message) {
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

    /// Queues a fetch for every inline image the open room is showing.
    ///
    /// Only the open room, so a conversation the user never opens costs nothing,
    /// and only image attachments, so a shared PDF is not downloaded just to be
    /// thrown away by the decoder. The cache's `mark_requested` set makes this
    /// idempotent across the many redraws one room sees, and the budget keeps a
    /// freshly backfilled room from flooding the IPC channel in a single frame.
    pub(crate) fn request_visible_images(&mut self) {
        if !self.images_enabled || self.read_only {
            return;
        }
        let candidates: Vec<(String, Option<String>)> = selected_messages(self)
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| message.decrypted && message.body.contains("image"))
                    .filter_map(|message| {
                        message
                            .mxc_uri
                            .clone()
                            .map(|mxc| (mxc, message.file_name.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (mxc, file_name) in candidates {
            if self.image_requests.len() >= IMAGE_REQUESTS_PER_DRAW {
                break;
            }
            if self.images.mark_requested(&mxc) {
                self.image_requests.push((mxc, file_name));
            }
        }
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
            .view_rooms()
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
                self.complain(format!("unknown room {room_id}"));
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
    pub(crate) fn follow_newest(&mut self, room_id: &str) {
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
    pub(crate) fn move_cursor(&mut self, step: isize) {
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
    pub(crate) fn move_cursor_to(&mut self, index: usize) {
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
    pub(crate) fn move_cursor_to_first(&mut self) {
        self.move_cursor_to(0);
    }

    /// `G`: the newest message we hold.
    pub(crate) fn move_cursor_to_last(&mut self) {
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
    pub(crate) fn cursor_message(&self) -> Option<(String, &Message)> {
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
    pub(crate) fn refresh_search_with(&mut self, query: &str) {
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
    pub(crate) fn refresh_search(&mut self) {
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
    pub(crate) fn submit_search(&mut self) -> Effect {
        let query = self.search.take().unwrap_or_default();
        self.search_cursor = 0;
        self.mode = Mode::Normal;
        self.autocomplete.reset();
        if query.trim().is_empty() {
            self.search_engine.clear();
            return Effect::None;
        }
        self.remember_search(&query);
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
            None => self.say("no matches".to_string()),
        }
        Effect::None
    }

    /// Moves to the next (`n`) or previous (`N`) message the search matched.
    ///
    /// Navigation is chronological, not by score: `n` walks down the
    /// conversation from where the cursor already is, wrapping at the end.
    pub(crate) fn jump_search(&mut self, forward: bool) -> Effect {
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
    pub(crate) fn run_command(&mut self) -> Effect {
        let line = self.command_line.take().unwrap_or_default();
        self.command_cursor = 0;
        self.autocomplete.reset();
        self.mode = Mode::Normal;
        let command = line.split_whitespace().next().unwrap_or_default();

        // Verification keeps its own state and wording, so it answers for its
        // verbs before the general table sees them; anything else falls through.
        if let Some(outcome) = self.verification.command(command, &line) {
            return match outcome {
                Ok(effect) => effect,
                Err(notice) => {
                    self.say(notice);
                    self.dirty = true;
                    Effect::None
                }
            };
        }

        // Recovery, likewise, owns its one verb and its sub-verbs.
        if let Some(outcome) = self.recovery.command(command, &line) {
            return match outcome {
                Ok(effect) => effect,
                Err(notice) => {
                    self.say(notice);
                    self.dirty = true;
                    Effect::None
                }
            };
        }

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
            "yes" => {
                // The second half of a `:leave`. Anything else cancels, so the
                // confirmation is not a trap.
                match self.pending_leave.take() {
                    Some((room_id, name)) => Effect::Leave { room_id, name },
                    None => {
                        self.complain("nothing to confirm".to_string());
                        self.dirty = true;
                        Effect::None
                    }
                }
            }
            "no" => {
                if self.pending_leave.take().is_some() {
                    self.say("cancelled".to_string());
                    self.dirty = true;
                }
                Effect::None
            }
            "join" => {
                // `join` with no argument is a question, not a command: the
                // daemon would answer with "give me an alias", but the reader
                // is better served by being told here, where they can still see
                // what they typed.
                let rest = command_args(&line);
                if rest.is_empty() {
                    self.complain("usage: :join #general:example.com".to_string());
                    self.dirty = true;
                    return Effect::None;
                }
                Effect::Join(rest)
            }
            "leave" => {
                // The open room, by id: the daemon leaves the room the reader is
                // actually in, not one they might have meant.
                let Some(room) = self.selected() else {
                    self.complain("no room selected".to_string());
                    self.dirty = true;
                    return Effect::None;
                };
                let room_id = room.room_id.clone();
                let name = room.name.clone();
                // Confirmed before it is sent, not after: leaving is
                // irreversible for the room, and a command line is not the place
                // to spend the reader's data on a slip.
                self.pending_leave = Some((room_id, name));
                self.ask("leave? type :yes to confirm".to_string());
                self.dirty = true;
                Effect::None
            }
            "markread" => match self.selected() {
                Some(room) => Effect::MarkRead(room.room_id.clone()),
                None => {
                    self.complain("no room selected".to_string());
                    Effect::None
                }
            },
            "noh" => {
                self.search_engine.clear();
                Effect::None
            }
            "theme" => {
                // With no argument this is the picker; with one it is a direct
                // switch, so a scripted or impatient reader can skip the list.
                let rest = command_args(&line);
                if rest.is_empty() {
                    self.open_theme_picker();
                    Effect::None
                } else if self.is_known_theme(&rest) {
                    Effect::SetTheme(rest)
                } else {
                    self.complain(format!("unknown theme: {rest}"));
                    self.dirty = true;
                    Effect::None
                }
            }
            unknown => {
                self.complain(format!("unknown command: {unknown}"));
                Effect::None
            }
        }
    }

    /// Takes the selected suggestion from under the open prompt and writes it
    /// into it.
    ///
    /// The same engine drives `:` and `/`; the open prompt decides which buffer
    /// receives the completion. Tab from the search prompt recalls a previous
    /// query, Tab from the command line completes the command being typed.
    pub(crate) fn complete_prompt(&mut self) -> Effect {
        if let Some(completed) = self.autocomplete.apply_selected() {
            if self.search.is_some() {
                self.search_cursor = self.autocomplete.cursor();
                self.search = Some(completed);
            } else {
                self.command_cursor = self.autocomplete.cursor();
                self.command_line = Some(completed);
            }
            self.dirty = true;
        }
        Effect::None
    }

    /// The suggestions the `/` prompt offers: the recent searches, newest
    /// first, as completions matched on the whole query.
    pub(crate) fn search_suggestions(&self) -> Vec<Suggestion> {
        self.search_history
            .iter()
            .map(|query| Suggestion {
                text: query.clone(),
                description: "recent search".to_string(),
            })
            .collect()
    }

    /// Pushes a committed query onto the history, newest first and without
    /// duplicates, bounded by [`SEARCH_HISTORY`].
    pub(crate) fn remember_search(&mut self, query: &str) {
        self.search_history.retain(|seen| seen != query);
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(SEARCH_HISTORY);
    }

    /// Applies an action. Returns the effect the outer loop should perform, so
    /// the draw code stays free of side effects.
    pub fn act(&mut self, action: Action) -> Effect {
        self.dirty = true;
        self.pending = None;
        // The help popup is modal: while it is up it scrolls its own list and
        // closes, and swallows every other key, so a stray `j` cannot move the
        // room selection behind it.
        if self.show_help {
            return self.act_help(action);
        }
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
                // Enter on an open composer is a newline rather than a send: the
                // composer grows to three rows, so a paragraph is a thing a
                // reader can type and this is how they reach it. Sending stays
                // on Enter from Normal mode, and `:send` from the command line.
                if self.pane == Pane::Composer {
                    let cursor = self.composer_cursor.min(self.composer.len());
                    self.composer.insert(cursor, '\n');
                    self.composer_cursor = cursor + 1;
                } else {
                    self.pane = Pane::Composer;
                    self.mode = Mode::Insert;
                }
                Effect::FocusComposer
            }
            Action::Esc => {
                // Leaving the link list is the same gesture as leaving anything
                // else: back out, open nothing, and say so.
                if self.link_picker.take().is_some() {
                    self.mode = Mode::Normal;
                    self.say("cancelled".to_string());
                    self.dirty = true;
                    return Effect::None;
                }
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
                if self.link_picker.is_some() {
                    if let Some(picker) = self.link_picker.as_mut() {
                        picker.cursor =
                            (picker.cursor + 1).min(picker.links.len().saturating_sub(1));
                    }
                    self.dirty = true;
                    return Effect::None;
                }
                if self.mode == Mode::Command && self.command_line.is_some()
                    || self.search.is_some()
                {
                    self.autocomplete.next();
                } else if self.pane == Pane::Timeline {
                    self.move_cursor(1);
                } else {
                    self.move_selection(1);
                }
                Effect::None
            }
            Action::Up => {
                if self.link_picker.is_some() {
                    if let Some(picker) = self.link_picker.as_mut() {
                        picker.cursor = picker.cursor.saturating_sub(1);
                    }
                    self.dirty = true;
                    return Effect::None;
                }
                if self.mode == Mode::Command && self.command_line.is_some()
                    || self.search.is_some()
                {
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
                // Enter answers the link list while it is up: in Normal mode
                // Enter means "open the selected room", which is not a question
                // anyone asked here.
                if let Some(picker) = self.link_picker.take() {
                    let cursor = picker.cursor;
                    let copy = picker.copy;
                    return self.act_on_link(cursor, copy);
                }
                let id = self.selected().map(|room| room.room_id.clone());
                match id {
                    Some(room_id) => Effect::OpenRoom(room_id),
                    None => Effect::None,
                }
            }
            // Folding is what makes a space bearable when it holds a dozen rooms
            // and the reader only wants its own. A folded space keeps its
            // heading, so the row never disappears: only its children do.
            Action::ToggleSpace => {
                let Some(room) = self.selected().cloned() else {
                    return Effect::None;
                };
                if !room.is_space {
                    // Only a space has children to fold; saying so beats a key
                    // that silently does nothing.
                    self.complain(format!("{} is not a space", room.name));
                    self.dirty = true;
                    return Effect::None;
                }
                if !self.collapsed_spaces.remove(&room.room_id) {
                    self.collapsed_spaces.insert(room.room_id);
                }
                // A folded space hides its children, and the cursor may have
                // been sitting on one of them: it comes back to a row that is
                // still drawn rather than pointing past the end of the list.
                let room_count = self.room_count();
                self.selected_room = self.selected_room.min(room_count.saturating_sub(1));
                self.dirty = true;
                Effect::None
            }
            // A link under the cursor is acted on, not the message: with one
            // link the verb applies straight away, with several the reader
            // picks one off a short list. Both paths end in an `Effect`, so the
            // work of opening or copying happens once, in the event loop.
            // The pick list owns the keys while it is open: Enter settles on
            // the cursor, Escape backs out with nothing opened.
            Action::Accept if self.link_picker.is_some() => {
                let cursor = self.link_picker.as_ref().map_or(0, |p| p.cursor);
                self.resolve_link_picker(cursor)
            }
            Action::OpenLink | Action::CopyLink => {
                if self.link_picker.is_some() {
                    return Effect::None;
                }
                if self.links.is_empty() {
                    self.complain("no link under the cursor".to_string());
                    self.dirty = true;
                    return Effect::None;
                }
                let copy = matches!(action, Action::CopyLink);
                if self.links.len() == 1 {
                    return self.act_on_link(0, copy);
                }
                self.link_picker = Some(LinkPicker {
                    links: self.links.clone(),
                    cursor: 0,
                    copy,
                });
                // Normal mode, not Insert: `j`/`k` are the only way to walk the
                // list, and Insert deliberately does not bind them. The list
                // owns the keys that answer it -- see `handle_key` -- and
                // dismisses itself for anything else.
                self.dirty = true;
                Effect::None
            }
            Action::EnterCommand => {
                self.mode = Mode::Command;
                self.command_line = Some(String::new());
                self.command_cursor = 0;
                // An empty line matches every command, so opening `:` shows
                // the whole menu -- the prompt is also how a user learns the
                // commands exist.
                self.autocomplete
                    .set_source(crate::autocomplete::commands(), MatchOn::Word);
                self.autocomplete.update_input("", 0);
                Effect::None
            }
            Action::Search => {
                self.mode = Mode::Insert;
                self.pane = Pane::Timeline;
                // Prefill with the committed query, so `/` then a few keys
                // refines the last search the way vim's `/` does.
                let committed = self.search_engine.query().to_string();
                self.search_cursor = committed.len();
                // The search prompt completes against recent queries, matched
                // on the whole query rather than the last word.
                self.autocomplete
                    .set_source(self.search_suggestions(), MatchOn::WholeInput);
                self.autocomplete.update_input(&committed, committed.len());
                self.search = Some(committed);
                Effect::None
            }
            Action::ToggleHelp => {
                self.show_help = !self.show_help;
                // Opening starts at the top; the draw fills in the ceiling.
                self.help_scroll = 0;
                Effect::None
            }
            Action::ToggleRoomInfo => {
                self.show_room_info = !self.show_room_info;
                Effect::None
            }
            Action::ShrinkPane => {
                self.resize_focused(-RESIZE_STEP);
                Effect::None
            }
            Action::GrowPane => {
                self.resize_focused(RESIZE_STEP);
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
            Action::Complete => self.complete_prompt(),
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
            Action::ReplyToMessage => self.reply_to_cursor_message(false),
            Action::ReplyInThread => self.reply_to_cursor_message(true),
            Action::OpenAttachment => self.open_cursor_attachment(),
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
    pub(crate) fn react_to_cursor_message(&mut self) -> Effect {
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
    pub(crate) fn delete_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press d".to_string());
            self.dirty = true;
            return Effect::None;
        };
        if !message.is_own {
            self.complain("only your own messages can be deleted".to_string());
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
    pub(crate) fn edit_cursor_message(&mut self) -> Effect {
        let Some((room_id, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press e".to_string());
            self.dirty = true;
            return Effect::None;
        };
        if !message.is_own {
            self.complain("only your own messages can be edited".to_string());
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
    /// `thread` forces the answer into a thread rooted at the target, which is
    /// how a thread is started from a flat message.
    pub(crate) fn reply_to_cursor_message(&mut self, thread: bool) -> Effect {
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
            thread,
        });
        self.pane = Pane::Composer;
        self.mode = Mode::Insert;
        Effect::FocusComposer
    }

    /// Hands the attachment on the cursor's row to the daemon to open.
    ///
    /// The TUI never fetches media: the daemon holds the access token, and an
    /// encrypted attachment can only be decrypted on that side. A row with no
    /// attachment says so rather than emitting an effect that would fail with a
    /// bare error.
    pub(crate) fn open_cursor_attachment(&mut self) -> Effect {
        let Some((_, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press O".to_string());
            self.dirty = true;
            return Effect::None;
        };
        match message.mxc_uri.clone() {
            Some(mxc_uri) => Effect::OpenMedia {
                mxc_uri,
                file_name: message.file_name.clone(),
            },
            None => {
                self.complain("message has no attachment to open".to_string());
                self.dirty = true;
                Effect::None
            }
        }
    }

    /// Label shown before the draft when the composer is rewriting or answering
    /// a message, so an edit is not mistaken for a fresh send.
    pub(crate) fn composer_note_label(&self) -> Option<String> {
        match &self.composer_note {
            Some(ComposerNote::Editing { .. }) => Some("editing: ".to_string()),
            Some(ComposerNote::Reply {
                sender,
                thread: true,
                ..
            }) => Some(format!("reply in thread to {sender}: ")),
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
    pub(crate) fn send_composer(&mut self) -> Effect {
        let note_room = self.composer_note.as_ref().map(ComposerNote::room_id);
        let Some(room) = note_room
            .map(str::to_string)
            .or_else(|| self.selected().map(|room| room.room_id.clone()))
        else {
            self.complain("no room selected".to_string());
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
                thread,
                ..
            }) => Effect::Reply {
                room_id,
                target_event_id,
                body,
                thread,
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
    /// Opens or copies link `index`, refusing anything this client will not act
    /// on and saying so before the terminal is asked to do anything.
    ///
    /// The reader is shown where a link goes before anything happens, and a label
    /// that does not match the address is called out: a message body is not a
    /// place to trust that far.
    pub(crate) fn act_on_link(&mut self, index: usize, copy: bool) -> Effect {
        let Some(link) = self.links.get(index) else {
            self.complain("no such link".to_string());
            self.dirty = true;
            return Effect::None;
        };
        let url = crate::links::sanitize(&link.url);
        let domain = crate::links::domain_of(&url);
        let domain = if domain.is_empty() {
            "that address".to_string()
        } else {
            domain
        };

        let Some(_) = crate::links::Scheme::of(&url) else {
            self.complain(format!(
                "refused to open {domain}: only http, https and mailto"
            ));
            self.dirty = true;
            return Effect::None;
        };

        // The warning half of the check: a label that names one host over an
        // address that goes to another is the shape of a phishing link, and the
        // moment to say so is before the browser opens.
        let label = crate::links::sanitize(&link.label).to_lowercase();
        if !label.contains(&domain.to_lowercase()) {
            self.complain(format!(
                "the link says \"{}\" but goes to {domain}",
                crate::links::shorten(&link.label, 30)
            ));
        }

        Effect::Link {
            index,
            url,
            domain,
            copy,
        }
    }

    /// The picker, once the reader has chosen.
    ///
    /// A message can carry several links, and acting on the wrong one is worse
    /// than being asked: the list is short, numbered, and cancels on Escape.
    pub fn resolve_link_picker(&mut self, index: usize) -> Effect {
        let Some(picker) = self.link_picker.take() else {
            return Effect::None;
        };
        let copy = picker.copy;
        self.mode = Mode::Normal;
        self.act_on_link(index.min(picker.links.len().saturating_sub(1)), copy)
    }

    /// How many rooms the sidebar draws, folded spaces counted as one.
    pub fn room_count(&self) -> usize {
        self.view_rooms().len()
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let room_count = self.room_count();
        if room_count == 0 {
            self.selected_room = 0;
            return;
        }
        let next = self.selected_room as isize + delta;
        self.selected_room = next.clamp(0, room_count as isize - 1) as usize;
    }
}

/// The `:` line's argument, everything after the command word.
///
/// Not split on whitespace: an argument can be a room alias, a `via` list or a
/// body, and cutting it at the first space would make half of every one of them
/// untypeable. Leading space is dropped so the first word is the command.
pub(crate) fn command_args(line: &str) -> String {
    line.trim_start()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim().to_string())
        .unwrap_or_default()
}

impl App {
    pub(crate) fn mode_label(&self) -> &'static str {
        match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
            Mode::Login => "login",
        }
    }
}
