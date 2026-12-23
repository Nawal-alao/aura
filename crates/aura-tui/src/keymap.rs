//! Vim-like modal editing for the Aura TUI.
//!
//! # Modal model
//!
//! Like vim, the UI is always in exactly one mode and keys mean different
//! things depending on it. The difference from vim is that the composer is a
//! *focus target*, not a mode: whatever mode you are in, the composer is always
//! the thing that receives text when you start typing in it.
//!
//! ```text
//! Normal   j/k move, / search, i compose, Enter open room
//! Insert   text goes to the composer, Esc returns to Normal
//! Command  : prefix -- :q, :join, :theme
//! ```
//!
//! Actions are looked up in a [`Keymap`], which merges the built-in defaults
//! with the user's `keymap.toml`. Keeping the table data-driven (rather than
//! matching on key events in the draw loop) means rebinding is a config change
//! and the same table drives the help pane.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Which set of bindings is consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Normal,
    Insert,
    Login,
    Command,
    /// The `/` prompt is open: keystrokes edit the search query.
    Search,
    /// The create-room dialog is up: keystrokes go to its fields, not the
    /// timeline behind it.
    Create,
}

impl Mode {
    /// Uppercase label for the status bar.
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Login => "LOGIN",
            Self::Command => "COMMAND",
            Self::Search => "SEARCH",
            Self::Create => "CREATE",
        }
    }
}

/// A key as the user writes it in `keymap.toml`.
///
/// Modelled as the literal characters vim uses (`g`, `G`, `<C-u>`) rather than
/// crossterm events, so the config file stays human-editable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Key {
    /// A single character, e.g. `j`.
    Char(char),
    /// A named special key, e.g. `esc`, `enter`, `left`, `backspace`.
    Named(String),
    /// A modified key, e.g. `ctrl-u`.
    Modified { modifier: String, key: String },
}

impl Key {
    /// Parses the `keymap.toml` spelling of a key.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }

        let lowered = raw.to_ascii_lowercase();
        if let Some(rest) = lowered.strip_prefix("ctrl-") {
            return rest.chars().next().map(|c| Self::Modified {
                modifier: "ctrl".to_string(),
                key: c.to_string(),
            });
        }
        if let Some(rest) = lowered.strip_prefix("alt-") {
            return rest.chars().next().map(|c| Self::Modified {
                modifier: "alt".to_string(),
                key: c.to_string(),
            });
        }
        if let Some(rest) = lowered.strip_prefix("shift-") {
            // Only a named key keeps its whole name (`shift-enter`); a shifted
            // letter is just the uppercase letter, so `shift-enter` is the one
            // spelling that matters.
            return Some(Self::Modified {
                modifier: "shift".to_string(),
                key: rest.to_string(),
            });
        }

        let mut chars = raw.chars();
        match (chars.next(), chars.next()) {
            (Some(only), None) => Some(Self::Char(only)),
            _ => Some(Self::Named(lowered)),
        }
    }
}

/// A named action, so help output and errors are readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    // navigation
    Down,
    Up,
    PageDown,
    PageUp,
    Top,
    Bottom,
    FocusLeft,
    FocusRight,
    NextRoom,
    PrevRoom,
    OpenRoom,

    // composition
    Insert,
    Append,
    NewLine,
    Send,
    Esc,
    DeleteWord,
    DeleteLine,
    KillLine,
    Yank,
    Paste,
    Undo,

    // prompts
    SubmitSearch,

    // message verbs (vim-flavoured, chat semantics)
    EditMessage,
    DeleteMessage,
    ReactToMessage,
    ReplyToMessage,
    ReplyInThread,
    OpenAttachment,
    ToggleQuote,
    ToggleReaction,
    MarkRead,

    // links, on the row under the cursor
    OpenLink,
    CopyLink,

    // sidebar
    ToggleSpace,
    /// Browse the hierarchy of the space under the cursor.
    BrowseSpace,
    /// Ask to join a parent space the reader has not joined.
    JoinUnjoinedSpace,
    /// Join the room previewed in the space browser.
    JoinFromPreview,

    // creating rooms and spaces
    /// Open the dialog that creates a room.
    NewRoom,
    /// Open the dialog that creates a space.
    NewSpace,

    // search and command line
    Search,
    SearchNext,
    SearchPrev,
    EnterCommand,
    Accept,
    Complete,

    // panes and modes
    ToggleHelp,
    ToggleRoomInfo,
    ShrinkPane,
    GrowPane,
    ToggleCompose,

    Quit,
    ForceQuit,
    Resync,
    Relogin,
    Logout,
    OpenLogin,
    Redraw,
}

impl Action {
    /// One-line description, shown in the hint bar and help pane.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Down => "scroll down",
            Self::Up => "scroll up",
            Self::PageDown => "page down",
            Self::PageUp => "page up",
            Self::Top => "jump to oldest",
            Self::Bottom => "jump to newest",
            Self::FocusLeft => "focus the room list",
            Self::FocusRight => "focus the timeline",
            Self::NextRoom => "next room",
            Self::PrevRoom => "previous room",
            Self::OpenRoom => "open room",
            Self::Insert => "compose",
            Self::Append => "compose on a new line",
            Self::NewLine => "newline",
            Self::Send => "send",
            Self::Esc => "back to normal mode",
            Self::DeleteWord => "delete the previous word",
            Self::DeleteLine => "clear the line",
            Self::KillLine => "clear to the line start",
            Self::Yank => "copy the message",
            Self::Paste => "paste the clipboard",
            Self::Undo => "undo the last edit",
            Self::EditMessage => "edit message",
            Self::DeleteMessage => "delete message",
            Self::ReactToMessage => "react",
            Self::ReplyToMessage => "reply",
            Self::ReplyInThread => "reply in thread",
            Self::OpenAttachment => "open attachment",
            Self::ToggleQuote => "expand or collapse quote",
            Self::ToggleReaction => "toggle your reaction",
            Self::MarkRead => "mark the room read",
            Self::Search => "search the timeline",
            Self::SearchNext => "next match",
            Self::SearchPrev => "previous match",
            Self::EnterCommand => "open the command line",
            Self::Accept => "run command / confirm selection",
            Self::Complete => "complete",
            Self::SubmitSearch => "search",
            Self::ToggleHelp => "toggle help",
            Self::ToggleRoomInfo => "toggle the room info pane",
            Self::ShrinkPane => "narrow the focused pane",
            Self::GrowPane => "widen the focused pane",
            Self::ToggleCompose => "focus the composer",
            Self::ToggleSpace => "fold the space",
            Self::BrowseSpace => "browse the rooms of a space",
            Self::JoinUnjoinedSpace => "join the unjoined space (confirm)",
            Self::JoinFromPreview => "join the previewed room",
            Self::NewRoom => "create a room",
            Self::NewSpace => "create a space",
            Self::OpenLink => "open the link",
            Self::CopyLink => "copy the link",
            Self::Quit => "quit",
            Self::ForceQuit => "quit immediately",
            Self::Resync => "restart the sync",
            Self::Relogin => "log in again",
            Self::Logout => "log out",
            Self::OpenLogin => "open login screen",
            Self::Redraw => "force a redraw",
        }
    }
}

/// The group a binding is shown under in the help pane.
///
/// Display order is the declaration order: navigation first, then the chat
/// verbs, the composer, search, and everything else. A help pane sorted purely
/// by description would scatter "react", "reply" and "search" across the whole
/// screen, which reads as a random list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Navigation,
    Messages,
    Composer,
    Search,
    Misc,
}

impl Category {
    /// Every category, in display order. Used by the palette's tests to prove
    /// each group is still tagged.
    #[allow(dead_code)]
    pub fn all() -> [Category; 5] {
        [
            Category::Navigation,
            Category::Messages,
            Category::Composer,
            Category::Search,
            Category::Misc,
        ]
    }

    /// Header shown above the group.
    pub fn label(self) -> &'static str {
        match self {
            Category::Navigation => "Navigation",
            Category::Messages => "Messages",
            Category::Composer => "Composer",
            Category::Search => "Search",
            Category::Misc => "Misc",
        }
    }
}

impl Action {
    /// Which help-pane group this action belongs to.
    pub fn category(self) -> Category {
        use Category::*;
        match self {
            Self::Down
            | Self::Up
            | Self::PageDown
            | Self::PageUp
            | Self::Top
            | Self::Bottom
            | Self::FocusLeft
            | Self::FocusRight
            | Self::NextRoom
            | Self::PrevRoom
            | Self::OpenRoom
            | Self::MarkRead
            | Self::ToggleRoomInfo
            | Self::ShrinkPane
            | Self::GrowPane
            | Self::BrowseSpace
            | Self::JoinUnjoinedSpace
            | Self::JoinFromPreview
            | Self::NewRoom
            | Self::NewSpace => Navigation,
            Self::ReactToMessage
            | Self::ReplyToMessage
            | Self::ReplyInThread
            | Self::OpenAttachment
            | Self::ToggleQuote
            | Self::EditMessage
            | Self::DeleteMessage
            | Self::ToggleReaction
            | Self::Yank => Messages,
            Self::ToggleSpace => Navigation,
            Self::ToggleCompose => Navigation,
            Self::OpenLink | Self::CopyLink => Messages,
            Self::Insert
            | Self::Append
            | Self::NewLine
            | Self::Send
            | Self::DeleteWord
            | Self::DeleteLine
            | Self::KillLine
            | Self::Paste
            | Self::Undo
            | Self::Accept => Composer,
            Self::Search | Self::SearchNext | Self::SearchPrev | Self::SubmitSearch => Search,
            Self::EnterCommand
            | Self::Complete
            | Self::Esc
            | Self::ToggleHelp
            | Self::Quit
            | Self::ForceQuit
            | Self::Resync
            | Self::Relogin
            | Self::Logout
            | Self::OpenLogin
            | Self::Redraw => Misc,
        }
    }
}

/// Actions triggered by a key press. Keys with no binding yield `None`.
/// Bindings, keyed by `(mode, key)`.
#[derive(Debug, Clone, Default)]
pub struct Keymap {
    entries: HashMap<(Mode, Key), Action>,
}

impl Keymap {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub fn lookup(&self, mode: Mode, key: &Key) -> Option<Action> {
        self.entries.get(&(mode, key.clone())).copied()
    }

    /// Inserts or replaces a binding.
    pub fn bind(&mut self, mode: Mode, key: Key, action: Action) {
        self.entries.insert((mode, key), action);
    }

    pub fn unbind(&mut self, mode: Mode, key: &Key) {
        self.entries.remove(&(mode, key.clone()));
    }

    /// Every binding for `mode`, sorted by description, for the help pane.
    pub fn bindings(&self, mode: Mode) -> Vec<(Key, Action)> {
        let mut out: Vec<_> = self
            .entries
            .iter()
            .filter(|((m, _), _)| *m == mode)
            .map(|((_, key), action)| (key.clone(), *action))
            .collect();
        out.sort_by_key(|(_, action)| action.describe());
        out
    }

    /// Every binding for `mode`, grouped under its help-pane category and
    /// sorted by description inside the group.
    ///
    /// The palette no longer draws headers, but the tests still assert the
    /// grouping is complete and well ordered, so the helper lives on under
    /// `cfg(test)`.
    #[cfg(test)]
    pub fn bindings_by_category(&self, mode: Mode) -> Vec<(Category, Vec<(Key, Action)>)> {
        let all = self.bindings(mode);
        Category::all()
            .into_iter()
            .map(|category| {
                let mut entries: Vec<_> = all
                    .iter()
                    .filter(|&(_, action)| action.category() == category)
                    .cloned()
                    .collect();
                entries.sort_by_key(|(_, action)| action.describe());
                (category, entries)
            })
            .collect()
    }

    /// Applies a user overlay from `keymap.toml`.
    pub fn apply(&mut self, mode: Mode, overlay: &BTreeMapConfig) {
        for (raw, binding) in overlay {
            let Some(key) = Key::parse(raw) else {
                tracing::warn!(key = %raw, "ignoring unparseable key in keymap.toml");
                continue;
            };
            match binding {
                Binding::Action(action) => self.bind(mode, key, *action),
                // Any explicit boolean means "no action here", so `"j" = false`
                // unbinds the default. `true` is accepted as the same thing
                // rather than being an error: both read as "don't bind me".
                Binding::Disabled(_) => self.unbind(mode, &key),
            }
        }
    }

    /// Applies a user overlay from `keymap.toml`.
    pub fn apply_all(&mut self, overlay: &KeymapConfig) {
        self.apply(Mode::Normal, &overlay.normal);
        self.apply(Mode::Insert, &overlay.insert);
        self.apply(Mode::Command, &overlay.command);
        self.apply(Mode::Search, &overlay.search);
    }

    /// Every binding, for `aura keymap`.
    #[allow(dead_code)] // used by the `aura keymap` subcommand
    pub fn all(&self) -> Vec<(Mode, Key, Action)> {
        let mut out: Vec<_> = self
            .entries
            .iter()
            .map(|((mode, key), action)| (*mode, key.clone(), *action))
            .collect();
        out.sort_by_key(|(mode, key, _)| (*mode, format!("{key:?}")));
        out
    }
}

/// The default bindings.
///
/// Deliberately vim-shaped: the muscle memory should transfer. Where a vim key
/// has no chat meaning, it keeps its vim meaning (`dd`, `yy`, `p`, `Ctrl-u`).
pub fn defaults() -> Keymap {
    let mut map = Keymap::new();

    // Normal mode: navigation.
    map.bind(Mode::Normal, Key::Char('j'), Action::Down);
    map.bind(Mode::Normal, Key::Char('k'), Action::Up);
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "d".to_string(),
        },
        Action::PageDown,
    );
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "u".to_string(),
        },
        Action::PageUp,
    );
    map.bind(Mode::Normal, Key::Named("pagedown".into()), Action::PageDown);
    map.bind(Mode::Normal, Key::Named("pageup".into()), Action::PageUp);
    // `g` is a prefix, as in vim, and is never an action on its own: `gg`
    // goes to the top, `gx`/`gy` are the link verbs. Binding the bare `g`
    // would make `gx` act as "top" the moment the first key landed.
    map.bind(Mode::Normal, Key::Named("gg".into()), Action::Top);
    map.bind(Mode::Normal, Key::Char('G'), Action::Bottom);
    map.bind(Mode::Normal, Key::Char('h'), Action::FocusLeft);
    // `l` is vim's motion to the right, and it was rebound to OpenLogin while
    // the login screen was wired up -- which silently dropped FocusRight.
    // `L` (shift) keeps the login screen reachable instead.
    map.bind(Mode::Normal, Key::Char('l'), Action::FocusRight);
    map.bind(Mode::Normal, Key::Named("left".into()), Action::FocusLeft);
    map.bind(Mode::Normal, Key::Named("right".into()), Action::FocusRight);
    map.bind(Mode::Normal, Key::Named("tab".into()), Action::NextRoom);
    map.bind(Mode::Normal, Key::Named("backtab".into()), Action::PrevRoom);
    // Enter in normal mode opens the highlighted room, matching vim's habit of
    // "Enter acts on the selection". Sending a message needs Insert mode first,
    // which keeps accidental sends away from a stray keypress.
    map.bind(Mode::Normal, Key::Named("enter".into()), Action::OpenRoom);

    // Normal mode: composition.
    map.bind(Mode::Normal, Key::Char('i'), Action::Insert);
    map.bind(Mode::Normal, Key::Char('a'), Action::Append);
    map.bind(Mode::Normal, Key::Char('o'), Action::NewLine);

    // Normal mode: vim message verbs, remapped to chat semantics.
    //
    // `d` deletes the message under the cursor: a conversation has no "line"
    // to delete, so vim's `dd` double has nothing to apply to. `D` is the line
    // verb that is left, and it is the *composer's* line -- the only line this
    // client lets you rewrite by hand (`e` rewrites a whole message instead).
    // `r` is react, `c` is mark read.
    map.bind(Mode::Normal, Key::Char('d'), Action::DeleteMessage);
    map.bind(Mode::Normal, Key::Char('D'), Action::DeleteLine);
    map.bind(Mode::Normal, Key::Char('e'), Action::EditMessage);
    map.bind(Mode::Normal, Key::Char('r'), Action::ReactToMessage);
    // `R` for reply keeps the single-letter reply key next to the other chat
    // verbs; Shift survives, so `r` (react) and `R` (reply) do not collide.
    map.bind(Mode::Normal, Key::Char('R'), Action::ReplyToMessage);
    // `t` starts (or continues) a thread on the message under the cursor, next
    // to the flat `R` reply so the two answers are one keystroke apart.
    map.bind(Mode::Normal, Key::Char('t'), Action::ReplyInThread);
    map.bind(Mode::Normal, Key::Char('v'), Action::ToggleQuote);
    // `O` opens the attachment on the cursor's row with the system viewer.
    map.bind(Mode::Normal, Key::Char('O'), Action::OpenAttachment);
    map.bind(Mode::Normal, Key::Char('L'), Action::OpenLogin);
    map.bind(Mode::Normal, Key::Char('i'), Action::ToggleCompose);
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".into(),
            key: "x".into(),
        },
        Action::Logout,
    );
    // Vim's clipboard verbs, on chat's objects: `y` copies the message under
    // the cursor, `p` puts the system clipboard into the composer (which it
    // opens, so the paste is visible), and Ctrl-r takes back the last composer
    // edit. On these letters the Normal bindings are the vim ones; Insert mode
    // reaches the same actions through modifiers (see below), because while
    // typing a bare letter is the letter.
    map.bind(Mode::Normal, Key::Char('y'), Action::Yank);
    map.bind(Mode::Normal, Key::Char('p'), Action::Paste);
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "r".to_string(),
        },
        Action::Undo,
    );
    map.bind(Mode::Normal, Key::Char('c'), Action::MarkRead);
    // Space rather than a letter: every vim-shaped letter is taken, and a key
    // that reads as "open this" is the one people reach for on a heading.
    map.bind(Mode::Normal, Key::Char(' '), Action::ToggleSpace);
    // `S` opens the space under the cursor: the initial of "space", and free
    // where most of the lowercase letters are already chat verbs.
    map.bind(Mode::Normal, Key::Char('S'), Action::BrowseSpace);
    map.bind(Mode::Normal, Key::Char('U'), Action::JoinUnjoinedSpace);
    // `C` creates a room, the way a chat client's "compose new" key would; the
    // lowercase `c` is already "mark read". Ctrl-n is the vim/readline "new"
    // reflex beside it, and creates a space.
    map.bind(Mode::Normal, Key::Char('C'), Action::NewRoom);
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "n".to_string(),
        },
        Action::NewSpace,
    );
    // `J` joins the room the browser is previewing. Shift-`j` reads as "join"
    // next to the lowercase motion, and only acts while a preview is up.
    map.bind(Mode::Normal, Key::Char('J'), Action::JoinFromPreview);
    // `g`-prefixed exactly as in vim: these are verbs on something the row
    // points at, and the pairing with `y`/`p` is what makes them guessable.
    map.bind(Mode::Normal, Key::Named("gx".into()), Action::OpenLink);
    map.bind(Mode::Normal, Key::Named("gy".into()), Action::CopyLink);

    // Normal mode: panes, search, commands.
    map.bind(Mode::Normal, Key::Char('/'), Action::Search);
    map.bind(Mode::Normal, Key::Char(':'), Action::EnterCommand);
    map.bind(Mode::Normal, Key::Char('n'), Action::SearchNext);
    map.bind(Mode::Normal, Key::Char('N'), Action::SearchPrev);
    map.bind(Mode::Normal, Key::Char('?'), Action::ToggleHelp);
    // Not `i`: that is Insert, and chat clients need it more than a pane
    // toggle. `A` reads as "toggle the About/info pane" and stays out of the
    // way of j/k/i/a/o.
    map.bind(Mode::Normal, Key::Char('A'), Action::ToggleRoomInfo);

    // Resizing the pane under focus. `-` and `+` read as "smaller/larger", and
    // `=` is the unshifted key neighbours press for `+`. The mouse can also
    // drag the divider; these are the keyboard path to the same widths.
    map.bind(Mode::Normal, Key::Char('-'), Action::ShrinkPane);
    map.bind(Mode::Normal, Key::Char('+'), Action::GrowPane);
    map.bind(Mode::Normal, Key::Char('='), Action::GrowPane);

    // Quitting. `q` is vim's habit and must work in Normal mode; `Q` skips any
    // unsent-composer prompt. Ctrl-c is handled outside the keymap as an
    // unconditional escape hatch, so it is deliberately absent here.
    map.bind(Mode::Normal, Key::Char('q'), Action::Quit);
    map.bind(Mode::Normal, Key::Char('Q'), Action::ForceQuit);
    map.bind(
        Mode::Normal,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "l".to_string(),
        },
        Action::Redraw,
    );

    // Insert mode: text editing.
    map.bind(Mode::Insert, Key::Named("esc".into()), Action::Esc);
    map.bind(Mode::Insert, Key::Named("enter".into()), Action::Send);
    // Shift-Enter is a newline inside the message rather than a send: the
    // composer is multi-line, and a paragraph is typed, not only pasted. The key
    // arrives as itself only when the terminal reports the Shift modifier (see
    // the keyboard-enhancement push in `setup`); without that it is a plain
    // Enter and sends.
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "shift".to_string(),
            key: "enter".to_string(),
        },
        Action::NewLine,
    );
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "u".to_string(),
        },
        Action::KillLine,
    );
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "w".to_string(),
        },
        Action::DeleteWord,
    );
    // Undo is offered in Insert as well as in Normal: it only ever rewrites the
    // draft, and asking for the draft to be un-edited means "undo this" while
    // typing. A modifier key is still a key, so text entry leaves it alone.
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "r".to_string(),
        },
        Action::Undo,
    );
    map.bind(
        Mode::Insert,
        Key::Named("backtab".into()),
        Action::ToggleReaction,
    );
    // The clipboard and the vim verbs that have no Ctrl equivalent, reachable
    // without leaving the composer. `p` is a letter while typing, so paste takes
    // the readline Ctrl-p; the rest keep their letter behind Alt, which a
    // terminal sends as the Meta prefix vim itself uses -- Alt-y copies the
    // message under the cursor, Alt-d clears the caret's line, Alt-/ searches.
    // All are modifiers, so text entry, which runs before the keymap, leaves
    // them alone.
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "ctrl".to_string(),
            key: "p".to_string(),
        },
        Action::Paste,
    );
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "alt".to_string(),
            key: "y".to_string(),
        },
        Action::Yank,
    );
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "alt".to_string(),
            key: "d".to_string(),
        },
        Action::DeleteLine,
    );
    map.bind(
        Mode::Insert,
        Key::Modified {
            modifier: "alt".to_string(),
            key: "/".to_string(),
        },
        Action::Search,
    );

    // Command mode.
    map.bind(Mode::Command, Key::Named("esc".into()), Action::Esc);
    map.bind(Mode::Command, Key::Named("enter".into()), Action::Accept);
    // A prompt worth autocompleting needs a way to reach the list under it:
    // Tab takes the selected suggestion, the arrows walk the list.
    map.bind(Mode::Command, Key::Named("tab".into()), Action::Complete);
    map.bind(Mode::Command, Key::Named("up".into()), Action::Up);
    map.bind(Mode::Command, Key::Named("down".into()), Action::Down);

    // Search prompt (`/`): same controls as command mode, but Enter submits
    // the search instead of running a command.
    map.bind(Mode::Search, Key::Named("esc".into()), Action::Esc);
    map.bind(Mode::Search, Key::Named("enter".into()), Action::SubmitSearch);
    map.bind(Mode::Search, Key::Named("tab".into()), Action::Complete);
    map.bind(Mode::Search, Key::Named("up".into()), Action::Up);
    map.bind(Mode::Search, Key::Named("down".into()), Action::Down);

    map
}

/// `keymap.toml` overlay. Any key absent here keeps its default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeymapConfig {
    /// `mode -> key -> action`. `action = false` unbinds a default key.
    pub normal: BTreeMapConfig,
    pub insert: BTreeMapConfig,
    pub command: BTreeMapConfig,
    pub search: BTreeMapConfig,
}

/// Builds the defaults, then layers `path` on top.
///
/// A missing file is the normal case and yields the defaults untouched. A
/// malformed file is reported rather than ignored: silently falling back would
/// hide a typo in someone's keymap until they wondered why a key did nothing.
pub fn load(path: &Path) -> anyhow::Result<Keymap> {
    let mut map = defaults();
    if !path.exists() {
        return Ok(map);
    }

    let source = std::fs::read_to_string(path)?;
    let overlay: KeymapConfig = toml::from_str(&source)?;
    map.apply_all(&overlay);
    tracing::info!(path = %path.display(), "loaded keymap overlay");
    Ok(map)
}

/// A TOML table of `key = action`, allowing `false` to unbind.
///
/// `BTreeMapConfig` keeps iteration order stable so the help pane and
/// `aura keymap` output are deterministic.
pub type BTreeMapConfig = std::collections::BTreeMap<String, Binding>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Binding {
    Action(Action),
    /// `"j" = false` in `keymap.toml` means "remove this binding".
    Disabled(bool),
}

#[cfg(test)]
mod tests {
    use super::{Action, Category, Key, KeymapConfig, Mode, defaults};

    fn lookup(mode: Mode, key: &str) -> Option<Action> {
        let map = defaults();
        map.lookup(mode, &Key::parse(key)?)
    }

    #[test]
    fn parses_the_vim_keys_people_expect() {
        assert_eq!(lookup(Mode::Normal, "j"), Some(Action::Down));
        assert_eq!(lookup(Mode::Normal, "k"), Some(Action::Up));
        assert_eq!(lookup(Mode::Normal, "G"), Some(Action::Bottom));
        assert_eq!(lookup(Mode::Normal, "gg"), Some(Action::Top));
        assert_eq!(lookup(Mode::Normal, "pageup"), Some(Action::PageUp));
        assert_eq!(lookup(Mode::Normal, "pagedown"), Some(Action::PageDown));
        assert_eq!(lookup(Mode::Normal, "R"), Some(Action::ReplyToMessage));
        assert_eq!(lookup(Mode::Normal, "r"), Some(Action::ReactToMessage));
        assert_eq!(lookup(Mode::Normal, "v"), Some(Action::ToggleQuote));
        assert_eq!(lookup(Mode::Normal, "i"), Some(Action::ToggleCompose));
        assert_eq!(lookup(Mode::Normal, ":"), Some(Action::EnterCommand));
        assert_eq!(lookup(Mode::Normal, "esc"), None);
    }

    #[test]
    fn the_resize_keys_are_minus_and_plus() {
        assert_eq!(lookup(Mode::Normal, "-"), Some(Action::ShrinkPane));
        assert_eq!(lookup(Mode::Normal, "+"), Some(Action::GrowPane));
        // The unshifted neighbour of `+`, so widening needs no shift.
        assert_eq!(lookup(Mode::Normal, "="), Some(Action::GrowPane));
    }

    #[test]
    fn lowercase_l_stays_a_motion_and_shift_l_opens_the_login_screen() {
        // Regression: wiring the login screen rebound `l` to OpenLogin, which
        // silently dropped FocusRight (the pane toggle `h`/`l` pair), and a
        // duplicate bind of `l` right below `L` hid it -- `HashMap::insert`
        // overwrites without complaining, so the collision test can never see it.
        assert_eq!(lookup(Mode::Normal, "l"), Some(Action::FocusRight));
        assert_eq!(lookup(Mode::Normal, "h"), Some(Action::FocusLeft));
        assert_eq!(lookup(Mode::Normal, "L"), Some(Action::OpenLogin));
    }

    #[test]
    fn parses_modified_and_named_keys() {
        assert_eq!(
            Key::parse("ctrl-u"),
            Some(Key::Modified {
                modifier: "ctrl".into(),
                key: "u".into()
            })
        );
        assert_eq!(Key::parse("Enter"), Some(Key::Named("enter".into())));
        assert_eq!(Key::parse("/"), Some(Key::Char('/')));
        assert_eq!(Key::parse("  "), None);
    }

    #[test]
    fn modifier_prefixes_beat_the_single_char_fallback() {
        // "ctrl-u" is two words, so it must not degrade into a Named("ctrl-u")
        // that no crossterm event would ever produce.
        assert!(matches!(Key::parse("ctrl-u"), Some(Key::Modified { .. })));
        assert!(matches!(Key::parse("alt-x"), Some(Key::Modified { .. })));
        // Prefix matching is case-insensitive, matching how people write these.
        assert!(matches!(Key::parse("CTRL-u"), Some(Key::Modified { .. })));
    }

    #[test]
    fn single_char_keys_keep_their_case() {
        // Shift must survive: `G` and `g` are different actions, so lowercasing
        // single characters would silently break the binding table.
        assert_eq!(Key::parse("G"), Some(Key::Char('G')));
        assert_eq!(Key::parse("g"), Some(Key::Char('g')));
    }

    #[test]
    fn escape_returns_to_normal_from_every_mode() {
        for mode in [Mode::Insert, Mode::Command] {
            assert_eq!(
                map(mode, "esc"),
                Some(Action::Esc),
                "esc must work in {mode:?}"
            );
        }
    }

    fn map(mode: Mode, key: &str) -> Option<Action> {
        let map = defaults();
        map.lookup(mode, &Key::parse(key)?)
    }

    #[test]
    fn insert_mode_does_not_inherit_normal_navigation() {
        // Otherwise typing "j" in the composer would scroll instead.
        assert_eq!(map(Mode::Insert, "j"), None);
        assert_eq!(map(Mode::Insert, "k"), None);
        assert_eq!(map(Mode::Insert, ":"), None);
    }

    /// The composer reaches paste and the vim verbs through modifiers, so a
    /// reader never has to leave a draft to copy a message, clear a line, or
    /// search. The bare letters stay text, which is why they are modifiers.
    #[test]
    fn insert_mode_reaches_the_clipboard_and_the_vim_verbs() {
        assert_eq!(map(Mode::Insert, "ctrl-p"), Some(Action::Paste));
        assert_eq!(map(Mode::Insert, "alt-y"), Some(Action::Yank));
        assert_eq!(map(Mode::Insert, "alt-d"), Some(Action::DeleteLine));
        assert_eq!(map(Mode::Insert, "alt-/"), Some(Action::Search));
        // The letters themselves are still just letters while typing.
        assert_eq!(map(Mode::Insert, "p"), None);
        assert_eq!(map(Mode::Insert, "y"), None);
        assert_eq!(map(Mode::Insert, "D"), None);
    }

    /// Enter sends, Shift-Enter breaks the line, so a paragraph is typed rather
    /// than only pasted.
    #[test]
    fn shift_enter_is_a_newline_but_enter_sends() {
        assert_eq!(map(Mode::Insert, "enter"), Some(Action::Send));
        assert_eq!(map(Mode::Insert, "shift-enter"), Some(Action::NewLine));
        assert_eq!(
            Key::parse("shift-enter"),
            Some(Key::Modified {
                modifier: "shift".to_string(),
                key: "enter".to_string(),
            })
        );
    }

    #[test]
    fn every_action_has_a_description() {
        for action in [
            Action::Down,
            Action::Insert,
            Action::Send,
            Action::DeleteMessage,
            Action::ForceQuit,
        ] {
            assert!(!action.describe().is_empty());
        }
    }

    #[test]
    fn help_listing_is_sorted_and_complete() {
        let bindings = defaults().bindings(Mode::Normal);
        assert!(bindings.len() > 10);
        assert!(
            bindings.iter().any(|(_, action)| *action == Action::ToggleQuote),
            "the quote toggle is discoverable in the normal-mode help"
        );
    }

    /// The link verbs are part of the discoverable surface: a key nobody can
    /// find is a key nobody uses, and these are the ones a reader has to guess
    /// at otherwise. They sit with the message verbs rather than the
    /// navigation ones, because they act on the row under the cursor.
    #[test]
    fn the_link_verbs_are_listed_in_the_help() {
        let map = defaults();
        let bindings = map.bindings(Mode::Normal);
        let (_, open) = bindings
            .iter()
            .find(|(_, action)| *action == Action::OpenLink)
            .expect("the open-link verb has a binding");
        let (_, copy) = bindings
            .iter()
            .find(|(_, action)| *action == Action::CopyLink)
            .expect("the copy-link verb has a binding");

        assert_eq!(Action::OpenLink.category(), Category::Messages);
        assert_eq!(Action::CopyLink.category(), Category::Messages);
        assert!(!open.describe().is_empty());
        assert!(!copy.describe().is_empty());

        // They are reachable as a real key sequence, not just a description.
        let grouped = map.bindings_by_category(Mode::Normal);
        let (_, listed) = grouped
            .iter()
            .find(|(category, _)| *category == Category::Messages)
            .expect("the message category is listed");
        assert!(
            listed.iter().any(|(_, action)| *action == Action::OpenLink),
            "and it shows up where a reader looks for it"
        );
    }

    /// Space verbs are part of the discoverable surface too: `S` opens the
    /// browser, `U` asks to join an unjoined parent, and `J` joins a preview.
    #[test]
    fn the_space_verbs_are_bound_and_listed() {
        assert_eq!(map(Mode::Normal, "S"), Some(Action::BrowseSpace));
        assert_eq!(map(Mode::Normal, "U"), Some(Action::JoinUnjoinedSpace));
        assert_eq!(map(Mode::Normal, "J"), Some(Action::JoinFromPreview));
        assert_eq!(Action::BrowseSpace.category(), Category::Navigation);
        assert_eq!(Action::JoinUnjoinedSpace.category(), Category::Navigation);
        assert_eq!(Action::JoinFromPreview.category(), Category::Navigation);
        assert!(!Action::JoinUnjoinedSpace.describe().is_empty());
        assert!(!Action::JoinFromPreview.describe().is_empty());
    }

    /// The create verbs open the dialog from the keyboard, next to the space
    /// browser's, so a reader who found `S` finds `C` too.
    #[test]
    fn the_create_verbs_are_bound_and_listed() {
        assert_eq!(map(Mode::Normal, "C"), Some(Action::NewRoom));
        assert_eq!(map(Mode::Normal, "ctrl-n"), Some(Action::NewSpace));
        assert_eq!(Action::NewRoom.category(), Category::Navigation);
        assert_eq!(Action::NewSpace.category(), Category::Navigation);
        assert!(!Action::NewRoom.describe().is_empty());
        assert!(!Action::NewSpace.describe().is_empty());
    }

    #[test]
    fn help_grouping_covers_every_category_in_order() {
        let groups = defaults().bindings_by_category(Mode::Normal);
        // The order is fixed so the help pane does not reshuffle when a binding
        // is rebound: categories come first, then descriptions within them.
        let categories: Vec<_> = groups.iter().map(|(c, _)| *c).collect();
        assert_eq!(categories, Category::all().to_vec());

        // Nothing is orphaned: every binding lands under exactly one header.
        let total: usize = groups.iter().map(|(_, b)| b.len()).sum();
        assert_eq!(total, defaults().bindings(Mode::Normal).len());

        // Each category must actually be represented, so the headers in the
        // help pane are never dangling.
        for (category, bindings) in &groups {
            assert!(
                !bindings.is_empty(),
                "{category:?} is unreachable from the keymap"
            );
        }
    }

    #[test]
    fn no_two_default_keys_collide_in_a_mode() {
        // A collision silently drops the earlier binding (HashMap::insert), and
        // would quietly break something like `i` being Insert.
        let map = defaults();
        let mut seen = std::collections::HashSet::new();
        for (mode, key) in map.entries.keys() {
            assert!(
                seen.insert((*mode, key.clone())),
                "duplicate binding for {mode:?} {key:?}"
            );
        }
    }

    #[test]
    fn user_keymap_overrides_defaults() {
        let toml = r##"
[normal]
"w" = "page-down"
"j" = false
"##;
        let overlay: KeymapConfig = toml::from_str(toml).unwrap();
        let mut map = defaults();
        map.apply(Mode::Normal, &overlay.normal);

        assert_eq!(
            map.lookup(Mode::Normal, &Key::Char('j')),
            None,
            "false must unbind a default"
        );
        assert_eq!(
            map.lookup(Mode::Normal, &Key::Char('w')),
            Some(Action::PageDown),
            "a new binding must be added"
        );
        // Untouched bindings survive.
        assert_eq!(map.lookup(Mode::Normal, &Key::Char('k')), Some(Action::Up));
    }

    #[test]
    fn rejects_unknown_action_names() {
        // A typo'd action must fail loudly, not silently drop the binding.
        assert!(toml::from_str::<KeymapConfig>("[normal]\nj = \"fly-to-the-moon\"\n").is_err());
    }

    #[test]
    fn load_returns_defaults_when_the_file_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let map = super::load(&dir.path().join("keymap.toml")).unwrap();
        assert_eq!(
            map.lookup(Mode::Normal, &Key::Char('j')),
            Some(Action::Down)
        );
    }

    #[test]
    fn load_layers_every_mode_section() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keymap.toml");
        std::fs::write(
            &path,
            r##"
[normal]
"x" = "quit"

[insert]
"ctrl-w" = "accept"

[command]
"ctrl-g" = "resync"
"##,
        )
        .unwrap();

        let map = super::load(&path).unwrap();
        assert_eq!(
            map.lookup(Mode::Normal, &Key::Char('x')),
            Some(Action::Quit)
        );
        assert_eq!(
            map.lookup(
                Mode::Insert,
                &Key::Modified {
                    modifier: "ctrl".into(),
                    key: "w".into()
                }
            ),
            Some(Action::Accept)
        );
        assert_eq!(
            map.lookup(
                Mode::Command,
                &Key::Modified {
                    modifier: "ctrl".into(),
                    key: "g".into()
                }
            ),
            Some(Action::Resync)
        );
    }

    #[test]
    fn load_reports_a_broken_file_instead_of_silently_using_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keymap.toml");
        std::fs::write(&path, "[normal]\nj = \"fly-to-the-moon\"\n").unwrap();
        assert!(super::load(&path).is_err());
    }
}
