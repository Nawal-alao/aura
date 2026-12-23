//! The application model: the state the UI reads and the actions it serves.
//!
//! [`App`] owns the rooms, the messages per room, the cursor, the drafts and the
//! queues of edits and reactions still waiting on the daemon. It is deliberately
//! free of drawing: the panes read it, the event loop mutates it, and every
//! mutation that matters sets [`App::dirty`] so the next frame knows to redraw.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use aura_core::state::{RoomPreview, SpaceRoom};
use aura_core::{CreateRoom, Phase, RoomSummary, RoomVisibility, Snapshot, Status};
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
pub(crate) const PAGE: usize = 10;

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

/// How long a join may run before the status bar stops calling it normal.
///
/// A join resolves in well under a second on a healthy server, so three seconds
/// of silence is the point where "still working" starts to read as "stuck", and
/// the reader is owed the two things that help: how long, and how to stop.
pub const SLOW_JOIN: Duration = Duration::from_secs(3);

/// A join the reader asked for that is still in flight.
///
/// The room has no id yet -- an alias only becomes one once the homeserver
/// answers -- so the alias is both the label and the key a cancel or a repeat
/// join matches on. `started` is read only through [`PendingJoin::elapsed`],
/// which is what the spinner and the status line run on.
#[derive(Debug, Clone)]
pub struct PendingJoin {
    /// What the reader typed: `#room:server`, `!id:server`, or a bare alias.
    pub room_or_alias: String,
    /// When the join was asked for, which every frame is measured from.
    pub started: Instant,
}

impl PendingJoin {
    /// Starts tracking a join that is just now on its way.
    pub fn new(room_or_alias: impl Into<String>) -> Self {
        Self {
            room_or_alias: room_or_alias.into(),
            started: Instant::now(),
        }
    }

    /// How long the join has been in flight.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSpaceJoin {
    pub room_id: String,
}

/// How long a room may take to answer before the skeleton shows.
///
/// A local or well-cached room answers in a few milliseconds, and a skeleton
/// that flashes for one frame reads as a bug rather than as progress. Under this
/// the timeline stays as it was; past it the reader is told something is coming.
pub(crate) const HISTORY_GHOST_DELAY: Duration = Duration::from_millis(200);
/// Start backfilling while five messages still remain above the cursor.
const OLDER_HISTORY_THRESHOLD: usize = 5;

/// The first history load of one room.
///
/// Keyed by room id rather than held as a single field: a reader can open one
/// room while another is still backfilling, and only the open room's state is
/// drawn. A room with no entry has either never been opened or finished loading
/// -- the two are the same to the renderer, which falls back to the room's
/// preview and then to an empty-room line.
#[derive(Debug, Clone)]
pub enum HistoryLoad {
    /// The request is out; `started` is when it went, so the skeleton can wait
    /// out [`HISTORY_GHOST_DELAY`].
    Loading { started: Instant },
    /// The request came back with nothing but a reason to show.
    Failed(String),
}

impl HistoryLoad {
    /// Starts tracking a load that is just now on its way.
    pub fn loading() -> Self {
        Self::Loading {
            started: Instant::now(),
        }
    }

    /// How long the load has been in flight; zero once it failed.
    pub fn elapsed(&self) -> Duration {
        match self {
            Self::Loading { started } => started.elapsed(),
            Self::Failed(_) => Duration::ZERO,
        }
    }

    /// Whether the load is still in flight.
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading { .. })
    }
}

/// The rooms of a space the reader opened, and where their cursor is.
///
/// The list is the daemon's answer to the hierarchy request: flat and
/// depth-first, with a resolved [`SpaceRoom::depth`] per room, drawn indented.
/// `loading` and `error` are the two other states the popup can be in -- a fetch
/// on its way, and a fetch that came back with nothing but a reason -- so the
/// overlay always has something to show rather than an empty box.
#[derive(Debug, Clone)]
pub struct SpaceBrowser {
    /// The space this browser is for, so a reply to a closed one is dropped.
    pub room_id: String,
    /// The space's display name, for the popup header.
    pub name: String,
    pub rooms: Vec<SpaceRoom>,
    /// Index into `rooms` of the row the cursor points at.
    pub selected: usize,
    /// A hierarchy request is in flight; `rooms` is not yet the space's.
    pub loading: bool,
    /// The fetch failed, with the line to show in place of a list.
    pub error: Option<String>,
    /// A room under the cursor the reader asked about; while it is up the
    /// browser shows the room's panel instead of the tree.
    pub preview: Option<PreviewPane>,
}

impl SpaceBrowser {
    /// A browser waiting on the daemon for the named space.
    pub fn loading(room_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            name: name.into(),
            rooms: Vec::new(),
            selected: 0,
            loading: true,
            error: None,
            preview: None,
        }
    }

    /// The room under the cursor, when there is one.
    pub fn selected(&self) -> Option<&SpaceRoom> {
        self.rooms.get(self.selected)
    }
}

/// The panel the browser shows for a room the reader is not in yet.
///
/// Opened by Enter on a joinable row and filled by
/// [`Event::RoomPreview`](aura_core::Event::RoomPreview). While `preview` and
/// `error` are both `None` the panel is waiting on the daemon. Deliberately not a
/// [`SpaceRoom`]: it describes the room by what the server says about it, which
/// is more than the hierarchy's one line and less than a joined room's timeline.
#[derive(Debug, Clone)]
pub struct PreviewPane {
    pub room_id: String,
    /// The name the row showed, kept so the panel has a header while the rest is
    /// still loading.
    pub name: String,
    /// The fetched metadata, once it arrives.
    pub preview: Option<RoomPreview>,
    /// The fetch failed, with the line to show in place of the details.
    pub error: Option<String>,
}

impl PreviewPane {
    /// A panel waiting on the daemon for the named room.
    fn loading(room_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            room_id: room_id.into(),
            name: name.into(),
            preview: None,
            error: None,
        }
    }

    /// Waiting on the daemon: nothing to show yet, and nothing went wrong.
    pub fn is_loading(&self) -> bool {
        self.preview.is_none() && self.error.is_none()
    }
}

/// Which field of the create dialog takes keystrokes.
///
/// The dialog is a small form rather than a single prompt: a room needs a name,
/// and a good room needs a topic, a visibility, a home space and the people to
/// invite. Tab walks the fields top to bottom; the two that are not text are
/// still steps in the walk, so the order never surprises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateFocus {
    Name,
    Topic,
    Visibility,
    Alias,
    Parent,
    Invite,
}

impl CreateFocus {
    /// The Tab order, top to bottom.
    pub const ORDER: [Self; 6] = [
        Self::Name,
        Self::Topic,
        Self::Visibility,
        Self::Alias,
        Self::Parent,
        Self::Invite,
    ];

    /// The field Tab advances to, wrapping at the end.
    pub fn next(self) -> Self {
        let index = Self::ORDER
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0);
        Self::ORDER[(index + 1) % Self::ORDER.len()]
    }

    /// The field Shift-Tab goes back to, wrapping at the top.
    pub fn prev(self) -> Self {
        let index = Self::ORDER
            .iter()
            .position(|field| *field == self)
            .unwrap_or(0);
        Self::ORDER[(index + Self::ORDER.len() - 1) % Self::ORDER.len()]
    }

    /// Whether this field is a text buffer (the others are a toggle and a
    /// picker, and take no caret).
    pub fn is_text(self) -> bool {
        matches!(self, Self::Name | Self::Topic | Self::Alias | Self::Invite)
    }

    /// The label drawn beside the field.
    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Topic => "Topic",
            Self::Visibility => "Visible",
            Self::Alias => "Alias",
            Self::Parent => "Space",
            Self::Invite => "Invite",
        }
    }
}

/// A leave waiting for `:yes`, and whether it should also forget the room.
#[derive(Debug, Clone)]
pub struct PendingLeave {
    pub room_id: String,
    pub name: String,
    /// Also forget the room once the leave is accepted.
    pub forget: bool,
}

/// The little form the create dialog edits.
///
/// Kept whole in one struct -- fields, carets, the chosen parent and the error
/// line -- so the dialog is one `Option<CreateForm>` on [`App`] and the event
/// loop cannot see half of it. The buffer/caret pairs are byte indices, exactly
/// as the composer and the login form use them.
#[derive(Debug, Clone)]
pub struct CreateForm {
    /// The dialog creates an `m.space` rather than a room.
    pub space: bool,
    pub name: String,
    pub name_cursor: usize,
    pub topic: String,
    pub topic_cursor: usize,
    /// Listed in the directory; toggled in place, not typed.
    pub public: bool,
    pub alias: String,
    pub alias_cursor: usize,
    /// Invitees as one line, split on whitespace and commas when sent.
    pub invite: String,
    pub invite_cursor: usize,
    /// The chosen parent space, as `(room_id, name)`.
    pub parent: Option<(String, String)>,
    pub focus: CreateFocus,
    /// The space picker over the parent field, when the reader opened it.
    pub picker: Option<ParentPicker>,
    /// A refusal from the last submit, shown in the dialog.
    pub error: Option<String>,
}

impl CreateForm {
    pub fn new(space: bool, name: String) -> Self {
        Self {
            space,
            name_cursor: name.len(),
            name,
            topic: String::new(),
            topic_cursor: 0,
            public: false,
            alias: String::new(),
            alias_cursor: 0,
            invite: String::new(),
            invite_cursor: 0,
            parent: None,
            focus: CreateFocus::Name,
            picker: None,
            error: None,
        }
    }

    /// The dialog's border title, which names what is being made.
    pub fn title(&self) -> &'static str {
        if self.space {
            " new space "
        } else {
            " new room "
        }
    }

    /// The editable text and its caret for a focused field, or `None` for the
    /// toggle and the picker, which take no keystrokes.
    pub fn text_mut(&mut self, focus: CreateFocus) -> Option<(&mut String, &mut usize)> {
        match focus {
            CreateFocus::Name => Some((&mut self.name, &mut self.name_cursor)),
            CreateFocus::Topic => Some((&mut self.topic, &mut self.topic_cursor)),
            CreateFocus::Alias => Some((&mut self.alias, &mut self.alias_cursor)),
            CreateFocus::Invite => Some((&mut self.invite, &mut self.invite_cursor)),
            CreateFocus::Visibility | CreateFocus::Parent => None,
        }
    }

    /// Moves focus one field forward (Tab) or back (Shift-Tab), landing the
    /// caret at the end of the field it arrives on -- what a form does, and what
    /// makes Tab feel like moving *into* the field.
    pub fn move_focus(&mut self, forward: bool) {
        self.focus = if forward {
            self.focus.next()
        } else {
            self.focus.prev()
        };
        let focus = self.focus;
        if let Some((text, cursor)) = self.text_mut(focus) {
            *cursor = text.len();
        }
    }

    /// Flips the visibility toggle.
    pub fn toggle_visibility(&mut self) {
        self.public = !self.public;
    }

    /// Turns the edited form into the request the daemon takes.
    ///
    /// The split on whitespace *and* commas lets `@ana:example.com, @bo:…` read
    /// the way people paste a list; the daemon parses and refuses, so anything
    /// that is not a user id is caught there.
    pub fn build(&self) -> CreateRoom {
        let invitees = self
            .invite
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ToString::to_string)
            .collect();

        CreateRoom {
            name: self.name.trim().to_string(),
            space: self.space,
            visibility: if self.public {
                RoomVisibility::Public
            } else {
                RoomVisibility::Private
            },
            alias: self
                .public
                .then(|| self.alias.trim().to_string())
                .filter(|alias| !alias.is_empty()),
            topic: (!self.topic.trim().is_empty()).then(|| self.topic.trim().to_string()),
            parent: self.parent.as_ref().map(|(room_id, _)| room_id.clone()),
            invitees,
        }
    }
}

/// The list of spaces the create dialog files a new room under.
///
/// Local, not a hierarchy fetch: it is the account's own joined spaces, and the
/// reader is choosing among places they can actually put a room. The first row
/// is always "no space", with an empty id, so backing out of nesting is a pick
/// rather than a missing option.
#[derive(Debug, Clone)]
pub struct ParentPicker {
    /// `(room_id, name)`; the first entry is the "no space" choice.
    pub options: Vec<(String, String)>,
    pub selected: usize,
}

impl ParentPicker {
    pub fn new(current: Option<&str>, spaces: Vec<(String, String)>) -> Self {
        let mut options = vec![(String::new(), "(no space)".to_string())];
        options.extend(spaces);
        let selected = current
            .and_then(|id| options.iter().position(|(room_id, _)| room_id == id))
            .unwrap_or(0);
        Self { options, selected }
    }

    pub fn selected(&self) -> Option<&(String, String)> {
        self.options.get(self.selected)
    }

    /// Moves the cursor, clamped to the list.
    pub fn move_by(&mut self, delta: isize) {
        let last = self.options.len().saturating_sub(1);
        let next = self.selected as isize + delta;
        self.selected = next.clamp(0, last as isize) as usize;
    }
}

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

/// How far a timeline may grow once the reader pages into the past.
///
/// The live window stays at [`HISTORY`]; this is the room for rows the reader
/// explicitly asked for by reaching the top. They are evicted from the newest
/// end, so paging far enough back eventually gives up the present rather than
/// the past the reader is reading -- the window stays bounded either way.
pub(crate) const HISTORY_PAGED: usize = 2000;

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

/// How many composer states Ctrl-r can walk back through.
///
/// A bound rather than a limit anyone reaches in a draft: one snapshot is taken
/// per edit, and the stack exists so a stray `Ctrl-u` or a bad paste can be
/// taken back, not to keep a whole session's keystrokes. Sixty-four is far past
/// the point where undo has stopped being "the last thing I did".
pub(crate) const COMPOSER_UNDO: usize = 64;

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

/// One row of the help palette: a binding and the mode(s) it answers in.
///
/// The palette lists both the Normal and the composer (Insert) keys, because a
/// reader looking up "how do I paste" wants the key that works wherever they
/// are, not only the one for the mode the popup happened to open in. `modes` is
/// every mode that binds this exact key to this action, so a chord live in both
/// (Ctrl-r undo) is one row rather than two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpEntry {
    pub key: crate::keymap::Key,
    pub action: Action,
    pub modes: Vec<Mode>,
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
    /// Rooms opened this session, shown as bufferline tabs.
    pub buffers: Vec<String>,
    /// The list the reader picks a link from, when a message carried several.
    pub link_picker: Option<LinkPicker>,
    /// The space hierarchy the reader opened with `S`, when one is up.
    pub space_browser: Option<SpaceBrowser>,
    /// A leave waiting for confirmation.
    ///
    /// Held rather than sent immediately because leaving is irreversible for the
    /// room: `:leave` typed a key away from something else is one keystroke, and
    /// the confirmation is a second, different word. Anything other than `:yes`
    /// cancels it, so a reader who changes their mind is not stuck. A `:forget`
    /// reuses this, carrying `forget: true` so the same `:yes` also erases the
    /// room.
    pub pending_leave: Option<PendingLeave>,
    /// A nonjoined parent space waiting for explicit `:yes` confirmation.
    pub pending_space_join: Option<PendingSpaceJoin>,
    /// Confirmed parent-space joins, which must not navigate to a timeline.
    pub space_joins_in_progress: HashSet<String>,
    /// The create dialog, when one is up.
    pub create: Option<CreateForm>,
    /// An attachment the daemon would not open without a word, as
    /// `(mxc_uri, file_name)`. Set when [`Event::MediaNeedsConfirmation`]
    /// arrives; `:yes` re-asks the daemon to open it against its own advice,
    /// anything else drops it.
    pub pending_media_open: Option<(String, Option<String>)>,
    /// A key the reader pressed that starts a two-key sequence, waiting for its
    /// second half.
    ///
    /// Only `g` starts one, and it is held for one keypress: a prefix that
    /// outlived the reader's attention would swallow the next command. Vim's
    /// `g`-sequences (`gg`, `gx`, `gy`) need somewhere to wait, and the keymap
    /// is deliberately single-key.
    pub pending_prefix: Option<char>,
    /// Scroll offset from the bottom, 0 meaning "pinned to the newest message".
    pub scrollback: usize,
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
    /// Event id of the blockquote currently expanded with `v`, if any.
    pub expanded_quote: Option<String>,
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
    /// Composer states Ctrl-r walks back through, newest last.
    ///
    /// One snapshot per edit, taken *before* the edit, so the top of the stack
    /// is always the draft as it was one edit ago. Bounded by [`COMPOSER_UNDO`]
    /// and emptied on send: undo takes back typing, never a message.
    pub composer_undo: Vec<(String, usize)>,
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
    /// The command palette's filter text, and whether `/` is open to type it.
    ///
    /// While the help popup is up it doubles as a command palette: `/` opens
    /// the filter, typed characters narrow the list, and the selection runs the
    /// highlighted action. Empty and closed by default so `?` still reads as
    /// plain help.
    pub help_filter: String,
    pub help_filter_mode: bool,
    pub help_filter_cursor: usize,
    /// Which row of the (filtered) palette is highlighted.
    pub help_selected: usize,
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
    /// Joins in flight, oldest first.
    ///
    /// Each one is a dimmed row above the room list and the line on the status
    /// bar, so the reader sees the command was heard before the homeserver
    /// answers. Emptied by the matching `Joined`/`JoinFailed`, or by an Esc that
    /// calls the wait off.
    pub pending_joins: Vec<PendingJoin>,
    /// The first history load of each room, while it has not answered yet.
    ///
    /// A room drops out of the map the moment its `Event::History` lands, so the
    /// presence of an entry is exactly "this room's timeline is still coming".
    pub history_loads: HashMap<String, HistoryLoad>,
    /// Rooms whose older page is on the wire right now.
    ///
    /// Kept apart from [`App::history_loads`]: an older page has no skeleton to
    /// show and must not move the cursor, so it only needs a spinner and a guard
    /// against asking twice while one is in flight.
    pub older_loads: HashSet<String>,
    /// Start times for the in-flight older pages, used by their spinner.
    older_load_started: HashMap<String, Instant>,
    /// Reasons an older page failed, kept until the reader retries it.
    pub older_failures: HashMap<String, String>,
    /// Rooms the reader has paged all the way back.
    ///
    /// The daemon says `more: false` when it reaches the start of the accessible
    /// timeline; from then on a request from the top would only come back empty,
    /// so the reminder is kept here and the request is skipped.
    pub history_exhausted: HashSet<String>,
    /// Set when the reader moves past the oldest row, drained by the event loop
    /// into a request for the page before it.
    pub(crate) wants_older: bool,
    /// Whether in-flight actions animate. Off pins every spinner to one glyph.
    pub animations: bool,
    /// Whether this locale can draw the spinner's braille. Resolved once, like
    /// the reply glyph, because it cannot change while the TUI runs.
    pub spinner_unicode: bool,
    /// Whether the terminal advertises 24-bit colour. The shimmer interpolates
    /// between theme shades, which needs truecolor; without it the placeholders
    /// are drawn fixed rather than moving. Resolved once, like the other terminal
    /// questions.
    pub truecolor: bool,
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
    /// Whether the first landing has been resolved.
    ///
    /// One shot: a snapshot arrives on every change, but the room a fresh attach
    /// lands on is chosen once. Without the flag a later snapshot would re-ask
    /// for the same room, and a room that answered empty would be re-requested on
    /// every event.
    pub landing_done: bool,
    pub login_user: String,
    pub login_pass: String,
    pub login_user_cursor: usize,
    pub login_pass_cursor: usize,
    pub login_focus: LoginFocus,
    /// Homeserver URL this TUI was configured for (shown/used on the login screen).
    pub homeserver: String,

    /// Configuration: whether the first-sync banner is enabled.
    pub sync_banner: bool,
    /// Timeout for the first sync in seconds. 0 = no timeout.
    pub sync_timeout_s: u64,
    /// Whether to replace ambiguous-width symbols with ASCII equivalents.
    pub ascii_icons: bool,
    /// Draw the body panels without borders (`:set frameless`).
    pub frameless: bool,
    /// Force a full timeline redraw (clear before drawing) on room change/resize/Ctrl-L.
    pub force_timeline_redraw: bool,
    /// When the first sync started, for elapsed time display.
    pub first_sync_started: Option<Instant>,
    /// Current fine-grained sync step from the daemon.
    pub first_sync_step: aura_core::SyncStep,
    /// Number of rooms received so far in the first sync.
    pub first_sync_rooms_count: usize,
    /// Whether the first-sync welcome banner is currently shown.
    pub show_first_sync_banner: bool,
    /// Error message if the first sync failed.
    pub first_sync_error: Option<String>,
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
            buffers: Vec::new(),
            pending_prefix: None,
            link_picker: None,
            space_browser: None,
            pending_leave: None,
            pending_space_join: None,
            space_joins_in_progress: HashSet::new(),
            create: None,
            pending_media_open: None,
            scrollback: 0,
            view_follows_cursor: false,
            cursor: None,
            expanded_quote: None,
            cursor_pinned: false,
            timelines: HashMap::new(),
            pending_reactions: VecDeque::new(),
            pending_edits: VecDeque::new(),
            focused_room: None,
            last_reported_focus: None,
            composer: String::new(),
            composer_cursor: 0,
            composer_undo: Vec::new(),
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
            help_filter: String::new(),
            help_filter_mode: false,
            help_filter_cursor: 0,
            help_selected: 0,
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
            pending_joins: Vec::new(),
            history_loads: HashMap::new(),
            older_loads: HashSet::new(),
            older_load_started: HashMap::new(),
            older_failures: HashMap::new(),
            history_exhausted: HashSet::new(),
            wants_older: false,
            animations: true,
            sync_banner: true,
            sync_timeout_s: 60,
            ascii_icons: false,
            frameless: false,
            force_timeline_redraw: false,
            spinner_unicode: aura_core::config::terminal_is_utf8(),
            truecolor: aura_core::config::terminal_is_truecolor(),
            pending: None,
            focus_composer: false,
            should_quit: false,
            read_only: false,
            read_only_warned: false,
            landing_done: false,
            images_enabled: crate::images::supported(),

            // First-sync welcome screen state.
            first_sync_started: None,
            first_sync_step: aura_core::SyncStep::Connecting,
            first_sync_rooms_count: 0,
            show_first_sync_banner: false,
            first_sync_error: None,

            login_user: String::new(),
            login_pass: String::new(),
            login_user_cursor: 0,
            login_pass_cursor: 0,
            login_focus: LoginFocus::User,
            homeserver: "https://matrix.org".to_string(),
        }
    }

    /// Marks the frame for redraw.
    #[allow(dead_code)] // used by the IPC event handler
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    /// Whether the first-sync banner should be shown based on config and environment.
    ///
    /// Respects NO_COLOR, requires a terminal, and the config option.
    fn config_sync_banner_enabled(&self) -> bool {
        self.sync_banner
            && std::env::var_os("NO_COLOR").is_none()
            && std::io::stdout().is_terminal()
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

    /// Records a join the reader asked for, unless it is already tracked.
    ///
    /// A second `:join` of the same alias while the first is still on the wire
    /// is a repeat of the same command, not two rooms: everything downstream
    /// matches on the alias, so a duplicate row would only be a row that can
    /// never be cleared on its own.
    pub fn begin_join(&mut self, room_or_alias: &str) {
        if self
            .pending_joins
            .iter()
            .any(|join| join.room_or_alias == room_or_alias)
        {
            return;
        }
        self.pending_joins.push(PendingJoin::new(room_or_alias));
        self.dirty = true;
    }

    /// Clears the pending join an outcome names, whatever it was.
    pub fn finish_join(&mut self, room_or_alias: &str) {
        let before = self.pending_joins.len();
        self.pending_joins
            .retain(|join| join.room_or_alias != room_or_alias);
        if self.pending_joins.len() != before {
            self.dirty = true;
        }
    }

    /// Drops every pending join, returning the aliases a cancel must be sent
    /// for. Empty when there was nothing in flight.
    pub fn cancel_joins(&mut self) -> Vec<String> {
        let aliases: Vec<String> = self
            .pending_joins
            .iter()
            .map(|join| join.room_or_alias.clone())
            .collect();
        if !aliases.is_empty() {
            self.pending_joins.clear();
            self.dirty = true;
        }
        aliases
    }

    /// True while a spinner should be moving, which is also while the run loop
    /// keeps redrawing an otherwise idle screen.
    pub fn is_animating(&self) -> bool {
        self.animations
            && (!self.pending_joins.is_empty()
                || self.open_room_is_loading()
                || self.open_room_is_loading_older()
                || self.show_first_sync_banner)
    }

    /// Whether the open room's first history load is still in flight.
    ///
    /// Only the open room animates: a background room backfilling itself must not
    /// keep the whole TUI redrawing at ten frames a second for a timeline nobody
    /// is looking at.
    fn open_room_is_loading(&self) -> bool {
        self.selected()
            .filter(|room| !room.is_space)
            .and_then(|room| self.history_loads.get(&room.room_id))
            .is_some_and(HistoryLoad::is_loading)
    }

    fn open_room_is_loading_older(&self) -> bool {
        self.selected()
            .filter(|room| !room.is_space)
            .is_some_and(|room| self.older_loads.contains(&room.room_id))
    }

    pub fn older_load_elapsed(&self, room_id: &str) -> Option<Duration> {
        self.older_load_started.get(room_id).map(Instant::elapsed)
    }

    /// Records that a room's first history load is on its way.
    ///
    /// Called where the request actually goes out, not when a room is selected,
    /// so a room the reader bounced off before the command was sent never flashes
    /// a skeleton it will never resolve.
    pub fn begin_history_load(&mut self, room_id: &str) {
        if self
            .status
            .rooms
            .iter()
            .any(|room| room.room_id == room_id && room.is_space)
        {
            return;
        }
        self.history_loads
            .insert(room_id.to_string(), HistoryLoad::loading());
        self.dirty = true;
    }

    /// Records that a room's history fetch failed, so the timeline can offer a
    /// retry in place of a skeleton that would otherwise never stop.
    pub fn history_failed(&mut self, room_id: &str, reason: String) {
        // Only a load still being tracked may fail: a fetch that lost its race
        // against a `History` (or a room switch) must not leave a stale error.
        if self.history_loads.contains_key(room_id) {
            self.history_loads
                .insert(room_id.to_string(), HistoryLoad::Failed(reason));
            self.dirty = true;
        }
    }

    /// The state of a room's first history load, while it has not finished
    /// successfully.
    pub fn history_load(&self, room_id: &str) -> Option<&HistoryLoad> {
        self.history_loads.get(room_id)
    }

    /// Turns a move past the oldest row into a one-shot request, if there is a
    /// page left to ask for.
    ///
    /// Returns the room id to ask about, and records that the page is in flight
    /// so a held key does not fire a request per repeat. An exhausted room, or
    /// one already loading, yields `None` and the flag is cleared either way.
    pub fn take_older_request(&mut self) -> Option<String> {
        if !self.wants_older {
            return None;
        }
        self.wants_older = false;
        let room = self.selected()?;
        if room.is_space {
            return None;
        }
        let room_id = room.room_id.clone();
        if self.history_exhausted.contains(&room_id) || self.older_loads.contains(&room_id) {
            return None;
        }
        self.older_failures.remove(&room_id);
        self.older_loads.insert(room_id.clone());
        self.older_load_started
            .insert(room_id.clone(), Instant::now());
        self.view_follows_cursor = true;
        self.dirty = true;
        Some(room_id)
    }

    /// Records that an older page could not even be asked for.
    ///
    /// The request never reached the daemon, so the in-flight marker is lifted
    /// and the next move past the top may try again.
    pub fn older_failed(&mut self, room_id: &str) {
        if self.older_loads.remove(room_id) {
            self.older_load_started.remove(room_id);
            self.older_failures
                .insert(room_id.to_string(), "daemon indisponible".to_string());
            self.dirty = true;
        }
    }

    /// Records a server-side failure without treating it as the end of history.
    pub fn older_page_failed(&mut self, room_id: &str, reason: String) {
        if self.older_loads.remove(room_id) {
            self.older_load_started.remove(room_id);
            self.older_failures.insert(room_id.to_string(), reason);
            self.dirty = true;
        }
    }

    /// Merges a page of older messages in front of the timeline.
    ///
    /// Unlike [`App::merge_history`], this leaves the cursor and the scroll
    /// where they are: the reader is at the top reading backwards, and a page
    /// that yanked the view to the newest row would fight the very gesture that
    /// asked for it. `more` is the daemon's word on whether another page exists.
    pub fn merge_history_page(&mut self, room_id: &str, incoming: Vec<Message>, more: bool) {
        self.older_loads.remove(room_id);
        self.older_load_started.remove(room_id);
        self.older_failures.remove(room_id);
        if !more {
            self.history_exhausted.insert(room_id.to_string());
        }
        if incoming.is_empty() {
            self.dirty = true;
            return;
        }

        let mut incoming = incoming;
        for message in &mut incoming {
            self.attach_waiting_reactions(message);
        }

        let mut rows = {
            let timeline = self.timelines.entry(room_id.to_string()).or_default();
            let merged: Vec<Message> = timeline.drain(..).chain(incoming).collect();
            let mut seen: HashMap<String, usize> = HashMap::with_capacity(merged.len());
            let mut rows: Vec<Message> = Vec::with_capacity(merged.len());
            for mut message in merged {
                match seen.get(&message.event_id) {
                    Some(&index) => {
                        if message.decrypted && !rows[index].decrypted {
                            let reactions = std::mem::take(&mut rows[index].reactions);
                            message.reactions = reactions;
                            rows[index] = message;
                        } else {
                            for reaction in message.reactions {
                                rows[index].attach(reaction);
                            }
                        }
                    }
                    None => {
                        seen.insert(message.event_id.clone(), rows.len());
                        rows.push(message);
                    }
                }
            }
            rows.sort_by_key(|message| message.timestamp);
            rows
        };

        for message in &mut rows {
            self.attach_waiting_edits(message);
        }

        let timeline = self.timelines.entry(room_id.to_string()).or_default();
        timeline.extend(rows);
        // Evict from the newest end: the rows just paged in are the ones the
        // reader reached the top for, so they are the ones to keep.
        while timeline.len() > HISTORY_PAGED {
            timeline.pop_back();
        }
        self.dirty = true;
    }

    /// The line the status bar shows for the join that is furthest along, and
    /// the tone to draw it in.
    ///
    /// One line for the oldest join: two at once is rare, they were asked for in
    /// order, and a bar that flickered between them would be worse than an
    /// incomplete one. Past [`SLOW_JOIN`] the line switches to a question with
    /// the one answer that helps, which is Esc.
    pub fn join_notice(&self) -> Option<(String, Tone)> {
        let join = self.pending_joins.first()?;
        let elapsed = join.elapsed();
        let alias = &join.room_or_alias;
        let glyph = if self.animations {
            crate::ui::spinner::frame(elapsed, self.spinner_unicode)
        } else {
            crate::ui::spinner::still(self.spinner_unicode)
        };
        if elapsed >= SLOW_JOIN {
            Some((
                format!(
                    "{glyph} joining {alias} — {}s, Esc to cancel",
                    elapsed.as_secs()
                ),
                Tone::Ask,
            ))
        } else {
            Some((format!("{glyph} joining {alias}…"), Tone::Info))
        }
    }

    /// The keys that mean something while the help popup is up.
    ///
    /// The popup is also a command palette. Without a filter it is a plain
    /// list: `j`/`k`/the page keys walk the selection, `/` opens the filter,
    /// Enter (or `Ctrl-x`) runs the highlighted action, and `?`/`q`/Esc close.
    /// With the filter open, typed characters narrow the list (they are routed
    /// here as text, see [`TextSlot::HelpFilter`] in `main.rs`) and only the
    /// navigation and confirm keys still act. Everything else is a no-op rather
    /// than a keypress that acts on a pane the reader cannot see.
    fn act_help(&mut self, action: Action) -> Effect {
        match action {
            Action::Down => self.move_help(1),
            Action::Up => self.move_help(-1),
            Action::PageDown => self.move_help(PAGE as i32),
            Action::PageUp => self.move_help(-(PAGE as i32)),
            Action::Top => self.help_selected = 0,
            Action::Bottom => {
                self.help_selected = self.help_matches().len().saturating_sub(1);
            }
            // `/` in Normal mode is Search; inside the palette it opens the
            // filter instead, so the same key that searches the timeline
            // searches the action list.
            Action::Search if !self.help_filter_mode => {
                self.help_filter.clear();
                self.help_filter_cursor = 0;
                self.help_filter_mode = true;
                self.help_selected = 0;
            }
            // Enter is Normal-mode `OpenRoom`; `Ctrl-x` is Normal-mode `Logout`.
            // Both are really "activate the selection" here. Running the
            // highlighted action closes the palette first, so an action that
            // opens another overlay is not immediately covered by it.
            Action::OpenRoom | Action::Logout | Action::Accept => {
                let chosen = self.help_selected_action();
                self.close_help();
                if let Some(action) = chosen {
                    return self.act(action);
                }
            }
            // `?` and `q` close the popup. `esc` clears the active filter first
            // (matching the palette header) and closes the popup on a second
            // press. A reader's instinct on a `q`-to-close popup is right far
            // more often than a wish to quit the app mid-help, and `Q`/Ctrl-c
            // still get out.
            Action::Esc if self.help_filter_mode => {
                self.help_filter.clear();
                self.help_filter_cursor = 0;
                self.help_filter_mode = false;
                self.help_selected = 0;
                self.help_scroll = 0;
            }
            Action::ToggleHelp | Action::Esc | Action::Quit => self.close_help(),
            Action::ForceQuit => self.should_quit = true,
            _ => {}
        }
        Effect::None
    }

    /// Opens the help popup on a clean palette.
    pub(crate) fn open_help(&mut self) {
        self.show_help = true;
        self.help_filter.clear();
        self.help_filter_cursor = 0;
        self.help_filter_mode = false;
        self.help_selected = 0;
        self.help_scroll = 0;
    }

    /// Hides the help popup and forgets the palette state, so the next `?`
    /// opens on a clean list rather than on a stale filter.
    fn close_help(&mut self) {
        self.show_help = false;
        self.help_filter.clear();
        self.help_filter_cursor = 0;
        self.help_filter_mode = false;
        self.help_selected = 0;
        self.help_scroll = 0;
    }

    /// Moves the palette selection by `delta`, clamped to the current list.
    fn move_help(&mut self, delta: i32) {
        let len = self.help_matches().len();
        if len == 0 {
            self.help_selected = 0;
            return;
        }
        let next = self.help_selected as i32 + delta;
        self.help_selected = next.clamp(0, len as i32 - 1) as usize;
    }

    /// The action the palette would run for the current selection.
    pub fn help_selected_action(&self) -> Option<Action> {
        let entries = self.help_matches();
        entries
            .get(self.help_selected.min(entries.len().saturating_sub(1)))
            .map(|entry| entry.action)
    }

    /// Every binding the palette can offer, in display order.
    ///
    /// Both Normal and Insert bindings are listed, each tagged with the mode it
    /// answers in, so the composer's chords are discoverable from the same list
    /// as the timeline's. A key bound to the same action in both modes (Ctrl-r
    /// undo) folds into one row carrying both tags; a key bound to *different*
    /// actions (Backtab) stays two rows, since they are genuinely two commands.
    ///
    /// Contextual filtering lives here: an action whose moment has not come is
    /// left out rather than offered and then silently ignored. `J` (join the
    /// previewed room) is the one such action today -- it only means something
    /// while a room preview is on screen.
    pub fn help_entries(&self) -> Vec<HelpEntry> {
        let mut entries: Vec<HelpEntry> = Vec::new();
        for mode in [Mode::Normal, Mode::Insert] {
            for (key, action) in self.keymap.bindings(mode) {
                if !self.help_action_applies(action) {
                    continue;
                }
                match entries
                    .iter_mut()
                    .find(|entry| entry.key == key && entry.action == action)
                {
                    Some(entry) => {
                        if !entry.modes.contains(&mode) {
                            entry.modes.push(mode);
                        }
                    }
                    None => entries.push(HelpEntry {
                        key,
                        action,
                        modes: vec![mode],
                    }),
                }
            }
        }
        // The per-mode lists come sorted by description; sorting the folded
        // list once keeps that order across the seam where the modes meet.
        entries.sort_by_key(|entry| entry.action.describe());
        entries
    }

    /// Whether an action makes sense right now, for the palette to include it.
    fn help_action_applies(&self, action: Action) -> bool {
        match action {
            Action::JoinFromPreview => self
                .space_browser
                .as_ref()
                .is_some_and(|browser| browser.preview.is_some()),
            Action::JoinUnjoinedSpace => self
                .selected()
                .is_some_and(|room| room.is_space && room.unjoined),
            _ => true,
        }
    }

    /// The palette rows for the current filter, best match first.
    ///
    /// With no filter this is [`Self::help_entries`] in its natural order. With
    /// one, a fuzzy subsequence match over `key description` keeps the list
    /// short and ranks a match near the start of the description above one
    /// buried at the end.
    pub fn help_matches(&self) -> Vec<HelpEntry> {
        let needle = self.help_filter.trim().to_lowercase();
        if needle.is_empty() {
            return self.help_entries();
        }
        let mut scored: Vec<(u32, HelpEntry)> = self
            .help_entries()
            .into_iter()
            .filter_map(|entry| {
                let hay = format!(
                    "{} {}",
                    crate::ui::help::render_key(&entry.key),
                    entry.action.describe()
                )
                .to_lowercase();
                fuzzy_score(&hay, &needle).map(|score| (score, entry))
            })
            .collect();
        // Higher score first; the stable sort keeps the natural order on ties so
        // equal matches do not shuffle between frames.
        scored.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        scored.into_iter().map(|(_, entry)| entry).collect()
    }

    /// The keys that mean something while the space browser is up.
    ///
    /// `j`/`k` (and the arrows, the page keys, `gg`/`G`) walk the tree; Enter
    /// opens the room under the cursor when the reader is already in it. A room
    /// they are not in yet opens a preview of it, and `J` joins from there. `S`
    /// and `?` close the popup; while a preview is up, `Esc` backs out to the
    /// tree and `J` joins. Everything else is swallowed so a stray verb cannot
    /// act on the room behind the popup.
    fn act_space_browser(&mut self, action: Action) -> Effect {
        // A preview sits over the list and owns its own, smaller key set.
        if let Some(room_id) = self
            .space_browser
            .as_ref()
            .and_then(|browser| browser.preview.as_ref())
            .map(|pane| pane.room_id.clone())
        {
            return match action {
                Action::JoinFromPreview => {
                    // The browser goes away so the pending-join row and, after
                    // it, the room itself are what the reader lands on.
                    self.space_browser = None;
                    self.pane = Pane::Timeline;
                    Effect::Join(room_id)
                }
                // Back out one level -- the tree -- rather than all the way out.
                Action::Esc => {
                    if let Some(browser) = self.space_browser.as_mut() {
                        browser.preview = None;
                    }
                    Effect::None
                }
                Action::BrowseSpace | Action::Quit => {
                    self.space_browser = None;
                    Effect::None
                }
                _ => Effect::None,
            };
        }

        let Some(browser) = self.space_browser.as_mut() else {
            return Effect::None;
        };
        match action {
            Action::Down => {
                browser.selected = (browser.selected + 1).min(browser.rooms.len().saturating_sub(1))
            }
            Action::Up => browser.selected = browser.selected.saturating_sub(1),
            Action::PageDown => {
                browser.selected =
                    (browser.selected + PAGE as usize).min(browser.rooms.len().saturating_sub(1));
            }
            Action::PageUp => browser.selected = browser.selected.saturating_sub(PAGE as usize),
            Action::Top => browser.selected = 0,
            Action::Bottom => browser.selected = browser.rooms.len().saturating_sub(1),
            Action::OpenRoom => {
                let Some(room) = browser.selected() else {
                    return Effect::None;
                };
                if room.joined {
                    let room_id = room.room_id.clone();
                    self.space_browser = None;
                    self.pane = Pane::Timeline;
                    return Effect::OpenRoom(room_id);
                }
                // Not in it yet: show what the server knows about it, and offer
                // to join from there.
                let room_id = room.room_id.clone();
                let name = room.name.clone();
                browser.preview = Some(PreviewPane::loading(room_id.clone(), name));
                return Effect::RoomPreview(room_id);
            }
            Action::ToggleHelp => {
                self.space_browser = None;
                self.open_help();
            }
            Action::BrowseSpace | Action::Esc | Action::Quit => self.space_browser = None,
            _ => {}
        }
        Effect::None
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

    /// Toggles the frameless body layout, or sets it explicitly.
    ///
    /// A full body redraw is latched so the panel chrome (borders versus
    /// surface fill) is rewritten rather than patched over the previous mode.
    pub fn set_frameless(&mut self, on: Option<bool>) {
        self.frameless = on.unwrap_or(!self.frameless);
        self.force_timeline_redraw = true;
        self.invalidate();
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

    /// Opens the space browser, waiting on the daemon for the space's rooms.
    ///
    /// The overlay comes up immediately in its loading state rather than after
    /// the fetch: the reader pressed a key and deserves an answer now, and the
    /// spinner is that answer while the pages are walked.
    pub fn open_space_browser(&mut self, room_id: &str, name: &str) {
        self.space_browser = Some(SpaceBrowser::loading(room_id, name));
        // The browser is the modal thing now; the help pane behind it would only
        // be in the way of the keymap it is documenting.
        self.show_help = false;
        self.dirty = true;
    }

    /// Fills the browser with a hierarchy that arrived, if it is still wanted.
    ///
    /// Returns whether it was, so the caller can tell a reply for the open
    /// space from one for a browser the reader already closed.
    pub fn space_hierarchy(&mut self, room_id: &str, rooms: Vec<SpaceRoom>) -> bool {
        let Some(browser) = self.space_browser.as_mut() else {
            return false;
        };
        if browser.room_id != room_id {
            return false;
        }
        browser.selected = 0;
        browser.rooms = rooms;
        browser.loading = false;
        browser.error = None;
        self.dirty = true;
        true
    }

    /// Shows a hierarchy fetch's failure in the open browser, if it is the one
    /// that asked. Returns whether the browser consumed it.
    pub fn space_hierarchy_failed(&mut self, room_id: &str, reason: String) -> bool {
        let Some(browser) = self.space_browser.as_mut() else {
            return false;
        };
        if browser.room_id != room_id {
            return false;
        }
        browser.loading = false;
        browser.error = Some(reason);
        self.dirty = true;
        true
    }

    /// Fills the preview panel with a room that arrived, if it is still wanted.
    ///
    /// Returns whether it was, so the caller can tell a preview for the room on
    /// screen from one the reader has already backed out of.
    pub fn room_preview(&mut self, room_id: &str, preview: RoomPreview) -> bool {
        let Some(pane) = self
            .space_browser
            .as_mut()
            .and_then(|browser| browser.preview.as_mut())
        else {
            return false;
        };
        if pane.room_id != room_id {
            return false;
        }
        pane.preview = Some(preview);
        pane.error = None;
        self.dirty = true;
        true
    }

    /// Shows a preview fetch's failure in the open panel, if it is the one that
    /// asked. Returns whether the panel consumed it.
    pub fn room_preview_failed(&mut self, room_id: &str, reason: String) -> bool {
        let Some(pane) = self
            .space_browser
            .as_mut()
            .and_then(|browser| browser.preview.as_mut())
        else {
            return false;
        };
        if pane.room_id != room_id {
            return false;
        }
        pane.error = Some(reason);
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
    /// "not logged in". The username is prefilled from the account named in the
    /// configuration, or, when none is named, from the last account the daemon
    /// saw -- so a re-login is a password away. The password field is emptied,
    /// because it only ever holds the digits of one attempt.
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

    /// Opens the create dialog, pre-focused on the name.
    ///
    /// A room typed on the command line (`:create project room`) prefills the
    /// name so the reader who already said it does not say it twice. The rest of
    /// the form -- topic, visibility, home space, invitees -- is answered in the
    /// dialog, which is why the command opens a popup instead of creating.
    pub fn open_create(&mut self, space: bool, name: String) {
        self.create = Some(CreateForm::new(space, name));
        self.mode = Mode::Create;
        self.show_help = false;
        self.space_browser = None;
        self.dirty = true;
    }

    /// Opens the space picker over the parent field, listing the account's own
    /// joined spaces plus a "no space" row.
    pub fn open_parent_picker(&mut self) {
        let spaces = self
            .status
            .rooms
            .iter()
            .filter(|room| room.is_space)
            .map(|room| (room.room_id.clone(), room.name.clone()))
            .collect();
        let Some(form) = self.create.as_mut() else {
            return;
        };
        let current = form.parent.as_ref().map(|(room_id, _)| room_id.as_str());
        form.picker = Some(ParentPicker::new(current, spaces));
        self.dirty = true;
    }

    /// Takes the picked row as the parent (or clears it) and closes the picker.
    pub fn choose_parent(&mut self) {
        let Some(form) = self.create.as_mut() else {
            return;
        };
        let Some(picker) = form.picker.as_ref() else {
            return;
        };
        form.parent = picker
            .selected()
            .filter(|(room_id, _)| !room_id.is_empty())
            .map(|(room_id, name)| (room_id.clone(), name.clone()));
        form.picker = None;
        self.dirty = true;
    }

    /// Validates the form and closes it, returning the request to send.
    ///
    /// Returns `None` and fills the dialog's error line when it cannot be sent
    /// (an empty name), so the popup stays up with the reason rather than
    /// vanishing and leaving the reader to guess. The daemon re-checks every
    /// field it parses; this only catches what the reader can fix in place.
    pub fn submit_create(&mut self) -> Option<CreateRoom> {
        let form = self.create.as_mut()?;
        if form.name.trim().is_empty() {
            form.error = Some("a name is required".to_string());
            self.dirty = true;
            return None;
        }
        let request = form.build();
        self.create = None;
        self.mode = Mode::Normal;
        self.dirty = true;
        Some(request)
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

        // Track first-sync welcome screen state.
        let was_first_sync = self.first_sync_started.is_some();
        let now_rooms = status.rooms.len();
        let rooms_arrived = now_rooms > 0;
        let is_first_sync_now = !status.cached && status.phase == Phase::Syncing && !rooms_arrived;

        // Check for first-sync timeout.
        let timed_out = if let Some(started) = self.first_sync_started {
            let elapsed = started.elapsed();
            self.sync_timeout_s > 0 && elapsed >= Duration::from_secs(self.sync_timeout_s)
        } else {
            false
        };

        if is_first_sync_now && !was_first_sync {
            // Entering first sync without cache: start the welcome screen.
            self.first_sync_started = Some(std::time::Instant::now());
            self.first_sync_step = status.step;
            self.first_sync_rooms_count = 0;
            // Show banner if config allows, terminal supports it, and NO_COLOR not set.
            self.show_first_sync_banner = self.config_sync_banner_enabled();
            self.first_sync_error = None;
        } else if was_first_sync && (rooms_arrived || status.phase == Phase::Live) {
            // Rooms arrived or the daemon is live: leave the first-sync screen,
            // even if the local timeout window elapsed while reconnecting.
            self.first_sync_started = None;
            self.first_sync_step = aura_core::SyncStep::Done;
            self.first_sync_rooms_count = now_rooms;
            self.show_first_sync_banner = false;
            self.first_sync_error = None;
        } else if was_first_sync && (!is_first_sync_now || status.phase == Phase::Error) {
            // Exiting first sync (sync completed/failed without rooms).
            self.first_sync_started = None;
            self.first_sync_step = aura_core::SyncStep::Done;
            self.first_sync_rooms_count = now_rooms;
            self.show_first_sync_banner = false;
            self.first_sync_error = None;
        } else if timed_out && is_first_sync_now {
            // Still waiting for the first rooms after the timeout window.
            self.first_sync_error = Some(format!(
                "timed out after {}s — the server is unreachable or the session has expired",
                self.sync_timeout_s
            ));
            self.show_first_sync_banner = self.config_sync_banner_enabled();
        } else if is_first_sync_now {
            // Still in first sync: update step and room count.
            self.first_sync_step = status.step;
            self.first_sync_rooms_count = now_rooms;
            // Check for error during first sync.
            if status.phase == Phase::Error {
                self.first_sync_error = status.warnings.first().cloned();
            }
            // If rooms just arrived, we'll transition on next status.
        } else if status.phase == Phase::Live {
            // Fully live: ensure first-sync state is cleared.
            self.first_sync_started = None;
            self.first_sync_step = aura_core::SyncStep::Done;
            self.first_sync_rooms_count = now_rooms;
            self.show_first_sync_banner = false;
            self.first_sync_error = None;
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
        // The daemon shows a message the moment it is sent, and the same event
        // comes back in the next `/sync`; the second copy is that message, not a
        // new one. Delivery is not ordered, so the guard is the event id rather
        // than "the last row". A row with no id yet (a locally built one) is
        // never a duplicate.
        if !message.event_id.is_empty()
            && let Some(existing) = self.timelines.get_mut(room_id).and_then(|timeline| {
                timeline
                    .iter_mut()
                    .find(|row| row.event_id == message.event_id)
            })
        {
            // A message that could not be decrypted is re-delivered once its key
            // arrives: the same event, now readable. Replace the row in place --
            // keeping the reactions it already collected -- rather than dropping
            // the copy, which would leave the placeholder on screen forever, or
            // appending a second line for one event. A duplicate that is no more
            // readable than what is already there is still just a duplicate.
            if message.decrypted && !existing.decrypted {
                let reactions = std::mem::take(&mut existing.reactions);
                *existing = message;
                existing.reactions = reactions;
                self.dirty = true;
            }
            return;
        }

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

    /// The room a fresh attach lands on, when its history must be fetched.
    ///
    /// A snapshot carries the room list and not the conversation, so the room the
    /// app opens on arrives empty. The daemon clears its focus when the last
    /// client disconnects, so after a TUI restart `active_room` is gone and the
    /// first row -- often a space heading -- would otherwise be shown with nothing
    /// under it. Landing therefore prefers the room a snapshot restored, and
    /// failing that the first real room with something to read: a space has no
    /// conversation, so a heading is never a landing.
    ///
    /// Returns `None` once there is nothing to do -- already landed, focused by a
    /// click, read-only, no rooms yet, or the room already on screen -- and never
    /// asks twice. `j`/`k` after the landing only preview; `Enter` opens.
    pub fn take_landing_load(&mut self) -> Option<String> {
        if self.landing_done
            || self.focused_room.is_some()
            || self.read_only
            || self.status.rooms.is_empty()
        {
            return None;
        }
        self.landing_done = true;

        let (index, room_id) = {
            let rooms = self.view_rooms();
            // The selection a snapshot restored wins, when it names a real room.
            let restored = rooms
                .get(self.selected_room)
                .is_some_and(|room| !room.is_space);
            let index = if restored {
                Some(self.selected_room)
            } else {
                rooms
                    .iter()
                    .position(|room| !room.is_space && !room.preview.is_empty())
                    .or_else(|| rooms.iter().position(|room| !room.is_space))
            }?;
            (index, rooms[index].room_id.clone())
        };

        self.selected_room = index;
        self.dirty = true;
        if self.has_history(&room_id) {
            return None;
        }
        self.begin_history_load(&room_id);
        Some(room_id)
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
        // The answer landed, empty or not, so the skeleton must not outlive it:
        // an empty batch is a room that really has no messages, which is a
        // different thing on screen from a room still being loaded.
        let was_loading = self.history_loads.remove(room_id).is_some();
        if incoming.is_empty() {
            if was_loading {
                self.dirty = true;
            }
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
            // they met here. If the duplicate carries a readable body that the
            // kept row lacks (a late-arriving key, or a backfill that decrypted
            // what the live pass could not), upgrade the kept row in place rather
            // than letting an undecryptable placeholder win by arrival order.
            let mut seen: HashMap<String, usize> = HashMap::with_capacity(merged.len());
            let mut rows: Vec<Message> = Vec::with_capacity(merged.len());
            for mut message in merged {
                match seen.get(&message.event_id) {
                    Some(&index) => {
                        if message.decrypted && !rows[index].decrypted {
                            let reactions = std::mem::take(&mut rows[index].reactions);
                            message.reactions = reactions;
                            rows[index] = message;
                        } else {
                            for reaction in message.reactions {
                                rows[index].attach(reaction);
                            }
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
                if self.view_rooms()[index].is_space {
                    self.complain("a space cannot be opened as a room".to_string());
                    self.dirty = true;
                    return false;
                }
                self.selected_room = index;
                self.pane = Pane::Timeline;
                self.scrollback = 0;
                // A pending request belonged to the room being left.
                self.wants_older = false;
                // A fresh room: the cursor follows again, pointing at the newest
                // message the timeline already holds.
                self.cursor_pinned = false;
                self.follow_newest(room_id);
                self.force_timeline_redraw = true;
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
        if room.is_space {
            return;
        }
        if step < 0 && self.older_loads.contains(&room.room_id) {
            return;
        }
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

        // Pressing older at the oldest row is a request for what came before it.
        // Clamped at the top, the cursor would otherwise sit there doing nothing
        // while the reader keeps asking.
        if step < 0
            && (index == 0
                || (next <= OLDER_HISTORY_THRESHOLD - 1 && index > next)
                || (self.older_failures.contains_key(&room.room_id)
                    && next <= OLDER_HISTORY_THRESHOLD - 1))
        {
            self.wants_older = true;
        }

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
            "bootstrap" => {
                // Bare `:bootstrap` tries without a password; the daemon says
                // when the server wants one and the reader runs it again with
                // the password on the line, like `:recovery recover` already
                // takes the key.
                let rest = command_args(&line);
                Effect::BootstrapCrossSigning {
                    password: (!rest.is_empty()).then(|| rest.to_string()),
                }
            }
            "identity" => {
                // `:identity reset` is destructive (other sessions de-verify),
                // so the password is demanded up front: nothing is reset until
                // the reader proves they own the account.
                let rest = command_args(&line);
                let mut parts = rest.splitn(2, char::is_whitespace);
                let action = parts.next().unwrap_or_default();
                if action == "reset" {
                    let password = parts.next().unwrap_or_default().trim();
                    if password.is_empty() {
                        self.complain(
                            aura_core::i18n::t(aura_core::i18n::Msg::UsageIdentityReset)
                                .to_string(),
                        );
                        self.dirty = true;
                        Effect::None
                    } else {
                        Effect::ResetIdentity {
                            password: password.to_string(),
                        }
                    }
                } else {
                    self.complain(
                        aura_core::i18n::t(aura_core::i18n::Msg::UsageIdentityReset).to_string(),
                    );
                    self.dirty = true;
                    Effect::None
                }
            }
            "q" | "quit" => {
                self.should_quit = true;
                Effect::None
            }
            "help" => {
                if self.show_help {
                    self.close_help();
                } else {
                    self.open_help();
                }
                Effect::None
            }
            "logout" => Effect::Logout,
            "yes" => {
                // Anything other than an explicit pending operation is not
                // confirmed, so a stale prompt cannot trigger an action.
                match self.pending_leave.take() {
                    Some(pending) => Effect::Leave {
                        room_id: pending.room_id,
                        name: pending.name,
                        forget: pending.forget,
                    },
                    None => match self.pending_space_join.take() {
                        Some(pending) => Effect::JoinSpace(pending.room_id),
                        None => match self.pending_media_open.take() {
                            Some((mxc_uri, file_name)) => Effect::OpenMedia {
                                mxc_uri,
                                file_name,
                                force: true,
                            },
                            None => {
                                self.complain("nothing to confirm".to_string());
                                self.dirty = true;
                                Effect::None
                            }
                        },
                    },
                }
            }
            "no" => {
                let had_leave = self.pending_leave.take().is_some();
                let had_space = self.pending_space_join.take().is_some();
                let had_media = self.pending_media_open.take().is_some();
                if had_leave || had_space || had_media {
                    self.say(match aura_core::i18n::system_lang() {
                        aura_core::i18n::Lang::Fr => "annulé".to_string(),
                        _ => "cancelled".to_string(),
                    });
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
                self.pending_leave = Some(PendingLeave {
                    room_id,
                    name,
                    forget: false,
                });
                self.pending_space_join = None;
                self.pending_media_open = None;
                self.ask(aura_core::i18n::t(aura_core::i18n::Msg::ConfirmLeave).to_string());
                self.dirty = true;
                Effect::None
            }
            "forget" => {
                // Leaving *and* forgetting, the permanent version of `:leave`.
                // The same confirmation carries it: the reader who typed
                // `:forget` still has to answer `:yes`.
                let Some(room) = self.selected() else {
                    self.complain("no room selected".to_string());
                    self.dirty = true;
                    return Effect::None;
                };
                let room_id = room.room_id.clone();
                let name = room.name.clone();
                self.pending_leave = Some(PendingLeave {
                    room_id,
                    name,
                    forget: true,
                });
                self.pending_space_join = None;
                self.pending_media_open = None;
                self.ask(aura_core::i18n::t(aura_core::i18n::Msg::ConfirmForget).to_string());
                self.dirty = true;
                Effect::None
            }
            "invite" => {
                // The open room, like `:leave`: the daemon invites to the room
                // the reader is in, and refuses a malformed id with a line.
                let rest = command_args(&line).trim().to_string();
                if rest.is_empty() {
                    self.complain("usage: :invite @user:server".to_string());
                    self.dirty = true;
                    return Effect::None;
                }
                let Some(room) = self.selected() else {
                    self.complain("no room selected".to_string());
                    self.dirty = true;
                    return Effect::None;
                };
                Effect::Invite {
                    room_id: room.room_id.clone(),
                    user_id: rest,
                }
            }
            "create" => {
                // Opens the dialog rather than creating from the line: a room is
                // named, described and filed in it, and answering with one field
                // on the command line would hide the rest. A name on the line
                // prefills the first field.
                self.open_create(false, command_args(&line));
                Effect::None
            }
            "createspace" => {
                self.open_create(true, command_args(&line));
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
            "set" => {
                // Runtime toggles. Only `frameless` is settable for now; a bare
                // word toggles it, an explicit `on`/`off` pins it.
                let rest = command_args(&line);
                let mut parts = rest.split_whitespace();
                match (parts.next(), parts.next(), parts.next()) {
                    (Some("frameless"), None, None) => {
                        self.set_frameless(None);
                        self.say(format!(
                            "frameless: {}",
                            if self.frameless { "on" } else { "off" }
                        ));
                        Effect::None
                    }
                    (Some("frameless"), Some(value), None) => match parse_on_off(value) {
                        Some(on) => {
                            self.set_frameless(Some(on));
                            self.say(format!(
                                "frameless: {}",
                                if self.frameless { "on" } else { "off" }
                            ));
                            Effect::None
                        }
                        None => {
                            self.complain(format!("usage: :set frameless [on|off] (got {value})"));
                            self.dirty = true;
                            Effect::None
                        }
                    },
                    _ => {
                        self.complain("usage: :set frameless [on|off]".to_string());
                        self.dirty = true;
                        Effect::None
                    }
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
        // The space browser is modal, and above the help pane: it owns j/k, the
        // arrows, Enter and Esc while it is up, so a stray `j` cannot move the
        // room selection behind the popup. Quit still falls through, because
        // being unable to leave is not what "modal" should mean.
        if self.space_browser.is_some() && !matches!(action, Action::Quit | Action::ForceQuit) {
            return self.act_space_browser(action);
        }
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
            Action::Insert | Action::ToggleCompose => {
                if self.selected().is_some_and(|room| room.is_space) {
                    return Effect::None;
                }
                // Entering Insert mode is the whole point of `i`: the composer
                // takes focus *and* keys become text.
                self.pane = Pane::Composer;
                self.mode = Mode::Insert;
                Effect::FocusComposer
            }
            Action::Append => {
                if self.selected().is_some_and(|room| room.is_space) {
                    return Effect::None;
                }
                // `a` focuses the composer but keeps the draft intact.
                self.pane = Pane::Composer;
                self.mode = Mode::Insert;
                Effect::FocusComposer
            }
            Action::NewLine => {
                if self.selected().is_some_and(|room| room.is_space) {
                    return Effect::None;
                }
                // `o` opens the composer on a fresh line (like vim's o for input).
                self.pane = Pane::Composer;
                self.mode = Mode::Insert;
                if self.pane == Pane::Composer && !self.composer.is_empty() {
                    // keep current draft and add a line break at cursor
                }
                if !self.composer.is_empty() {
                    self.note_composer_edit();
                    let cursor = self.composer_cursor.min(self.composer.len());
                    if cursor == 0 || self.composer.as_bytes().get(cursor - 1) != Some(&b'\n') {
                        self.composer.insert(cursor, '\n');
                        self.composer_cursor = cursor + 1;
                    }
                }
                Effect::FocusComposer
            }
            Action::Esc => {
                // Leaving the link list is the same gesture as leaving anything
                // else: back out, open nothing, and say so.
                if self.link_picker.take().is_some() {
                    self.mode = Mode::Normal;
                    self.say(match aura_core::i18n::system_lang() {
                        aura_core::i18n::Lang::Fr => "annulé".to_string(),
                        _ => "cancelled".to_string(),
                    });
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
                // A join in flight is the reader's to call off. Esc has already
                // done its usual job of leaving whatever mode was open; this is
                // the one extra thing it owes while a network call is pending,
                // and it is the answer the status line offers once the wait has
                // gone on long enough to say so.
                if !self.pending_joins.is_empty() {
                    let aliases = self.cancel_joins();
                    let list = aliases.join(", ");
                    self.say(match aura_core::i18n::system_lang() {
                        aura_core::i18n::Lang::Fr => format!("annulation de la connexion à {list}"),
                        _ => format!("cancelled joining {list}"),
                    });
                    return Effect::CancelJoin(aliases);
                }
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
                match self.selected().cloned() {
                    Some(room) if room.is_space => {
                        self.toggle_selected_space();
                        Effect::None
                    }
                    Some(room) => Effect::OpenRoom(room.room_id),
                    None => Effect::None,
                }
            }
            // Folding is what makes a space bearable when it holds a dozen rooms
            // and the reader only wants its own. A folded space keeps its
            // heading, so the row never disappears: only its children do.
            Action::ToggleSpace => {
                self.toggle_selected_space();
                Effect::None
            }
            // Opening a space's room list: the browser comes up at once, in its
            // loading state, and the daemon is asked for the hierarchy. Only a
            // space has rooms to show, and saying so beats a key that silently
            // does nothing on a plain room.
            Action::BrowseSpace => {
                let Some(room) = self.selected().cloned() else {
                    return Effect::None;
                };
                if !room.is_space {
                    self.complain(format!("{} is not a space", room.name));
                    self.dirty = true;
                    return Effect::None;
                }
                self.open_space_browser(&room.room_id, &room.name);
                Effect::BrowseSpace(room.room_id)
            }
            Action::JoinUnjoinedSpace => {
                let Some(room) = self
                    .selected()
                    .filter(|room| room.is_space && room.unjoined)
                    .cloned()
                else {
                    self.complain("selected row is not an unjoined space".to_string());
                    self.dirty = true;
                    return Effect::None;
                };
                self.pending_leave = None;
                self.pending_media_open = None;
                self.pending_space_join = Some(PendingSpaceJoin {
                    room_id: room.room_id,
                });
                let question = match aura_core::i18n::system_lang() {
                    aura_core::i18n::Lang::Fr => {
                        format!(
                            "rejoindre l’espace « {} » ? tape :yes pour confirmer (:no annule)",
                            room.name
                        )
                    }
                    aura_core::i18n::Lang::En => {
                        format!(
                            "join space \"{}\"? type :yes to confirm (:no cancels)",
                            room.name
                        )
                    }
                };
                self.ask(question);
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
                self.mode = Mode::Search;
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
                if self.show_help {
                    self.close_help();
                } else {
                    self.open_help();
                }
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
            // Search prompt submit (explicit action in Search mode/keymap).
            Action::SubmitSearch => self.submit_search(),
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
            // `C` and `ctrl-n` open the create dialog rather than creating
            // anything outright: the rest of a room (topic, visibility, home
            // space, invites) is answered in the form, and the command line has
            // only room for a name.
            Action::NewRoom => {
                self.open_create(false, String::new());
                Effect::None
            }
            Action::NewSpace => {
                self.open_create(true, String::new());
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
                // `g` jumps to the oldest message we hold, and asks for the page
                // before it: the reader clearly wants the start of the room.
                self.scrollback = usize::MAX;
                if self.pane == Pane::Timeline {
                    self.move_cursor_to_first();
                    self.wants_older = true;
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
            Action::ToggleQuote => self.toggle_quote(),
            Action::ReactToMessage => self.react_to_cursor_message(),
            // The same toggle as `r`, reachable while typing; `Backtab` is not
            // a character, so it is not eaten by text entry in Insert mode.
            Action::ToggleReaction => self.react_to_cursor_message(),
            Action::Yank => self.yank_cursor_message(),
            Action::Paste => Effect::PasteClipboard,
            Action::KillLine => self.kill_composer_line(),
            Action::DeleteWord => self.delete_previous_word(),
            Action::DeleteLine => self.clear_composer_line(),
            Action::Undo => self.undo_composer(),
            Action::Redraw => {
                self.force_timeline_redraw = true;
                self.dirty = true;
                Effect::None
            }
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
                force: false,
            },
            None => {
                self.complain("message has no attachment to open".to_string());
                self.dirty = true;
                Effect::None
            }
        }
    }

    pub(crate) fn toggle_quote(&mut self) -> Effect {
        let Some((_, message)) = self.cursor_message() else {
            self.say("no message selected — point at one with j/k, then press v");
            return Effect::None;
        };
        if !crate::markdown::contains_blockquote(&message.body) {
            self.say("no quoted passage in this message");
            return Effect::None;
        }

        let event_id = message.event_id.clone();
        if self.expanded_quote.as_deref() == Some(&event_id) {
            self.expanded_quote = None;
            self.say("quote collapsed");
        } else {
            self.expanded_quote = Some(event_id);
            self.say("quote expanded");
        }
        Effect::None
    }

    /// The daemon held an attachment back because its type is risky to open
    /// blind. Shows the question on the status line and remembers it for a
    /// `:yes`.
    pub(crate) fn media_needs_confirmation(&mut self, mxc_uri: String, file_name: Option<String>) {
        let label = file_name.as_deref().map_or_else(
            || "this attachment".to_string(),
            |name| format!("\"{name}\""),
        );
        self.pending_leave = None;
        self.pending_space_join = None;
        self.pending_media_open = Some((mxc_uri, file_name));
        self.ask(format!(
            "{label} can run or render as a document — type :yes to open it anyway"
        ));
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

    /// Pushes the current draft onto the undo stack before an edit.
    ///
    /// A no-op when the stack's top already holds this exact state, so an edit
    /// that lands where the last one left off does not fill the stack with
    /// duplicates. Bounded by [`COMPOSER_UNDO`], so a long typing session
    /// cannot grow it without limit.
    pub(crate) fn note_composer_edit(&mut self) {
        let state = (self.composer.clone(), self.composer_cursor);
        if self.composer_undo.last() == Some(&state) {
            return;
        }
        self.composer_undo.push(state);
        if self.composer_undo.len() > COMPOSER_UNDO {
            self.composer_undo.remove(0);
        }
    }

    /// Makes the composer the thing being typed into, returning the effect that
    /// moves the terminal cursor with it.
    ///
    /// A composer edit that ran with the composer closed would be invisible:
    /// `D`, `p` and Ctrl-r are reachable in Normal mode, and the composer row
    /// is only drawn while it is focused. The edits that can run outside Insert
    /// mode therefore put the reader back in the composer first.
    fn enter_composer(&mut self) -> Effect {
        let already = self.pane == Pane::Composer && self.mode == Mode::Insert;
        self.pane = Pane::Composer;
        self.mode = Mode::Insert;
        if already {
            Effect::None
        } else {
            Effect::FocusComposer
        }
    }

    /// The byte index where the composer line holding the cursor begins.
    fn composer_line_start(&self) -> usize {
        let cursor = self.composer_cursor.min(self.composer.len());
        self.composer[..cursor].rfind('\n').map_or(0, |at| at + 1)
    }

    /// The byte index where the composer line holding the cursor ends, its
    /// newline excluded.
    fn composer_line_end(&self) -> usize {
        let cursor = self.composer_cursor.min(self.composer.len());
        self.composer[cursor..]
            .find('\n')
            .map_or(self.composer.len(), |at| cursor + at)
    }

    /// Erases from the cursor back to the start of its line (Ctrl-u).
    ///
    /// The newline is left in place: killing a line is not joining two of them,
    /// and the draft's shape is the reader's. A cursor already at the start of
    /// its line has nothing to do and says nothing, the way the same key does
    /// in a shell.
    pub(crate) fn kill_composer_line(&mut self) -> Effect {
        let start = self.composer_line_start();
        let cursor = self.composer_cursor.min(self.composer.len());
        if start == cursor {
            return Effect::None;
        }
        self.note_composer_edit();
        self.composer.replace_range(start..cursor, "");
        self.composer_cursor = start;
        self.enter_composer()
    }

    /// Erases the word before the cursor, stopping at the whitespace that ends
    /// it (Ctrl-w).
    ///
    /// One press per word: the word in front of the cursor goes, and the blanks
    /// that were already between it and the cursor go with the next press, so
    /// "foo  bar" loses "bar", then "foo  ". A newline ends the search, so the
    /// key never joins two composer lines by eating into the one above.
    pub(crate) fn delete_previous_word(&mut self) -> Effect {
        let cursor = self.composer_cursor.min(self.composer.len());
        let mut start = cursor;
        let mut chars = self.composer[..cursor].char_indices().rev().peekable();
        // Skip the run of blanks the cursor sits after, but stop at a newline.
        while let Some(&(index, ch)) = chars.peek() {
            if ch == ' ' || ch == '\t' {
                start = index;
                chars.next();
            } else {
                break;
            }
        }
        // Then the word itself, up to the blank or newline in front of it.
        while let Some(&(index, ch)) = chars.peek() {
            if ch == ' ' || ch == '\t' || ch == '\n' {
                break;
            }
            start = index;
            chars.next();
        }
        if start == cursor {
            return Effect::None;
        }
        self.note_composer_edit();
        self.composer.replace_range(start..cursor, "");
        self.composer_cursor = start;
        self.enter_composer()
    }

    /// Empties the composer line the cursor is on (`D`).
    ///
    /// The line goes, not the newline at its end: this is "empty this line",
    /// not "join the next one up". The composer is focused first, because `D`
    /// is a Normal-mode key and a cleared line the reader cannot see would read
    /// as the key having done nothing.
    pub(crate) fn clear_composer_line(&mut self) -> Effect {
        let start = self.composer_line_start();
        let end = self.composer_line_end();
        if start == end {
            self.complain("nothing to clear on this line".to_string());
            return Effect::None;
        }
        self.note_composer_edit();
        self.composer.replace_range(start..end, "");
        self.composer_cursor = start;
        self.say("line cleared");
        self.enter_composer()
    }

    /// Takes back the last composer edit (Ctrl-r).
    ///
    /// Only the draft is undone. A sent message is gone from here the moment
    /// Enter is pressed -- [`App::send_composer`] empties the stack -- and a
    /// message deleted on the server is not something a draft can restore;
    /// undo puts back typing, never a message. The composer is opened so the
    /// restored draft is on screen.
    pub(crate) fn undo_composer(&mut self) -> Effect {
        let Some((text, cursor)) = self.composer_undo.pop() else {
            self.complain("nothing left to undo".to_string());
            return Effect::None;
        };
        self.composer = text;
        self.composer_cursor = cursor.min(self.composer.len());
        self.say("undone");
        self.enter_composer()
    }

    /// Copies the text of the message under the cursor (`y`).
    ///
    /// Through an effect, like the link verbs: the copy is a terminal-side
    /// action and the model does not touch the clipboard. A row with no text --
    /// an attachment with no caption, say -- says so rather than copying an
    /// empty string over whatever was there.
    pub(crate) fn yank_cursor_message(&mut self) -> Effect {
        let Some((_, message)) = self.cursor_message() else {
            self.status_line =
                Some("no message selected — point at one with j/k, then press y".to_string());
            self.dirty = true;
            return Effect::None;
        };
        let sender = message.sender.clone();
        let body = message.body.clone();
        if body.is_empty() {
            self.complain("nothing to copy on this row".to_string());
            return Effect::None;
        }
        // Name what was copied. The row under the cursor is what `y` takes, but
        // in the composer the cursor cannot be moved and the highlight is quiet,
        // so the status line is the only place the target is spelled out.
        self.say(format!("copied {sender}: {}", yank_snippet(&body)));
        Effect::CopyText(body)
    }

    /// Puts `text` into the composer at the cursor, opening it.
    ///
    /// The destination of `p` and of a bracketed-paste event. Newlines are
    /// kept: the composer is multi-line, and a pasted address list or code
    /// block should arrive shaped the way it was copied. The whole insertion is
    /// one undo step, not one per character, and the composer is focused so the
    /// paste is visible.
    pub fn insert_pasted(&mut self, text: &str) -> Effect {
        if text.is_empty() {
            self.complain("the clipboard is empty".to_string());
            return Effect::None;
        }
        self.note_composer_edit();
        let cursor = self.composer_cursor.min(self.composer.len());
        self.composer.insert_str(cursor, text);
        self.composer_cursor = cursor + text.len();
        let count = text.chars().count();
        self.say(format!(
            "pasted {count} character{}",
            if count == 1 { "" } else { "s" }
        ));
        self.enter_composer()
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

        if self.composer.trim().is_empty() {
            return Effect::None;
        }
        let body = std::mem::take(&mut self.composer);
        self.composer_cursor = 0;
        // Undo takes back typing, never a message: once the draft is on its way
        // to the daemon the stack has nothing left to restore it from.
        self.composer_undo.clear();

        // Back to Normal and out of the composer pane on a real send, matching
        // `Action::Esc` so the UI never sits in a hybrid `(Composer, Normal)`
        // state.
        self.mode = Mode::Normal;
        self.pane = Pane::Rooms;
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

    fn toggle_selected_space(&mut self) {
        let Some(room) = self.selected().cloned() else {
            return;
        };
        if !room.is_space {
            self.complain(format!("{} is not a space", room.name));
            self.dirty = true;
            return;
        }
        if !self.collapsed_spaces.remove(&room.room_id) {
            self.collapsed_spaces.insert(room.room_id);
        }
        let room_count = self.room_count();
        self.selected_room = self.selected_room.min(room_count.saturating_sub(1));
        self.dirty = true;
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
/// Scores `needle` as a subsequence of `hay`, or `None` when it is not one.
///
/// A subsequence keeps `rk` matching "reply in thread" and "mark read", which a
/// plain substring would miss; the bonuses steer the better match to the top:
/// a run of adjacent characters beats the same characters scattered, and an
/// early start beats a late one. Higher is better.
fn fuzzy_score(hay: &str, needle: &str) -> Option<u32> {
    let hay_chars: Vec<(usize, char)> = hay.char_indices().collect();
    let mut score = 0u32;
    let mut previous: Option<usize> = None;
    let mut first_match: Option<usize> = None;
    let mut search_from = 0usize;
    for wanted in needle.chars() {
        if wanted == ' ' {
            continue;
        }
        let found = search_from
            + hay_chars[search_from..]
                .iter()
                .position(|(_, character)| *character == wanted)?;
        let (index, _) = hay_chars[found];
        first_match.get_or_insert(index);
        score += 1;
        if let Some(prev) = previous {
            let (prev_index, prev_char) = hay_chars[prev];
            // Adjacent characters read as a real word rather than a coincidence.
            if prev_index + prev_char.len_utf8() == index {
                score += 6;
            }
        }
        previous = Some(found);
        search_from = found + 1;
    }
    // Reward a match that begins near the front of the haystack.
    let start_penalty = first_match.unwrap_or(0).min(24) as u32;
    Some(score.saturating_add(16).saturating_sub(start_penalty / 3))
}

/// A one-line taste of a copied message, for the status bar.
///
/// Whitespace is flattened -- a multi-line body would otherwise smear across
/// the bottom line -- and the text is cut on a character boundary with an
/// ellipsis, so the reader can tell which message `y` took without the row
/// being on screen.
fn yank_snippet(body: &str) -> String {
    const MAX: usize = 40;
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub(crate) fn command_args(line: &str) -> String {
    line.trim_start()
        .split_once(char::is_whitespace)
        .map(|(_, rest)| rest.trim().to_string())
        .unwrap_or_default()
}

/// Parses an on/off argument for the runtime toggles. Anything else is `None`,
/// so a mistyped value is reported rather than silently treated as "on".
fn parse_on_off(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => Some(true),
        "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

impl App {
    pub(crate) fn mode_label(&self) -> &'static str {
        match self.mode {
            Mode::Normal => "normal",
            Mode::Insert => "insert",
            Mode::Command => "command",
            Mode::Search => "search",
            Mode::Login => "login",
            Mode::Create => "create",
        }
    }
}
