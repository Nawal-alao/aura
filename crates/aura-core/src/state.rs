//! State shared between the daemon, the TUI, and the bar widget.
//!
//! This module is the contract that lets three processes agree on one view of
//! the world without any of them owning another's data:
//!
//! * the **daemon** writes [`Status`] (the bar polls `status.json`)
//! * the **TUI** reads [`Snapshot`] over the socket and reports focus back
//! * both sides speak [`Command`] / [`Event`]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Per-room counters the bar badge needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomCounts {
    /// Events since the user's last read receipt.
    pub unread: u64,
    /// Subset of `unread` that mention the user directly.
    pub mentions: u64,
    /// Messages the user sent and has not seen acked. Purely informational.
    pub pending_echo: u64,
}

impl RoomCounts {
    pub fn is_quiet(&self) -> bool {
        self.unread == 0 && self.mentions == 0 && self.pending_echo == 0
    }
}

/// Room ordering and display state, published so the bar can render a summary
/// without holding a Matrix session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room_id: String,
    /// Display name, or a readable placeholder when the room has no name.
    pub name: String,
    /// `direct` for 1:1, `group` for rooms, `lowpriority` for anything muted.
    pub kind: RoomKind,
    #[serde(default)]
    pub counts: RoomCounts,
    /// Unix seconds of the most recent activity.
    pub last_activity: u64,
    #[serde(default)]
    pub notification_count: u64,
    /// Text for the bar tooltip, pre-truncated so the widget stays cheap.
    #[serde(default)]
    pub preview: String,
    /// The room's `m.room.topic`, empty when it has none. Pre-truncated by the
    /// daemon: the info pane wraps what it is given and the bar never reads it.
    #[serde(default)]
    pub topic: String,
    /// Joined member count, as the info pane reports it.
    #[serde(default)]
    pub members: u64,
    /// Whether the room is encrypted, so the pane can say so without a crypto
    /// lookup the TUI cannot perform.
    #[serde(default)]
    pub encrypted: bool,
    /// Who may join, as a short label (`public`, `invite`, `knock`, ...) the
    /// daemon resolves once. Empty when the room publishes no join rule.
    #[serde(default)]
    pub join_rule: String,
    /// Whether the room is an `m.space` container rather than a place where
    /// people talk.
    ///
    /// Deliberately a field and not a [`RoomKind`]: the kind answers "how much
    /// should this room interrupt me", and a space answers it with the same
    /// rules as any other room. What differs is what the sidebar draws.
    #[serde(default)]
    pub is_space: bool,
    /// True for a parent space declared by a room the reader has joined, but
    /// which the reader has not joined themselves.
    ///
    /// Such a row is metadata-only: it can be folded and browsed, but must
    /// never be treated like an open conversation.
    #[serde(default)]
    pub unjoined: bool,
    /// The spaces this room is listed under, best candidate first.
    ///
    /// Published rather than derived in the TUI because only the daemon can
    /// see both edge directions: the room's own verified `m.space.parent`
    /// events come first, then the fallback filled from the spaces'
    /// `m.space.child` lists (see `rooms::apply_child_edges`). Only parents
    /// that survived the room cap are listed, so the info pane agrees with the
    /// sidebar tree rather than naming a space that was never drawn.
    #[serde(default)]
    pub spaces: Vec<String>,
    /// Nesting level in the sidebar tree: `0` is top level, `1` sits directly
    /// under a space, and so on.
    ///
    /// The daemon publishes the resolved number -- it is the one that knows
    /// which parents survived the room cap -- and the TUI only draws what it
    /// says, so the tree has exactly one implementation. `#[serde(default)]`
    /// keeps a status written by an older daemon reading as a flat list
    /// instead of failing to parse.
    #[serde(default)]
    pub depth: u8,
    /// Whether this row is the last of its siblings.
    ///
    /// A tree drawn without it has to indent every child the same way, which
    /// reads as a list of bullets rather than as branches. The last branch
    /// ends with `╰─` where the others carry `├─`.
    #[serde(default)]
    pub is_last: bool,
    /// Which ancestor levels still have rooms after this one, deepest first.
    ///
    /// Bit 0 is the parent, bit 1 the grandparent, and so on. A set bit keeps
    /// the vertical rail going through that level (`│`), which is what stops a
    /// nested row from detaching from its branch as soon as an uncle appears
    /// below it.
    #[serde(default)]
    pub continuing_rails: u8,
    /// Whether the sidebar starts a new labelled section here.
    ///
    /// True for the first root space and first root room. Each group has one
    /// heading, and deciding the grouping here keeps the tree's single
    /// implementation in the daemon.
    #[serde(default)]
    pub opens_block: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomKind {
    /// A 1:1 conversation, which is what a room with two members most often
    /// is. Also the default: a row whose kind nobody has worked out yet is
    /// read as a conversation rather than as a muted one.
    #[default]
    Direct,
    Group,
    LowPriority,
}

/// Who may find and join a room, as the create dialog offers it.
///
/// Reduced to the two shapes a reader can ask for directly. The homeserver's
/// other join rules (`knock`, `restricted`) are outcomes of a room's own
/// configuration and membership, not something `createRoom` is given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoomVisibility {
    /// `visibility: private` -- invited people only, and the room is not in the
    /// public directory.
    #[default]
    Private,
    /// `visibility: public` -- listed in the directory, joinable by anyone who
    /// finds it. Also the only shape an alias is legal for.
    Public,
}

/// A room creation, as the create dialog collects it.
///
/// A record rather than seven inline fields on [`Command::CreateRoom`] for the
/// same reason [`FocusUpdate`] is one: the request is built in one layer and
/// validated in another, and a named type can cross that line without a call
/// site having to grow.
///
/// Not trusted to be well-formed: an empty name, an unparseable invitee, or an
/// alias on a private room is refused by the daemon rather than sent, because a
/// half-created room the reader cannot see is worse than a rejection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRoom {
    /// Display name for `m.room.name`. Required: an unnamed room is a raw id in
    /// the sidebar, which is exactly what the dialog exists to avoid.
    pub name: String,
    /// Create an `m.space` container rather than a conversation room.
    #[serde(default, skip_serializing_if = "is_false")]
    pub space: bool,
    /// Invite-only, or listed in the directory.
    #[serde(default)]
    pub visibility: RoomVisibility,
    /// Localpart for `room_alias_name`. Only legal on a public room: the
    /// daemon refuses it anywhere else rather than creating a room whose alias
    /// silently never resolves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    /// `m.room.topic`, when the reader wrote one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Space to file the new room under. Written as an `m.space.child` on the
    /// parent plus a matching `m.space.parent` on the child, so the nesting
    /// survives a client that only reads one of the two directions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// People to invite, as user ids.
    ///
    /// Malformed ones are refused whole rather than dropped: inviting three of
    /// four people silently is a surprise the reader cannot undo from the
    /// dialog.
    #[serde(default)]
    pub invitees: Vec<String>,
}

/// One room in a space's hierarchy, as the browser draws it.
///
/// A flat record with a [`SpaceRoom::parent`] link rather than a nested tree:
/// the browser draws an indented list, and a flat list with a resolved depth is
/// both what it draws and what survives a room whose parent the reader is not
/// allowed to see (the parent field drops, and the room reads as a root).
///
/// Deliberately not a [`RoomSummary`]: this describes a room the reader may have
/// no membership in at all, so it has no unread counts, kind or preview -- only
/// what the hierarchy endpoint and the local store can say before joining.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceRoom {
    pub room_id: String,
    /// Display name, the alias, or the id when the room has no name at all.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub num_joined_members: u64,
    /// The room this one hangs under, when the hierarchy named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Nesting level: the space itself at `0`. Resolved by the daemon so the
    /// tree has exactly one implementation, as with [`RoomSummary::depth`].
    #[serde(default)]
    pub depth: u8,
    /// Whether the reader is already in the room.
    #[serde(default)]
    pub joined: bool,
    /// Whether the room is itself a space, so the row draws as a container.
    #[serde(default)]
    pub is_space: bool,
    /// The join rule verbatim (`public`, `restricted`, `knock`, …), for the row
    /// to say how reachable the room is.
    #[serde(default)]
    pub join_rule: String,
    /// Whether the room may be read without joining, which is the one thing
    /// that decides if the preview can show messages later.
    #[serde(default)]
    pub world_readable: bool,
}

/// What the daemon can say about a room the reader has not joined.
///
/// A preview is asked for from the space browser, where the reader is already
/// looking at rooms they are not in and wants to know whether one is worth
/// joining. It is metadata only: the homeserver will describe a room to someone
/// who has not joined it, but it will not hand over its history unless the
/// reader is in it (see [`RoomPreview::world_readable`] for the one exception a
/// server may honour, which this build does not fetch).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomPreview {
    pub room_id: String,
    /// Display name, the alias, or the id when the room has no name at all.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub num_joined_members: u64,
    /// The join rule verbatim, as the browser prints it.
    #[serde(default)]
    pub join_rule: String,
    /// Whether the room is itself a space, so the preview can say so.
    #[serde(default)]
    pub is_space: bool,
    /// Whether the room's history is world-readable. The preview only reports
    /// it: reading it still takes a join, so the panel says as much rather than
    /// promising messages it cannot fetch.
    #[serde(default)]
    pub world_readable: bool,
}

/// The fine-grained step of the first synchronization, as the daemon
/// reports it.
///
/// The coarse [`Phase`] answers "is the loop running"; this answers
/// "what is it doing right now", which is what a first-sync screen
/// shows. Every variant is a moment the daemon actually reaches in its
/// own startup -- nothing here is a guess about how long a step takes
/// or whether it happened.
///
/// The order is the order the daemon reaches them in, so a reader
/// watching a fresh login sees them line up: the connection is opened,
/// the encryption machinery is prepared, the account's keys are
/// loaded, and only then do the rooms come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncStep {
    /// The client is being built and the connection opened.
    #[default]
    Connecting,
    /// The Olm machine is being initialized (the account's own device
    /// keys and the crypto store).
    PreparingEncryption,
    /// The account's cross-signing keys are being loaded or set up.
    LoadingKeys,
    /// The first `/sync` is in flight, bringing the room list back.
    FetchingRooms,
    /// The first sync has landed; the loop is flowing.
    Done,
}

impl SyncStep {
    /// The one-line label the first-sync screen shows.
    ///
    /// Deliberately a method rather than a `Display` impl: the wording
    /// is a UI concern and belongs beside the screen that draws it, not
    /// in the protocol every consumer (including `aura status`) sees.
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "connecting…",
            Self::PreparingEncryption => "preparing encryption…",
            Self::LoadingKeys => "loading keys…",
            Self::FetchingRooms => "fetching rooms…",
            Self::Done => "synced",
        }
    }

    /// True when the step is the default/connecting state.
    ///
    /// Used for `skip_serializing_if` so the field is omitted when it
    /// carries no additional information beyond `Phase::Connecting`.
    fn is_connecting(&self) -> bool {
        matches!(self, Self::Connecting)
    }
}

/// Where the daemon is, told by the daemon itself.
///
/// The TUI used to guess: a blank room list with "connecting…" was ambiguous
/// between "the socket is coming up" and "the account is mid-first-sync and will
/// take a while". The phase is the daemon's own word, so the header, the bar
/// widget, `aura doctor` and `aura status` all describe the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// The daemon is starting: no session restored, no sync attempted yet.
    #[default]
    Connecting,
    /// The session is restored and the first full sync is still in flight.
    Syncing,
    /// A sync loop is flowing; the daemon has received at least one response.
    Live,
    /// The last sync stopped; `warnings` carries the reason it stopped.
    Error,
}

/// The daemon's published state. Written to `status.json` and polled by the bar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Bumped on every write so a reader can detect a truncated or stale file.
    #[serde(default)]
    pub revision: u64,
    /// Whether a session is logged in at all.
    #[serde(default)]
    pub connected: bool,
    /// The logged-in Matrix ID, `@user:server`, when the daemon knows it.
    #[serde(default)]
    pub user_id: String,
    /// What the sync loop is doing right now.
    #[serde(default)]
    pub phase: Phase,
    /// The fine-grained step of the first sync, when one is in flight.
    ///
    /// Only meaningful while `phase` is `Syncing` or `Connecting`; otherwise
    /// the default `Connecting` is used. A reader that does not understand
    /// this field (an older build) safely falls back to the coarse `Phase`.
    #[serde(default, skip_serializing_if = "SyncStep::is_connecting")]
    pub step: SyncStep,
    /// Whether the local store already had rooms when the daemon started.
    ///
    /// A reload with a populated sqlite store is a "launch with cache" and
    /// should show the cached rooms immediately; an empty store is a
    /// first sync without cache and deserves the dedicated welcome screen.
    #[serde(default)]
    pub cached: bool,
    /// True while a TUI is attached and focused, which suppresses toasts.
    #[serde(default)]
    pub client_attached: bool,
    /// Unix seconds; 0 when unknown.
    #[serde(default)]
    pub last_sync: u64,
    /// Sum over every room.
    #[serde(default)]
    pub totals: RoomCounts,
    /// Most active rooms first, capped by the daemon.
    #[serde(default)]
    pub rooms: Vec<RoomSummary>,
    /// Non-fatal problems worth showing in `aura doctor`.
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl Status {
    /// Rebuilds totals from `rooms`. Called after every sync so the badge can
    /// never disagree with the room list.
    pub fn recompute_totals(&mut self) {
        self.totals = self
            .rooms
            .iter()
            .fold(RoomCounts::default(), |mut acc, room| {
                acc.unread += room.counts.unread;
                acc.mentions += room.counts.mentions;
                acc.pending_echo += room.counts.pending_echo;
                acc
            });
    }

    /// What the bar badge shows: mentions outrank plain unreads.
    pub fn badge_count(&self) -> u64 {
        self.totals.mentions.max(self.totals.unread)
    }
}

/// Everything the TUI renders. Served over the socket on request.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// Defaulted so a snapshot with a missing or partial `status` still parses.
    /// The bar widget and the TUI both read this over a socket they did not
    /// write, and a bare `{"event":"snapshot"}` is exactly what a bare resync
    /// produces -- failing to parse would leave the client showing nothing.
    #[serde(default)]
    pub status: Status,
    /// Room the user last had open, so a reconnecting TUI can restore it.
    #[serde(default)]
    pub active_room: Option<String>,
    /// Monotonic counter so the TUI can drop out-of-order updates.
    #[serde(default)]
    pub revision: u64,
}

/// Serde helper: omit a `false` flag so the common request keeps its old bytes.
fn is_false(value: &bool) -> bool {
    !*value
}

/// Commands sent to the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Command {
    /// Ask for a full snapshot.
    Snapshot,
    /// Report that a TUI is attached and which room is on screen. Used to
    /// suppress notifications for the room the user is already reading.
    Focus(FocusUpdate),
    /// Open a room, usually because the bar badge or a toast was clicked.
    Open { room_id: String },
    /// Mark a room read from the TUI.
    MarkRead { room_id: String },
    /// Send a message the user composed in the TUI.
    ///
    /// `body` is plain text: the TUI owns its own markdown pass and the daemon
    /// has no business second-guessing what should end up as `formatted_body`.
    /// Deliberately not trusted to be well-formed -- an empty body is dropped by
    /// the daemon rather than sent as an empty room message, which some servers
    /// reject and no user ever means.
    Send { room_id: String, body: String },
    /// Leave a room, and optionally forget it as well.
    ///
    /// Leaving is the membership change; forgetting is what makes the room stop
    /// existing for this account. The two are chained in one command rather than
    /// offered separately because the published room list drops left rooms on
    /// the very next publish (`rooms::summarise` filters them), so a standalone
    /// forget would have nothing left to target by the time the reader reached
    /// for it.
    Leave {
        room_id: String,
        /// Also forget the room once the leave has been accepted, so it cannot
        /// reappear from the user's rooms on the next sync.
        #[serde(default, skip_serializing_if = "is_false")]
        forget: bool,
    },
    /// Create a room, or an `m.space` container when [`CreateRoom::space`] is
    /// set.
    ///
    /// One command for both because everything else about them is the same
    /// request: a space is a room whose `m.room.create` carries
    /// `type: m.space`, and the dialog's only other difference is what it does
    /// with the result.
    CreateRoom(CreateRoom),
    /// Invite someone to a room the reader is in.
    ///
    /// The daemon validates the user id rather than trusting the dialog, for
    /// the same reason [`Command::Join`] does.
    Invite { room_id: String, user_id: String },
    /// Join a room by its alias or id.
    ///
    /// `room_or_alias` is what the reader typed: `#general:example.com`,
    /// `!id:example.com`, or a bare alias whose server is `homeserver`. The
    /// daemon resolves it through `via`, the servers to ask when the address is
    /// an alias -- an alias is only meaningful to the server that owns it, and
    /// a join that guesses gets `M_NOT_FOUND` and nothing to show for it.
    ///
    /// Not trusted to be well-formed: a malformed address is reported rather
    /// than sent, because a room the user cannot join is a room they should be
    /// told about, not one that silently does nothing.
    Join {
        room_or_alias: String,
        #[serde(default)]
        via: Vec<String>,
    },
    /// Stop waiting on a join that is still in flight.
    ///
    /// The homeserver call cannot be aborted once it is on the wire, so this
    /// only tells the daemon not to act on the result: a join the reader called
    /// off must not drag them into the room when it lands. The room is still
    /// joined -- Matrix has no "un-join this request" -- and appears on the next
    /// sync; the reader is simply not taken there.
    CancelJoin { room_or_alias: String },
    /// Trigger a login / re-authentication flow.
    Relogin,
    /// Forget the saved session and stop syncing.
    Logout,
    /// Log in with provided credentials.
    Login {
        user: String,
        password: String,
        /// Another homeserver than the configured one, for `aura login
        /// --homeserver`; `None` keeps the daemon's configuration.
        #[serde(default)]
        homeserver: Option<String>,
    },
    /// Ask the daemon to restart the sync loop.
    Resync,
    /// Load recent history for a room the TUI just opened.
    ///
    /// Sent on room switch rather than once at startup: the daemon cannot know
    /// which room the user will read first, and backfilling every room of a
    /// hundred-room account on attach is a lot of traffic nobody asked for.
    History {
        room_id: String,
        /// Whether this continues an earlier load instead of starting one.
        ///
        /// The initial request loads the newest page; an older request pages
        /// further back from where the last answer stopped. The daemon keeps the
        /// pagination token per room, so the TUI only has to say which it wants.
        #[serde(default, skip_serializing_if = "is_false")]
        older: bool,
    },
    /// Load the hierarchy of a space the reader asked to browse.
    ///
    /// Answered with [`Event::SpaceHierarchy`] rather than folded into the
    /// snapshot: a space's children are a network call of their own, often
    /// hundreds of rooms, and none of it belongs in the status every client
    /// parses on attach.
    SpaceHierarchy { room_id: String },
    /// Describe a room the reader has not joined, for the space browser.
    ///
    /// Answered with [`Event::RoomPreview`]: a room's name, topic, size and
    /// join rule are a network call of their own, and asking the server about
    /// one room is not the same traffic as walking a whole space.
    RoomPreview { room_id: String },
    /// Annotate a message with an emoji.
    ///
    /// `key` is what the reader sees and what gets grouped in the row, so it is
    /// validated by the daemon rather than trusted: an empty or absurdly long
    /// one is refused before it reaches the homeserver.
    React {
        room_id: String,
        /// The message being annotated, not the room's latest event.
        target_event_id: String,
        key: String,
    },
    /// Remove one event the user sent, which is how a reaction is taken back.
    ///
    /// Redaction is irreversible and the server will refuse to redact someone
    /// else's event, so the command names one event rather than a room: a
    /// broad "undo" would be both wrong and unimplementable.
    Redact { room_id: String, event_id: String },
    /// Replace the body of one of the user's own messages.
    ///
    /// An edit is not a new send: the wire form is a replacement event whose
    /// target, not its text, is what other clients use to rewrite the row.
    /// Authoring is checked in the daemon because only the session knows who
    /// the sender really is.
    Edit {
        room_id: String,
        event_id: String,
        new_body: String,
    },
    /// Answer a message below it.
    ///
    /// A reply in Matrix is a normal message quoting its target; the daemon
    /// builds the fallback from the target it fetches, so the TUI only has to
    /// pass the message it is answering and what the user typed.
    ///
    /// `thread` asks for the answer to be forced into a thread rooted at the
    /// target (starting one if the target is not already in a thread). Without
    /// it a reply keeps whatever thread relation the target already has, which
    /// is the least surprising shape for a flat chat client. Defaulting to
    /// `false` keeps an old TUI's plain reply working over the wire.
    Reply {
        room_id: String,
        target_event_id: String,
        body: String,
        #[serde(default)]
        thread: bool,
    },
    /// Open an image or file attachment with the system viewer.
    ///
    /// The TUI cannot fetch media on its own -- the access token lives in the
    /// daemon -- so it names the content and the daemon downloads it (decrypting
    /// when the media is encrypted) and hands it to the configured opener.
    ///
    /// `force` skips the confirmation step for a file the daemon considers
    /// risky to open blind (HTML, SVG, an executable, a `.desktop` shortcut). A
    /// first request with `force = false` comes back as
    /// [`Event::MediaNeedsConfirmation`] instead of opening; the client asks the
    /// reader and, if they agree, repeats the command with `force = true`.
    OpenMedia {
        mxc_uri: String,
        #[serde(default)]
        file_name: Option<String>,
        #[serde(default)]
        force: bool,
    },
    /// Ask the daemon for an attachment's bytes on disk, for inline display.
    ///
    /// The same download as [`Command::OpenMedia`] minus the launch: the answer
    /// is the path of the downloaded, decrypted file, which the TUI decodes and
    /// paints. A path rather than the bytes because media routinely exceeds the
    /// IPC line limit, and because both processes share one machine -- the socket
    /// is a Unix socket, so the path is meaningful to the receiver.
    FetchMedia {
        mxc_uri: String,
        #[serde(default)]
        file_name: Option<String>,
    },
    /// Start device verification with another user.
    StartVerification { user_id: String },
    /// Accept an incoming verification request.
    AcceptVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Cancel an ongoing verification.
    CancelVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Confirm the SAS emoji match during verification.
    ConfirmVerification {
        user_id: String,
        transaction_id: String,
    },
    /// Ask the daemon where key backup and recovery stand.
    RecoveryStatus,
    /// Create a recovery key, and the server-side key backup if there is none.
    ///
    /// `passphrase` is optional: without it the only way back in is the recovery
    /// key itself (a long, random string the user has to keep). With it, the
    /// same secrets can be unlocked by something the user chooses, which is
    /// easier to remember and easier to lose.
    RecoveryEnable {
        #[serde(default)]
        passphrase: Option<String>,
    },
    /// Unlock the account's secrets with a recovery key or passphrase.
    ///
    /// The daemon never stores the key: it is used for this one call and
    /// dropped, so a stolen store is not a stolen recovery key.
    RecoveryRecover { key: String },
    /// Finish setting up cross-signing, if the homeserver wants proof it is us.
    ///
    /// A homeserver that has kept cross-signing keys on record refuses to
    /// replace them until the user proves their identity (UIA). The daemon
    /// tries without a password first; when the server demands proof, the
    /// password given here (if any) completes the exchange. Like the recovery
    /// key, the password is used for this one call and dropped, never written
    /// to the store or the log.
    BootstrapCrossSigning {
        #[serde(default)]
        password: Option<String>,
    },
    /// Regenerate the cross-signing identity.
    ///
    /// A broken or phantom identity (keys the homeserver no longer holds, or a
    /// local store that thinks it is set up when the server does not) cannot be
    /// fixed by [`Command::BootstrapCrossSigning`], which no-ops once the store
    /// believes the identity is complete. This makes a fresh identity: it deletes
    /// the server-side key backup, uploads new cross-signing keys -- answering
    /// the homeserver's interactive-auth demand with `password` -- and stores
    /// them under the account's existing recovery key. Fallout: other sessions
    /// of this account need to be verified again.
    ResetIdentity { password: String },
}

/// The quoted half of a reply, carried on the row that answers it.
///
/// A reply names its target with `m.in_reply_to`; clients without reply
/// support instead prefix the body with a `> <@author> quote` fallback. The
/// daemon keeps both halves: `in_reply_to` lets the TUI resolve the quote
/// against rows it already holds (which is the only way a reply sent by this
/// client has a quote at all, since modern `make_reply_to` adds no fallback),
/// and `author`/`body` cover a target that never arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyQuote {
    /// The event being answered.
    pub in_reply_to: String,
    /// Sender of the quoted message, parsed out of the fallback when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// First line of the quoted message, same provenance as `author`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// One row of a timeline, as carried inside [`Event::History`].
///
/// A struct rather than inline fields because a batch needs a type to hold, and
/// reusing [`Event::Message`]'s shape means the TUI has exactly one code path for
/// "a row arrived", whether it came from `/sync` or from backfill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineMessage {
    pub event_id: String,
    pub sender: String,
    /// Rendered plain text; the TUI applies its own markdown pass.
    pub body: String,
    /// False when E2EE decryption failed. Clients render a placeholder rather
    /// than the ciphertext.
    #[serde(default)]
    pub decrypted: bool,
    pub timestamp: u64,
    #[serde(default)]
    pub is_own: bool,
    /// Present when this row answers an earlier message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ReplyQuote>,
    /// Content URI of an image/file attachment, when this row is one. Carried
    /// through backfill as well as live events so an image scrolled into view
    /// stays openable rather than losing its media on the way to the TUI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mxc_uri: Option<String>,
    /// Suggested file name for the attachment, used as the label and the
    /// downloaded file's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Thread root of this row, when it belongs to a thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root: Option<String>,
}

/// The TUI's focus report. `visible` is false when the TUI is backgrounded,
/// which is what makes toasts appear again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusUpdate {
    pub room_id: Option<String>,
    /// False when the TUI is not the frontmost window.
    pub visible: bool,
}

/// Events pushed from the daemon to attached clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
    /// A new timeline message arrived.
    Message {
        room_id: String,
        event_id: String,
        sender: String,
        /// Rendered plain text; the TUI applies its own markdown pass.
        body: String,
        /// False when E2EE decryption failed. Clients should render a
        /// placeholder rather than the ciphertext.
        #[serde(default)]
        decrypted: bool,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
        /// Optional Matrix content URI for images/files (mxc://...)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mxc_uri: Option<String>,
        /// Optional image width in pixels
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_width: Option<u32>,
        /// Optional image height in pixels
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_height: Option<u32>,
        /// Optional file size in bytes
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_size: Option<u64>,
        /// Optional file name
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_name: Option<String>,
        /// Optional thread root event ID (for messages in a thread)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_root: Option<String>,
        /// Present when this row answers an earlier message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<ReplyQuote>,
    },
    /// An existing message was rewritten by its author.
    ///
    /// Separate from [`Event::Message`] because it is not new activity: it must
    /// replace a row that is already on screen rather than add one. Sending it
    /// as a message would show the same author saying the same thing twice,
    /// which is what the code did while `is_edit` was computed in the daemon and
    /// then dropped before it reached the wire.
    Edit {
        room_id: String,
        /// The message being rewritten, not the edit event itself.
        target_event_id: String,
        /// The edit event's own id, so a resync redelivering it is a no-op.
        event_id: String,
        sender: String,
        /// The replacement text, already unwrapped from the edit marker.
        body: String,
        #[serde(default)]
        decrypted: bool,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
    },
    /// Counters changed.
    Status(Box<Status>),
    /// The daemon was asked to open a room, usually because the bar widget was
    /// clicked. Broadcast rather than answered so every attached TUI lands on the
    /// same room: two clients disagreeing about which room is open is worse than
    /// a redundant room switch.
    OpenRoom { room_id: String },
    /// A join the reader asked for is now on its way to the homeserver.
    ///
    /// Broadcast rather than answered, so every attached client shows the same
    /// spinner instead of one screen looking frozen. Carries the alias the
    /// reader typed, which is the only name the row has until the room resolves
    /// to an id.
    Joining { room_or_alias: String },
    /// A join finished, naming the room it actually reached.
    ///
    /// The id, not only the alias: an alias resolves to a room the reader never
    /// typed, and following them into it is what the join was for.
    Joined {
        room_or_alias: String,
        room_id: String,
    },
    /// A join failed, with a line fit to show the reader.
    JoinFailed {
        room_or_alias: String,
        reason: String,
    },
    /// A room the reader asked for now exists.
    ///
    /// Broadcast rather than answered, for the same reason [`Event::Joined`]
    /// is: every attached TUI should offer the new room, not just the one whose
    /// dialog happened to be open.
    Created {
        room_id: String,
        /// The name the reader typed, not the server's copy. The sync that
        /// would carry the real one has not landed yet, and the typed name is
        /// the only string they recognise.
        name: String,
        /// True when an `m.space` was created, so a client can skip opening a
        /// timeline that will never have anything in it.
        #[serde(default, skip_serializing_if = "is_false")]
        is_space: bool,
    },
    /// A create was refused, with a line fit to show the reader.
    CreateFailed { name: String, reason: String },
    /// Sent to a client the moment it attaches, and in reply to
    /// [`Command::Snapshot`]. Carries the full state rather than a delta so a
    /// client never has to reconstruct it from the events it happened to miss.
    Snapshot(Box<Snapshot>),
    /// The sync loop stopped, and why.
    SyncError { message: String },
    /// A room key request needs a decision from the user.
    KeyRequest {
        #[serde(default)]
        requester: String,
        #[serde(default)]
        room_id: Option<String>,
    },
    /// Cross-signing verification is required.
    VerificationNeeded {
        user_id: String,
        /// The flow id the request carried, so the acceptor can name it back.
        #[serde(default)]
        transaction_id: String,
    },
    /// Nothing further to send; the client should ask for a snapshot.
    Heartbeat,
    /// Someone annotated an existing message.
    ///
    /// Not a timeline row: a reaction has no body and no place in the
    /// conversation's order, only on the message it points at. Clients fold it
    /// into the row whose `event_id` matches `target_event_id`, which is why the
    /// target travels with it -- a client that attached after the annotation was
    /// sent has no row yet, and keeps the reaction queued until the backfill
    /// brings one rather than inventing a row of its own.
    Reaction {
        room_id: String,
        /// The reaction event itself, so the same annotation arriving twice
        /// (a resync after a restart) does not become two thumbs.
        event_id: String,
        /// The message being annotated.
        target_event_id: String,
        sender: String,
        /// The emoji or short text, exactly as sent.
        key: String,
        timestamp: u64,
        #[serde(default)]
        is_own: bool,
    },
    /// A verification flow has started with another device.
    VerificationStarted {
        transaction_id: String,
        other_user_id: String,
        other_device_id: String,
    },
    /// The SAS emoji to compare with the other party.
    VerificationEmoji {
        transaction_id: String,
        emoji: Vec<String>,
    },
    /// Verification completed successfully.
    VerificationDone { transaction_id: String },
    /// Verification was cancelled or failed.
    VerificationCancelled {
        transaction_id: String,
        reason: String,
    },
    /// Recent history for one room, oldest first, in reply to
    /// [`Command::History`].
    ///
    /// A batch rather than a run of [`Event::Message`]: history is not "new
    /// activity", so it must not arrive interleaved with live messages, and a
    /// hundred one-line events would make the TUI re-sort on every arrival. One
    /// frame, one insertion, and a client that reconnects mid-reply either gets
    /// the whole room or none of it.
    History {
        room_id: String,
        messages: Vec<TimelineMessage>,
    },
    /// A history fetch failed, with a line fit to show the reader.
    ///
    /// Answered to the client that asked, like [`Event::History`]: the request
    /// was that reader's room switch, and a failure belongs to the timeline they
    /// are staring at rather than to every attached window. Without it a failed
    /// load would leave the skeleton on screen forever, because the socket only
    /// reports a command error when the session itself is gone.
    HistoryFailed { room_id: String, reason: String },
    /// Older messages for one room, oldest first, in reply to an
    /// [`Command::History`] with `older` set.
    ///
    /// Separate from [`Event::History`] because the two are handled very
    /// differently: the first answer replaces a skeleton and moves the cursor to
    /// the newest row, while a page is prepended to what is already on screen and
    /// must leave the reader's place untouched. `more` says whether another
    /// request from the top of this page would find anything older.
    HistoryPage {
        room_id: String,
        messages: Vec<TimelineMessage>,
        more: bool,
    },
    /// An older page could not be fetched. Unlike an empty page with
    /// `more: false`, this leaves the daemon's pagination token valid so the
    /// reader can retry.
    HistoryPageFailed { room_id: String, reason: String },
    /// The rooms of a space, answering [`Command::SpaceHierarchy`].
    ///
    /// Sent to every attached client rather than only the one that asked, for
    /// the same reason a join is broadcast: two windows pointed at the same
    /// space should show the same tree, and the one that did not ask would
    /// otherwise keep a stale spinner. `room_id` names the space so a client
    /// browsing a different one can ignore a reply it no longer wants.
    SpaceHierarchy {
        room_id: String,
        rooms: Vec<SpaceRoom>,
    },
    /// A hierarchy fetch failed, with a line fit to show the reader.
    SpaceHierarchyFailed { room_id: String, reason: String },
    /// A room preview, answering [`Command::RoomPreview`].
    ///
    /// Broadcast rather than answered so every window pointed at the same space
    /// shows the same panel; `room_id` names the room so a client that moved on
    /// can drop a preview it no longer wants.
    RoomPreview {
        room_id: String,
        preview: RoomPreview,
    },
    /// A preview fetch failed, with a line fit to show the reader.
    RoomPreviewFailed { room_id: String, reason: String },
    /// An attachment asked for with [`Command::FetchMedia`] is on disk.
    ///
    /// The path is on the same machine as the client -- the socket is a Unix
    /// socket -- so the bytes are handed over as a path rather than inlined,
    /// keeping a large video out of the IPC line limit and out of memory the
    /// client does not need.
    MediaReady { mxc_uri: String, path: String },
    /// A media fetch failed and will not be retried automatically.
    ///
    /// Sent rather than left to time out so the TUI can stop showing a spinner
    /// for an attachment that is never going to arrive.
    MediaFailed { mxc_uri: String, reason: String },
    /// An attachment is downloaded but was not opened because its type asks for
    /// confirmation first.
    ///
    /// The daemon refuses to hand HTML, SVG, executables and `.desktop`
    /// shortcuts to the opener without the reader's word, because the opener
    /// resolves the file through the desktop's MIME database and can end up
    /// running it. The client shows a confirmation and, if accepted, repeats
    /// [`Command::OpenMedia`] with `force = true`.
    MediaNeedsConfirmation {
        mxc_uri: String,
        /// The downloaded file, already on disk, so a confirmed open does not
        /// fetch it a second time.
        path: String,
        #[serde(default)]
        file_name: Option<String>,
    },
    /// Where key backup and recovery stand, answering [`Command::RecoveryStatus`].
    RecoveryStatus {
        /// Secret storage is set up and this client holds the secrets it needs
        /// to decrypt its own history.
        enabled: bool,
        /// The homeserver holds a key backup this client can see.
        backup_on_server: bool,
    },
    /// A freshly created recovery key, from [`Command::RecoveryEnable`].
    ///
    /// Carried to the client that asked, and shown once: the key is the only
    /// way back into the account's history on a new device, so the user is the
    /// only safe place to keep it. Neither side writes it to disk or the log.
    RecoveryKey { key: String },
    /// A recovery action finished, with a line fit to show the user.
    RecoveryDone { message: String },
    /// A recovery action failed, with the reason.
    RecoveryFailed { reason: String },
    /// Cross-signing is set up (or already was), from
    /// [`Command::BootstrapCrossSigning`].
    CrossSigningDone { message: String },
    /// Cross-signing could not be set up, with the reason.
    CrossSigningFailed { reason: String },
}

/// Key used to suppress self-notifications without leaking ids into the log.
pub type RoomKey = String;

/// Counts grouped by room, as the daemon tracks them.
pub type CountsByRoom = BTreeMap<RoomKey, RoomCounts>;

#[cfg(test)]
mod tests {
    use super::{Event, RoomCounts, RoomKind, RoomSummary, Snapshot, Status};

    fn room(id: &str, unread: u64, mentions: u64) -> RoomSummary {
        RoomSummary {
            room_id: id.to_string(),
            name: id.to_string(),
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

    #[test]
    fn totals_sum_across_rooms() {
        let mut status = Status {
            connected: true,
            rooms: vec![room("!a", 3, 1), room("!b", 4, 0)],
            ..Status::default()
        };
        status.recompute_totals();
        assert_eq!(status.totals.unread, 7);
        assert_eq!(status.totals.mentions, 1);
    }

    #[test]
    fn badge_prefers_mentions() {
        let mut status = Status {
            rooms: vec![room("!a", 2, 5)],
            ..Status::default()
        };
        status.recompute_totals();
        // A mention is what the user must not miss, so it wins the badge even
        // though it is a subset of unreads.
        assert_eq!(status.badge_count(), 5);
    }

    #[test]
    fn quiet_when_nothing_pending() {
        assert!(RoomCounts::default().is_quiet());
        assert!(
            !RoomCounts {
                unread: 1,
                ..Default::default()
            }
            .is_quiet()
        );
    }

    #[test]
    fn status_round_trips_through_json() {
        // The bar widget parses exactly this shape, so the wire form matters.
        let mut status = Status {
            connected: true,
            client_attached: true,
            last_sync: 1_700_000_000,
            rooms: vec![room("!a:matrix.org", 2, 1)],
            warnings: vec!["keys not uploaded".to_string()],
            ..Status::default()
        };
        status.recompute_totals();

        let json = serde_json::to_string(&status).unwrap();
        let parsed: Status = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, status);
    }

    #[test]
    fn partial_status_json_still_parses() {
        // A hand-written or older status file must not break the bar widget.
        let parsed: Status = serde_json::from_str(r##"{"connected":true,"revision":3}"##).unwrap();
        assert!(parsed.connected);
        assert_eq!(parsed.revision, 3);
        assert!(parsed.rooms.is_empty());
        assert_eq!(parsed.badge_count(), 0);
    }

    #[test]
    fn a_room_written_before_spaces_existed_still_parses() {
        // The daemon grew `is_space` and `depth` after the first release: a
        // status file on disk, or a socket from a daemon that predates the
        // upgrade, has neither. The fields have defaults so that reads as
        // "a flat list of plain rooms" rather than a parse error.
        let parsed: RoomSummary = serde_json::from_str(
            r##"{"room_id":"!a:matrix.org","name":"Ana","kind":"direct","last_activity":1}"##,
        )
        .unwrap();
        assert!(!parsed.is_space);
        assert_eq!(parsed.depth, 0);
        assert_eq!(parsed.counts, RoomCounts::default());
    }

    #[test]
    fn commands_and_events_are_tagged() {
        let command = serde_json::to_string(&super::Command::MarkRead {
            room_id: "!a:matrix.org".to_string(),
        })
        .unwrap();
        assert_eq!(
            command,
            r##"{"cmd":"mark-read","room_id":"!a:matrix.org"}"##
        );

        let event: Event =
            serde_json::from_str(r##"{"event":"sync-error","message":"boom"}"##).unwrap();
        assert!(matches!(event, Event::SyncError { .. }));
    }

    /// The join's whole conversation with the TUI is three events and one
    /// command, and their tags are what the TUI matches on. Written out rather
    /// than round-tripped so a rename that would silently stop a spinner, or an
    /// error line, is caught here.
    #[test]
    fn the_join_states_are_tagged() {
        let cancel = serde_json::to_string(&super::Command::CancelJoin {
            room_or_alias: "#general:example.com".to_string(),
        })
        .unwrap();
        assert_eq!(
            cancel,
            r##"{"cmd":"cancel-join","room_or_alias":"#general:example.com"}"##
        );

        for (line, tag) in [
            (
                r##"{"event":"joining","room_or_alias":"#g:example.com"}"##,
                "joining",
            ),
            (
                r##"{"event":"joined","room_or_alias":"#g:example.com","room_id":"!r:example.com"}"##,
                "joined",
            ),
            (
                r##"{"event":"join-failed","room_or_alias":"#g:example.com","reason":"no such room"}"##,
                "join-failed",
            ),
        ] {
            let event: Event = serde_json::from_str(line).unwrap();
            let again = serde_json::to_string(&event).unwrap();
            assert_eq!(again, line, "the {tag} event round-trips unchanged");
        }
    }

    /// The space browser's one request and its two answers, tagged so a rename
    /// that would strand a spinner or drop a tree is caught here.
    #[test]
    fn the_space_hierarchy_is_tagged() {
        let ask = serde_json::to_string(&super::Command::SpaceHierarchy {
            room_id: "!s:example.com".to_string(),
        })
        .unwrap();
        assert_eq!(
            ask,
            r##"{"cmd":"space-hierarchy","room_id":"!s:example.com"}"##
        );

        let event: Event = serde_json::from_str(
            r##"{"event":"space-hierarchy","room_id":"!s:example.com","rooms":[]}"##,
        )
        .unwrap();
        assert!(matches!(event, Event::SpaceHierarchy { .. }));

        let failed: Event = serde_json::from_str(
            r##"{"event":"space-hierarchy-failed","room_id":"!s:example.com","reason":"boom"}"##,
        )
        .unwrap();
        assert!(matches!(failed, Event::SpaceHierarchyFailed { .. }));
    }

    #[test]
    fn a_space_room_round_trips_with_its_optional_fields_gone() {
        // The bar and the daemon disagree about who has a topic, an alias or a
        // parent; a room without them must still parse rather than fail the
        // whole tree.
        let parsed: super::SpaceRoom = serde_json::from_str(
            r##"{"room_id":"!r:example.com","name":"General","num_joined_members":3}"##,
        )
        .unwrap();
        assert_eq!(parsed.name, "General");
        assert_eq!(parsed.num_joined_members, 3);
        assert_eq!(parsed.topic, None);
        assert_eq!(parsed.parent, None);
        assert_eq!(parsed.depth, 0);
        assert!(!parsed.joined);
        assert!(!parsed.is_space);
    }

    /// The preview's request and its two answers, tagged so a rename that would
    /// strand the browser on a spinner is caught here.
    #[test]
    fn the_room_preview_is_tagged() {
        let ask = serde_json::to_string(&super::Command::RoomPreview {
            room_id: "!r:example.com".to_string(),
        })
        .unwrap();
        assert_eq!(
            ask,
            r##"{"cmd":"room-preview","room_id":"!r:example.com"}"##
        );

        let event: Event = serde_json::from_str(
            r##"{"event":"room-preview","room_id":"!r:example.com","preview":{"room_id":"!r:example.com","name":"General","num_joined_members":3}}"##,
        )
        .unwrap();
        match event {
            Event::RoomPreview { room_id, preview } => {
                assert_eq!(room_id, "!r:example.com");
                assert_eq!(preview.name, "General");
                assert_eq!(preview.num_joined_members, 3);
                assert_eq!(preview.topic, None);
                assert_eq!(preview.join_rule, "");
                assert!(!preview.is_space);
                assert!(!preview.world_readable);
            }
            other => panic!("expected a room preview, got {other:?}"),
        }

        let failed: Event = serde_json::from_str(
            r##"{"event":"room-preview-failed","room_id":"!r:example.com","reason":"boom"}"##,
        )
        .unwrap();
        assert!(matches!(failed, Event::RoomPreviewFailed { .. }));
    }

    #[test]
    fn a_failed_history_fetch_carries_its_reason() {
        // A history command that fails is answered rather than closing the
        // session, so the reason has to survive the wire for the timeline to show
        // it with a retry instead of a skeleton that never stops.
        let json = serde_json::to_string(&super::Event::HistoryFailed {
            room_id: "!a:matrix.org".to_string(),
            reason: "network down".to_string(),
        })
        .unwrap();
        assert!(
            json.starts_with(r#"{"event":"history-failed","room_id":"!a:matrix.org","reason":"#),
            "{json}"
        );

        let Event::HistoryFailed { room_id, reason } = serde_json::from_str(&json).unwrap() else {
            panic!("expected a history failure");
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(reason, "network down");
    }

    #[test]
    fn a_failed_older_page_is_distinct_from_an_exhausted_page() {
        let json = serde_json::to_string(&super::Event::HistoryPageFailed {
            room_id: "!a:matrix.org".to_string(),
            reason: "network down".to_string(),
        })
        .unwrap();
        assert!(
            json.starts_with(
                r#"{"event":"history-page-failed","room_id":"!a:matrix.org","reason":"#
            ),
            "{json}"
        );

        let Event::HistoryPageFailed { room_id, reason } = serde_json::from_str(&json).unwrap()
        else {
            panic!("expected an older-page failure");
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(reason, "network down");
    }

    #[test]
    fn a_composed_message_survives_the_wire() {
        // The composer is the only place a user types arbitrary text, so quotes,
        // newlines and unicode all have to survive. This is exactly what the TUI
        // writes and the daemon parses.
        let line = serde_json::to_string(&super::Command::Send {
            room_id: "!a:matrix.org".to_string(),
            body: "salut \"ça va\" ?\nligne 2 \u{1f600}".to_string(),
        })
        .unwrap();
        assert!(
            line.starts_with(r#"{"cmd":"send","room_id":"!a:matrix.org","body":"#),
            "{line}"
        );

        let parsed: super::Command = serde_json::from_str(&line).expect("round trip");
        let super::Command::Send { room_id, body } = parsed else {
            panic!("expected a send command, got {parsed:?}")
        };
        assert_eq!(room_id, "!a:matrix.org");
        assert_eq!(body, "salut \"ça va\" ?\nligne 2 \u{1f600}");
    }

    #[test]
    fn an_open_room_request_reaches_every_client() {
        // Clicking a room in the bar is broadcast, not replied to: two TUIs
        // disagreeing about which room is open is worse than a redundant switch.
        let json = serde_json::to_string(&Event::OpenRoom {
            room_id: "!a:matrix.org".to_string(),
        })
        .unwrap();
        assert_eq!(json, r##"{"event":"open-room","room_id":"!a:matrix.org"}"##);

        let Event::OpenRoom { room_id } = serde_json::from_str(&json).unwrap() else {
            panic!("expected an open-room event")
        };
        assert_eq!(room_id, "!a:matrix.org");
    }

    #[test]
    fn snapshot_carries_active_room_and_revision() {
        // A TUI that reconnects mid-session uses this to restore the room the
        // user was reading; without it, reopening the TUI loses their place.
        let json = serde_json::to_string(&Event::Snapshot(Box::new(Snapshot {
            status: Status {
                connected: true,
                ..Status::default()
            },
            active_room: Some("!a:matrix.org".to_string()),
            revision: 9,
        })))
        .unwrap();

        assert!(json.contains(r#""event":"snapshot""#), "{json}");

        let Event::Snapshot(snapshot) = serde_json::from_str(&json).unwrap() else {
            panic!("expected a snapshot event")
        };
        assert_eq!(snapshot.active_room.as_deref(), Some("!a:matrix.org"));
        assert_eq!(snapshot.revision, 9);
        assert!(snapshot.status.connected);
    }

    #[test]
    fn an_absent_active_room_is_not_an_error() {
        // A TUI attaching before any room has been opened must parse cleanly
        // rather than treat the missing field as malformed.
        let Event::Snapshot(snapshot) = serde_json::from_str(r##"{"event":"snapshot"}"##).unwrap()
        else {
            panic!("expected a snapshot event")
        };
        assert_eq!(snapshot.active_room, None);
    }

    #[test]
    fn undecryptable_message_is_marked_not_silent() {
        let event: Event = serde_json::from_str(
            r##"{"event":"message","room_id":"!a","event_id":"$e","sender":"@b",
                "body":"","decrypted":false,"timestamp":1}"##,
        )
        .unwrap();
        match event {
            Event::Message { decrypted, .. } => assert!(!decrypted),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn recovery_commands_round_trip() {
        // Bare `:recovery enable` carries no passphrase and must still parse.
        let bare = serde_json::to_string(&super::Command::RecoveryEnable { passphrase: None })
            .expect("encode");
        assert_eq!(bare, r#"{"cmd":"recovery-enable","passphrase":null}"#);
        let super::Command::RecoveryEnable { passphrase } =
            serde_json::from_str(&bare).expect("round trip")
        else {
            panic!("expected a recovery-enable command")
        };
        assert_eq!(passphrase, None);

        let with = serde_json::to_string(&super::Command::RecoveryEnable {
            passphrase: Some("correct horse".to_string()),
        })
        .expect("encode");
        let super::Command::RecoveryEnable { passphrase } =
            serde_json::from_str(&with).expect("round trip")
        else {
            panic!("expected a recovery-enable command")
        };
        assert_eq!(passphrase.as_deref(), Some("correct horse"));

        let event: Event = serde_json::from_str(
            r##"{"event":"recovery-status","enabled":true,"backup_on_server":false}"##,
        )
        .unwrap();
        match event {
            Event::RecoveryStatus {
                enabled,
                backup_on_server,
            } => {
                assert!(enabled);
                assert!(!backup_on_server);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
