//! Aura — a vim-like Matrix client for Omarchy.
//!
//! The TUI is a thin client: the daemon owns the Matrix session and publishes
//! state, so this binary can be closed and reopened without dropping encryption
//! keys or missing notifications.

mod autocomplete;
mod client;
mod highlight;
mod images;
mod keymap;
mod links;
mod markdown;
mod preview;
mod search;
mod style;
mod ui;
mod wrap;

use std::io::{self, Stdout};
use std::time::Duration;

use aura_core::config::ReplyGlyph;
use aura_core::config::ReplyGlyphColour;
use aura_core::{Event, Status, config::keymap_path, socket_path};
use aura_theme::{Paths, ThemeWatcher, choices, load_choice};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use unicode_width::UnicodeWidthStr;

use crate::client::{Client, Incoming};
use crate::keymap::{Key, Mode};
use crate::ui::{App, Connection, Divider, Effect, Message, Pane};

/// How long to block waiting for input before checking the theme again.
///
/// This is what makes "redraw only on change" safe: the wait is bounded, so a
/// theme switch is picked up even if no other event ever arrives.
const POLL: Duration = Duration::from_millis(250);

/// The wait while something is animating.
///
/// A spinner and the skeleton's shimmer are the things whose frames change
/// without new data, so the idle tick has to be fast enough to carry them:
/// fifteen frames a second, which is where the shimmer crosses a row in about
/// ninety even steps rather than lurching. Everything else -- status timeouts,
/// the theme watch -- is answered on this tick too, just more often than it
/// needs to be, and the coarser [`POLL`] takes over the moment the last moving
/// thing stops.
const ANIMATION_POLL: Duration = Duration::from_millis(66);

const USAGE: &str = "\
usage: aura-tui [--preview] [--no-follow]

  --preview     Render fixture data, so the layout can be looked at without a
                Matrix account. Incoming daemon updates still apply, so a running
                daemon takes over the preview, but nothing is ever sent back.
  --no-follow   Keep the fixture for the whole session instead of letting a
                running daemon replace it.
  --login       Open on the login screen. What `aura` passes when no session is
                saved, so a fresh machine never sees an empty room list first.

keys:
  j / arrows    move       i / a / o   composer      ?  keymap
  Enter         open room  r            resync        q  quit
  A             room info  + / -        resize panes  drag a divider with the mouse
";

/// How to start, from argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Options {
    /// Show fixture data instead of waiting for a daemon.
    preview: bool,
    /// Attach to a running daemon. On by default: a plain `aura-tui` is a client,
    /// and only `--no-follow` asks for a fixture that a daemon cannot replace.
    follow: bool,
    /// Start on the login screen.
    ///
    /// Decided by the launcher rather than here: `aura` reads the session file
    /// once, before the daemon exists, and this flag is its answer. Inferring
    /// it from the daemon's status would race the very login it is meant to
    /// lead to.
    login: bool,
}

impl Default for Options {
    fn default() -> Self {
        // `follow` must default to true. Deriving `Default` would make it false,
        // and since no argument ever sets it true the compiler proves the
        // `Client::connect` branch unreachable and deletes it -- a plain
        // `aura-tui` then never opens the socket and sits on "connecting…".
        Self {
            preview: false,
            follow: true,
            login: false,
        }
    }
}

fn parse_args() -> anyhow::Result<Options> {
    parse_from(std::env::args().skip(1))
}

/// Parses the arguments after the program name.
///
/// Separated from reading `argv` so a test can hand it a fixed list instead of
/// pretending to be a different command line.
fn parse_from(args: impl IntoIterator<Item = String>) -> anyhow::Result<Options> {
    let mut options = Options::default();
    for arg in args {
        match arg.as_str() {
            "--preview" => options.preview = true,
            // Implies preview, so `aura-tui --no-follow` on its own still shows
            // something instead of waiting forever for a daemon.
            "--no-follow" => {
                options.preview = true;
                options.follow = false;
            }
            "--login" => options.login = true,
            "-h" | "--help" => {
                println!("{}", USAGE);
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("aura-tui {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => anyhow::bail!("unknown argument `{other}`\n\ntry `aura-tui --help`"),
        }
    }
    Ok(options)
}

/// Sends the TUI's own logs to a file rather than the terminal it draws on.
///
/// The TUI owns the whole screen, so a log line written to stderr lands wherever
/// the cursor happens to be and smears across the interface -- which is exactly
/// what a `tracing::info!` in the event loop did. Logs go to `tui.log` beside the
/// rest of the daemon's state, and a file that cannot be opened degrades to
/// discarding them rather than corrupting the display. `RUST_LOG` still selects
/// the level.
fn init_tracing() {
    let writer: Box<dyn std::io::Write + Send> =
        match aura_core::ensure_state_dir().and_then(|()| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(aura_core::state_dir().join("tui.log"))
        }) {
            Ok(file) => Box::new(file),
            Err(_) => Box::new(std::io::sink()),
        };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "aura_tui=info".into()),
        )
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(writer))
        .init();
}

fn main() -> anyhow::Result<()> {
    let options = parse_args()?;
    init_tracing();

    let paths = Paths::omarchy();

    let (mut terminal, enhanced) = setup()?;
    // Restore before propagating: a panic inside `run` would otherwise leave the
    // terminal in raw mode with no visible cursor.
    let result = run(&mut terminal, paths, options);
    restore(&mut terminal, enhanced)?;

    result
}

fn setup() -> anyhow::Result<(Terminal<CrosstermBackend<Stdout>>, bool)> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Mouse capture is what lets a divider be dragged. The trade is that the
    // terminal's own click-drag text selection is taken over; most terminals
    // hand it back while Shift is held.
    //
    // Bracketed paste is what keeps a pasted block one event instead of a
    // stream of keystrokes: without it a three-line paste into the composer
    // arrives as three Enters, and each one sends. With it the terminal marks
    // the block and crossterm delivers it whole.
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // Ask the terminal to report modifiers on keys that are otherwise
    // indistinguishable, so Shift-Enter arrives as its own key rather than as a
    // bare Enter that would send. Not every terminal speaks the protocol; when
    // it does not, the push is skipped and Shift-Enter falls back to Enter.
    let enhanced = matches!(supports_keyboard_enhancement(), Ok(true));
    if enhanced {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok((Terminal::new(CrosstermBackend::new(stdout))?, enhanced))
}

fn restore(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    enhanced: bool,
) -> anyhow::Result<()> {
    disable_raw_mode()?;
    if enhanced {
        execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags)?;
    }
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    )?;
    terminal.show_cursor()?;
    Ok(())
}

/// Appends one line to a scratch file when `AURA_TRACE_MEDIA` is set.
///
/// The TUI logs to stderr, which is the terminal it is drawing on, so the image
/// pipeline cannot be traced that way. This is off by default and costs one
/// `getenv` per event when it is: a debug hook for the inline-image path, not a
/// feature.
fn trace_media(line: &str) {
    use std::io::Write as _;
    if std::env::var_os("AURA_TRACE_MEDIA").is_none() {
        return;
    }
    let path = std::path::Path::new("/tmp/aura-media-trace.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    paths: Paths,
    options: Options,
) -> anyhow::Result<()> {
    // The config is read once, here, and handed to the app as data. A settings
    // file that cannot be read is not a reason to keep a reader out of their
    // own timeline: the defaults are the safe ones anyway.
    let config = aura_core::config::Config::load().unwrap_or_default();

    // The theme follows the reader's choice: a built-in by slug, or the active
    // Omarchy theme when they asked for "auto"/"omarchy". The list of what can
    // be chosen is resolved here too, so the picker never has to touch the disk.
    let loaded = load_choice(&config.theme, &paths);
    tracing::info!(theme = ?loaded.slug, mode = ?loaded.theme.mode, "theme loaded");
    let mut app = App::new(loaded.theme, Status::default());
    app.theme_choice = config.theme.clone();
    app.theme_choices = choices(&paths);
    app.keymap = keymap::load(&keymap_path())?;

    app.link_options = links::Options {
        domain_hint: config.link_domain_hint,
        opener: config.link_opener,
    };

    // The reply glyph is the one piece of drawing that depends on the terminal
    // rather than on the theme: a `╭─` in a locale that is not UTF-8 arrives as
    // two bytes of mojibake. `resolve` therefore answers the configured preset
    // when the terminal can draw it and the ascii one when it cannot, and the
    // fallback is applied here once rather than at every row that draws a quote.
    app.reply_glyph = ReplyGlyph::resolve(&config.reply_glyph);
    app.reply_glyph_colour = ReplyGlyphColour::resolve(&config.reply_glyph_colour);
    // The spinner's alphabet is the same locale question as the reply glyph's,
    // answered once here; whether it moves at all is the reader's own choice.
    app.animations = config.animations;
    app.sync_banner = config.sync_banner;
    app.sync_timeout_s = config.sync_timeout_s;
    app.ascii_icons = config.ascii_icons;
    app.frameless = config.frameless;
    app.spinner_unicode = aura_core::config::terminal_is_utf8();
    app.truecolor = aura_core::config::terminal_is_truecolor();
    // A configured account is what the login screen offers first: the reader
    // named it on purpose, where the daemon's remembered id is only a report of
    // the last session. `open_login_screen` keeps whatever is already here and
    // falls back to the daemon's id when the configuration names no one.
    if let Some(username) = &config.username {
        app.login_user = username.clone();
    }
    app.homeserver = config.homeserver.clone();
    if app.reply_glyph != ReplyGlyph::Box && config.reply_glyph.trim() == "box" {
        tracing::info!(glyph = ?app.reply_glyph, "reply glyph demoted for this terminal");
    }
    trace_media(&format!("startup images_enabled={}", app.images_enabled));

    app.read_only = options.preview;
    if options.preview {
        preview::load(&mut app);
    } else {
        app.set_connection(Connection::Connecting);
    }
    if options.login {
        // Before the first draw: an empty room list with no explanation is the
        // one screen a fresh machine must never see.
        app.open_login_screen();
    }

    // The socket path is resolved here rather than in the client so the TUI can
    // tell the user exactly where it looked when something is wrong.
    let socket = socket_path();
    let (client, incoming) = if options.follow {
        Client::connect(socket)
    } else {
        // Nothing is opened at all, so there is no way for a snapshot to land
        // and replace the fixture the user asked to keep.
        tracing::debug!("--no-follow: not opening the daemon socket");
        Client::detached()
    };

    let mut watcher = ThemeWatcher::start(paths.clone());
    if !watcher.is_watching() {
        tracing::warn!("inotify unavailable, theme changes need a restart");
    }

    while !app.should_quit {
        // A spinner's frame changes with the clock rather than with data, so an
        // otherwise idle screen is marked dirty for as long as one is turning;
        // the redraw stops by itself when the last join lands.
        if app.is_animating() {
            app.dirty = true;
        }
        if app.dirty {
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            app.dirty = false;
            // Inline images are an overlay ratatui knows nothing about: the
            // timeline reserved their rows as blanks, and the escape sequences
            // go out once the text frame is on the wire.
            //
            // Only when the pictures actually changed. A redraw happens twenty
            // times a second, and each one used to delete every placement and
            // put it straight back -- which made the terminal recomposite a
            // picture it was already showing, and that recomposition reads as
            // text tearing against the image. The image data stays uploaded
            // between frames, so a placement that has not moved only needs
            // saying once.
            //
            // A disabled overlay still has to take down what it left behind, so
            // the condition is "something is on screen that should not be" as
            // much as "something should be on screen that is not".
            let wanted: &[images::Placement] = if app.images_enabled {
                &app.image_placements
            } else {
                &[]
            };
            if !images::unchanged(&app.painted_placements, wanted) {
                // Remembered only on success: a half-written image must be
                // retried on the next frame rather than remembered as drawn.
                if images::paint(terminal.backend_mut(), wanted).is_ok() {
                    app.painted_placements = wanted.to_vec();
                }
            }
        }

        match event::poll(if app.is_animating() {
            ANIMATION_POLL
        } else {
            POLL
        })? {
            // crossterm on some platforms emits both Press and Release for a
            // single key. Acting on Release would double every keystroke.
            true => match event::read()? {
                TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key);
                }
                TermEvent::Paste(text) => handle_paste(&mut app, &text),
                TermEvent::Resize(_, _) => {
                    app.dirty = true;
                    app.force_timeline_redraw = true;
                }
                TermEvent::Mouse(mouse) => handle_mouse(&mut app, mouse),
                _ => {}
            },
            false => {
                // Timed wakeup with no input: take the chance to notice a
                // theme switch, which generates no terminal event. Only when
                // the reader is following the system theme: a pinned built-in
                // must survive `omarchy-theme-set`.
                if app.follows_system_theme()
                    && let Some(theme) = watcher.next_change_nonblocking()
                {
                    app.set_theme(theme);
                }
            }
        }

        // Drained before the draw so a message that arrived during the poll is
        // on screen in the same frame rather than one frame late.
        apply_incoming(&mut app, &client, &incoming);

        // The bottom line goes away on its own. Here rather than in the poll
        // arm so the deadline still runs while the reader is idle: the 250 ms
        // wakeup happens whether or not a key was pressed.
        app.tick_status();

        if let Some(effect) = take_effect(&mut app) {
            // A theme switch is local and daemon-free, so it is handled here
            // rather than through `apply_effect`, which owns the socket.
            if let Effect::SetTheme(slug) = effect {
                apply_theme(&mut app, &slug, &paths);
            } else {
                // Navigation is allowed through: opening a room only moves the
                // selection, and blocking it left the preview stuck on one timeline
                // with a room list that could not be opened. Everything that would
                // change daemon or Matrix state is dropped.
                let local_only = matches!(
                    effect,
                    Effect::None
                        | Effect::FocusComposer
                        | Effect::OpenRoom(_)
                        | Effect::BrowseSpace(_)
                        | Effect::RoomPreview(_)
                );
                if app.read_only && !local_only {
                    // Say so once, on the same line the user is already reading,
                    // rather than letting Enter in the composer look like it sent.
                    // Keyed off a flag, not off the status text: the preview hint
                    // itself contains "aperçu", so matching on that never fired.
                    if !app.read_only_warned {
                        app.read_only_warned = true;
                        app.say("aperçu : rien n'a été envoyé au daemon".to_string());
                    }
                } else {
                    apply_effect(&mut app, effect, &client);
                }
            }
        }

        // Moving past the oldest row asks the daemon for the page before it. A
        // preview never does: there is no session behind it and nothing to page.
        if !app.read_only
            && let Some(room_id) = app.take_older_request()
            && !client.load_history(&room_id, true)
        {
            app.older_failed(&room_id);
        }

        // The draw pass queued any inline image the open room needs. Sent here,
        // after the frame, so the request never sits in the draw path.
        for (mxc_uri, file_name) in std::mem::take(&mut app.image_requests) {
            let sent = client.fetch_media(&mxc_uri, file_name.as_deref());
            trace_media(&format!("request {mxc_uri} sent={sent}"));
        }

        // Reported once per change, not once per pass: an unconditional report
        // is answered by the daemon with a status event, and a status event
        // starts the next pass -- a loop that rewrote status.json several times
        // a second for as long as the TUI ran.
        report_focus(&mut app, &client);
    }

    Ok(())
}

/// Applies everything the IPC thread has produced since the last pass.
fn apply_incoming(app: &mut App, client: &Client, incoming: &std::sync::mpsc::Receiver<Incoming>) {
    while let Ok(item) = incoming.try_recv() {
        match item {
            Incoming::Connected => {
                // The socket being up says nothing about whether the account has
                // synced. The daemon's phase -- carried on the snapshot that
                // always follows -- drives the header, so "connected" never
                // flashes for a session whose initial sync is still running.
                //
                // Focus, though, is per-connection state on the daemon side, so
                // the next pass has to send it again.
                app.last_reported_focus = None;
                // A socket that just came up is the answer to whatever was
                // wrong with it, so the complaint about it is dropped here
                // rather than lingering in red until its own timeout.
                app.clear_complaint();
            }
            Incoming::Disconnected(reason) => {
                // An empty reason means "the socket just came up", which is a
                // separate `Connected` message; a real one explains itself.
                if reason.is_empty() {
                    continue;
                }
                app.last_reported_focus = None;
                app.set_connection(Connection::Offline(reason));
            }
            Incoming::Event(event) => apply_event(app, client, *event),
        }
    }
}

/// Folds one daemon event into the UI.
///
/// Takes the IPC client because one event can require a request back to the
/// daemon: landing on a room with no rows is a case that needs asking about, and
/// threading a request through `App` would put a socket in the middle of the draw
/// code.
fn apply_event(app: &mut App, client: &Client, event: Event) {
    // Matched by reference throughout: the message arm needs both the room id
    // and the message body out of the same event, and binding by value would move
    // the event before the body could be read from it.
    match &event {
        Event::Snapshot(snapshot) => app.apply_snapshot((**snapshot).clone()),
        Event::Status(status) => app.set_status((**status).clone()),
        // The user clicked a room in the bar, so land on it. The daemon has
        // already marked it read; switching panes is what the click was for.
        Event::OpenRoom { room_id } => {
            // Only follow the focus if the room actually exists. An unknown id
            // means the daemon knows a room the snapshot does not -- a status
            // update raced the click, or the room was left -- and claiming
            // focus for a room with no timeline would suppress notifications for
            // a conversation the user cannot see. It would also leave the room
            // list selected one room while the status line says "unknown room".
            if app.select_room(room_id) {
                // Focus follows the selection even when the previous room was
                // already focused: otherwise the daemon would keep suppressing
                // notifications for the room the user just navigated away from.
                app.set_focused_room(Some(room_id.clone()));
                // The click came from the bar, so there is no local Effect to
                // hang a backfill on. Asking here is what makes a bar click land
                // on a conversation rather than on an empty pane.
                if !app.has_history(room_id) && !app.read_only {
                    app.begin_history_load(room_id);
                    let _ = client.load_history(room_id, false);
                }
            }
        }
        // A join the reader asked for, now on the wire. Recorded here as well as
        // when the effect was sent, so a second TUI that did not send the
        // command still shows the same spinner rather than a screen that looks
        // frozen while another window joins.
        Event::Joining { room_or_alias } => {
            app.begin_join(room_or_alias);
        }
        // The join landed: follow the reader into a conversation, but leave a
        // joined space selected where it is rather than opening a timeline.
        Event::Joined {
            room_or_alias,
            room_id,
        } => {
            app.finish_join(room_or_alias);
            let joined_space = app.space_joins_in_progress.remove(room_or_alias)
                || app
                    .status
                    .rooms
                    .iter()
                    .any(|room| room.room_id.as_str() == room_id && room.is_space);
            if !joined_space && app.select_room(room_id) {
                app.set_focused_room(Some(room_id.clone()));
                if !app.has_history(room_id) && !app.read_only {
                    app.begin_history_load(room_id);
                    let _ = client.load_history(room_id, false);
                }
            }
        }
        // The space browser's rooms arrived. Filled in only if the browser for
        // that space is still open: the reader may have closed it, or opened
        // another, while the daemon walked the pages.
        Event::SpaceHierarchy { room_id, rooms } => {
            if app.space_hierarchy(room_id, rooms.clone()) {
                app.dirty = true;
            }
        }
        // The walk failed: shown in the browser itself, in place of the list,
        // because it is the popup's question that went unanswered.
        Event::SpaceHierarchyFailed { room_id, reason } => {
            if app.space_hierarchy_failed(room_id, reason.clone()) {
                app.dirty = true;
            }
        }
        // A preview arrived. Filled in only if the panel for that room is still
        // open: the reader may have backed out to the tree or closed the browser
        // while the server was being asked.
        Event::RoomPreview { room_id, preview } => {
            if app.room_preview(room_id, preview.clone()) {
                app.dirty = true;
            }
        }
        // The preview failed: shown in the panel itself, because it is the
        // panel's question that went unanswered.
        Event::RoomPreviewFailed { room_id, reason } => {
            if app.room_preview_failed(room_id, reason.clone()) {
                app.dirty = true;
            }
        }
        // The join did not land. The alias, not a room id: there is no room, and
        // the reader named the alias, so that is the name they will recognise.
        Event::JoinFailed {
            room_or_alias,
            reason,
        } => {
            app.finish_join(room_or_alias);
            app.space_joins_in_progress.remove(room_or_alias);
            app.complain(format!("could not join {room_or_alias}: {reason}"));
            app.invalidate();
        }
        // A room the reader asked for now exists. Following them into it is the
        // same landing as a join, but a space has no timeline to land on, so it
        // is only announced and left to appear in the sidebar.
        Event::Created {
            room_id,
            name,
            is_space,
        } => {
            app.say(format!("created {name}"));
            if !is_space && app.select_room(room_id) {
                app.set_focused_room(Some(room_id.clone()));
                if !app.has_history(room_id) && !app.read_only {
                    app.begin_history_load(room_id);
                    let _ = client.load_history(room_id, false);
                }
            }
            app.dirty = true;
        }
        Event::CreateFailed { name, reason } => {
            app.complain(format!("could not create {name}: {reason}"));
            app.invalidate();
        }
        Event::Message { room_id, .. } => {
            // New activity in a room the user is not reading must not vanish, but
            // neither should it steal focus or scroll: the room-list badge is the
            // right amount of noise for a background room, and a TUI that yanked
            // the view away mid-sentence would be worse than no update at all.
            if let Some(message) = Message::from_event(&event) {
                app.push_message(message, room_id);
            }
        }
        Event::History { room_id, messages } => {
            let rows = messages
                .iter()
                .map(Message::from_timeline_message)
                .collect();
            app.merge_history(room_id, rows);
        }
        // A page of older messages, prepended to what is already on screen. The
        // cursor stays where the reader left it, at the top of the room.
        Event::HistoryPage {
            room_id,
            messages,
            more,
        } => {
            let rows = messages
                .iter()
                .map(Message::from_timeline_message)
                .collect();
            app.merge_history_page(room_id, rows, *more);
        }
        Event::HistoryPageFailed { room_id, reason } => {
            app.older_page_failed(room_id, reason.clone());
        }
        // The fetch failed. The timeline can never resolve a skeleton on its own,
        // so the reason is kept for the open room to show in its place, with the
        // retry key. A failure for a room whose load already finished is dropped
        // rather than remembered as a stale error.
        Event::HistoryFailed { room_id, reason } => {
            app.history_failed(room_id, reason.clone());
        }
        // The daemon fetched an inline image to a local file. Decoded here,
        // between frames, so the draw path never touches the disk; a failure to
        // decode is remembered by the cache so it is not asked for again.
        Event::MediaReady { mxc_uri, path } => {
            let loaded = app.images.load(mxc_uri, std::path::Path::new(path));
            trace_media(&format!(
                "media-ready {mxc_uri} path={path} loaded={loaded}"
            ));
            if loaded {
                app.invalidate();
            }
        }
        Event::MediaFailed { mxc_uri, reason } => {
            trace_media(&format!("media-failed {mxc_uri} reason={reason}"));
            app.images.mark_failed(mxc_uri);
        }
        // The daemon downloaded the attachment but would not open it: HTML,
        // SVG, an executable or a desktop shortcut. The reader confirms with
        // `:yes` before anything is launched.
        Event::MediaNeedsConfirmation {
            mxc_uri, file_name, ..
        } => {
            trace_media(&format!("media-needs-confirmation {mxc_uri}"));
            app.media_needs_confirmation(mxc_uri.clone(), file_name.clone());
        }
        // Not a row: a reaction has no body and no place in the conversation's
        // order, only on the message it points at. Applying it to the room's
        // row list would add a line reading "👍" as though someone had said it.
        Event::Reaction {
            target_event_id,
            event_id,
            sender,
            key,
            is_own,
            ..
        } => {
            app.apply_reaction(
                target_event_id,
                ui::Reaction {
                    event_id: event_id.clone(),
                    sender: sender.clone(),
                    key: key.clone(),
                    is_own: *is_own,
                },
            );
        }
        // Not a row either: the reader wants the existing line rewritten, and
        // a second line from the same author saying the same thing twice is
        // exactly what rendering an edit as a message produced.
        Event::Edit {
            target_event_id,
            event_id,
            sender,
            body,
            decrypted,
            ..
        } => {
            app.apply_edit(
                target_event_id,
                ui::Edit {
                    event_id: event_id.clone(),
                    sender: sender.clone(),
                    body: body.clone(),
                    decrypted: *decrypted,
                },
            );
        }
        Event::SyncError { message } => {
            // A status line, not a dialog: the daemon losing sync is something the
            // user may want to ignore for a while.
            app.complain(message.clone());
            // With no account behind the TUI, though, the refusal is a dead end
            // rather than a blip -- every session-bound command ends the same
            // way, and the login screen is the only place that leads anywhere.
            // An empty `user_id` is what says "sessionless"; a working session
            // keeps its status line and its room list.
            if app.mode == Mode::Normal && app.status.user_id.is_empty() {
                app.open_login_screen();
            }
            app.invalidate();
        }
        Event::KeyRequest { requester, room_id } => {
            let who = if requester.is_empty() {
                "someone".to_string()
            } else {
                requester.clone()
            };
            let place = room_id.clone().unwrap_or_else(|| "a room".to_string());
            app.say(format!("key request from {who} in {place}"));
            app.invalidate();
        }
        Event::VerificationNeeded {
            user_id,
            transaction_id,
        } => {
            let notice = app.verification.requested(user_id, transaction_id);
            // A request is a question the reader still has to answer, so the line
            // stays until `:accept`, `:cancel`, or a cancellation from the other
            // side replaces it. The default countdown is only a few seconds, which
            // is not enough time to read the notice and type the command.
            app.ask(notice);
            app.invalidate();
        }
        Event::VerificationStarted {
            transaction_id,
            other_user_id,
            other_device_id,
        } => {
            let notice = app
                .verification
                .started(transaction_id, other_user_id, other_device_id);
            app.ask(notice);
            app.invalidate();
        }
        Event::VerificationEmoji {
            transaction_id,
            emoji,
        } => {
            if let Some(notice) = app.verification.emoji(transaction_id, emoji) {
                // The emoji are the thing the reader must compare against the
                // other device, so the line has to outlive a glance: it stays
                // until `:confirm` or a cancellation.
                app.ask(notice);
                app.invalidate();
            }
        }
        Event::VerificationDone { transaction_id } => {
            if let Some(notice) = app.verification.done(transaction_id) {
                app.say(notice);
                app.invalidate();
            }
        }
        Event::VerificationCancelled {
            transaction_id,
            reason,
        } => {
            if let Some(notice) = app.verification.cancelled(transaction_id, reason) {
                app.say(notice);
                app.invalidate();
            }
        }
        Event::RecoveryStatus {
            enabled,
            backup_on_server,
        } => {
            let notice = app.recovery.status(*enabled, *backup_on_server);
            // Keep it visible long enough to read.
            app.ask(notice);
            app.invalidate();
        }
        Event::RecoveryKey { key } => {
            // The key is put straight on screen and the notice beside it; the
            // overlay is the only place it will ever exist.
            let notice = app.recovery.key_ready(key.clone());
            app.say(notice);
            app.invalidate();
        }
        Event::RecoveryDone { message } => {
            let notice = app.recovery.done(message);
            app.say(notice);
            app.invalidate();
        }
        Event::RecoveryFailed { reason } => {
            let notice = app.recovery.failed(reason);
            // Errors should remain readable.
            app.complain(notice);
            app.invalidate();
        }
        Event::CrossSigningDone { message } => {
            app.say(message.clone());
            app.invalidate();
        }
        Event::CrossSigningFailed { reason } => {
            app.say(format!("cross-signing: {reason}"));
            app.invalidate();
        }
        // A heartbeat carries no information, so there is nothing to redraw.
        Event::Heartbeat => {}
    }

    // A fresh attach lands on a room, but a snapshot carries the room list and
    // not the conversation, so the room on screen arrives empty. Fetch it here,
    // once: `j`/`k` after the landing only preview, and `Enter` is what opens a
    // room the reader has moved to.
    if let Some(room_id) = app.take_landing_load() {
        let _ = client.load_history(&room_id, false);
    }

    // Landing on a room the daemon opened for us has to report focus too, or the
    // daemon would keep treating it as unread while the user reads it. Only on the
    // first landing: an already-focused room must not be re-reported, and a room
    // the user is not looking at must not be claimed as focused.
    if app.focused_room.is_none()
        && app.pane == Pane::Timeline
        && let Some(room) = app.selected()
    {
        app.set_focused_room(Some(room.room_id.clone()));
    }
}

fn take_effect(app: &mut App) -> Option<Effect> {
    std::mem::take(&mut app.pending)
}

/// Applies a theme choice: repaints, remembers it, and saves it to the config.
///
/// Nothing goes over the socket. A theme is the reader's own view of the window,
/// so a preview or an offline session can switch one too. A save failure is
/// reported but does not undo the switch: the reader keeps the theme they picked.
fn apply_theme(app: &mut App, choice: &str, paths: &Paths) {
    let loaded = load_choice(choice, paths);
    app.set_theme(loaded.theme);
    app.theme_choice = choice.to_string();
    match aura_core::config::save_theme(choice) {
        Ok(()) => app.say(format!("theme: {choice}")),
        Err(error) => {
            tracing::warn!(%error, "could not save the theme choice");
            app.complain(format!("theme applied, but not saved: {error}"));
        }
    }
    app.invalidate();
}

fn apply_effect(app: &mut App, effect: Effect, client: &Client) {
    match effect {
        Effect::None => {}
        Effect::OpenRoom(room_id) => {
            if app
                .status
                .rooms
                .iter()
                .any(|room| room.room_id == room_id && room.is_space)
            {
                return;
            }
            // The daemon is told first: opening a room means the user is reading
            // it, and unread state belongs to the daemon rather than to this view.
            // Optimistically moving the selection first would show a room the
            // daemon had not confirmed, which is how a TUI ends up reading the
            // wrong conversation.
            //
            // In the preview there is no daemon state to change, so the local
            // half of the effect still runs: browsing has to work to be worth
            // looking at.
            if !app.read_only && !client.open_room(&room_id) {
                unreachable_daemon(app, "open room");
                return;
            }
            let empty = !app.has_history(&room_id);
            app.select_room(&room_id);
            app.set_focused_room(Some(room_id.clone()));

            // Only for a room with nothing on screen. Re-fetching a room that is
            // already showing fifty messages would be traffic for no visible gain,
            // and on a large room the user switches between, it would be the
            // slowest thing in the app.
            if empty && !app.read_only {
                app.begin_history_load(&room_id);
                let _ = client.load_history(&room_id, false);
            }
        }
        Effect::MarkRead(room_id) => {
            if !client.mark_read(&room_id) {
                unreachable_daemon(app, "mark read");
            }
        }
        Effect::Send { room_id, body } => {
            if !client.send_message(&room_id, &body) {
                unreachable_daemon(app, "send message");
            }
        }
        Effect::Join(room_or_alias) => {
            // The pending row and the status line are the feedback now, not a
            // status message with a countdown: the join is a network call that
            // can take a moment, and both of them stay up until the daemon says
            // how it went. Recorded before the send so a failure to reach the
            // daemon still cancels the row it created.
            app.begin_join(&room_or_alias);
            if !client.join_room(&room_or_alias) {
                app.finish_join(&room_or_alias);
                unreachable_daemon(app, "join room");
            }
        }
        Effect::JoinSpace(room_id) => {
            app.space_joins_in_progress.insert(room_id.clone());
            app.begin_join(&room_id);
            if !client.join_room(&room_id) {
                app.finish_join(&room_id);
                app.space_joins_in_progress.remove(&room_id);
                unreachable_daemon(app, "join space");
            }
        }
        Effect::CancelJoin(aliases) => {
            // Best effort: if the daemon is gone there is no join to cancel
            // either, and the row is already off the screen.
            for alias in aliases {
                app.space_joins_in_progress.remove(&alias);
                if !client.cancel_join(&alias) {
                    unreachable_daemon(app, "cancel join");
                }
            }
        }
        Effect::BrowseSpace(room_id) => {
            // The preview has no daemon to ask, so the browser is spared a
            // spinner that would never stop and told why instead.
            if app.read_only {
                app.space_hierarchy_failed(&room_id, "space browsing needs the daemon".to_string());
            } else if !client.space_hierarchy(&room_id) {
                unreachable_daemon(app, "space hierarchy");
            }
        }
        Effect::RoomPreview(room_id) => {
            // Same as browsing: the panel is told why rather than left spinning.
            if app.read_only {
                app.room_preview_failed(&room_id, "room preview needs the daemon".to_string());
            } else if !client.room_preview(&room_id) {
                app.room_preview_failed(&room_id, "daemon unreachable".to_string());
                unreachable_daemon(app, "room preview");
            }
        }
        Effect::Leave {
            room_id,
            name,
            forget,
        } => {
            app.say(if forget {
                format!("leaving and forgetting {name}…")
            } else {
                format!("leaving {name}…")
            });
            app.dirty = true;
            if !client.leave_room(&room_id, forget) {
                unreachable_daemon(app, "leave room");
            }
        }
        Effect::CreateRoom(request) => {
            // The status line names what is being made rather than a bare
            // "creating…": the reader asked for a room or a space, and the
            // daemon answers with an event that carries the name back.
            app.say(format!("creating {}…", request.name));
            app.dirty = true;
            if !client.create_room(&request) {
                app.say(format!(
                    "{} could not be created: daemon unreachable",
                    request.name
                ));
                app.dirty = true;
                unreachable_daemon(app, "create room");
            }
        }
        Effect::Invite { room_id, user_id } => {
            app.say(format!("inviting {user_id}…"));
            app.dirty = true;
            if !client.invite(&room_id, &user_id) {
                unreachable_daemon(app, "invite user");
            }
        }
        Effect::Link {
            index,
            url,
            domain,
            copy,
        } => {
            let _ = index;
            if copy {
                match copy_to_clipboard(&url) {
                    Ok(()) => {
                        app.say(format!("address copied: {domain}"));
                    }
                    Err(reason) => {
                        app.complain(format!("copy failed: {reason}"));
                    }
                }
                app.dirty = true;
            }
            match crate::links::open(&url, &app.link_options.opener) {
                Ok(()) => {
                    // The warning the action raised is kept: the reader should
                    // still see that a label did not match its destination after
                    // the thing opened, not least because it is the only trace
                    // left of what they clicked. A kept warning stays a warning
                    // -- the tone, and its deadline, are carried across rather
                    // than a success repainting a complaint green.
                    app.keep_warning(format!("opened {domain}"));
                }
                Err(error) => {
                    app.complain(format!("{error}"));
                }
            }
            app.dirty = true;
        }
        Effect::CopyText(text) => {
            match copy_to_clipboard(&text) {
                // The model already named what it copied; only a failure has
                // something the reader does not know yet.
                Ok(()) => {}
                Err(reason) => app.complain(format!("copy failed: {reason}")),
            }
            app.dirty = true;
        }
        Effect::PasteClipboard => match read_from_clipboard() {
            Ok(text) => {
                app.insert_pasted(&sanitize_paste(&text, true));
            }
            Err(reason) => {
                app.complain(format!("paste failed: {reason}"));
                app.dirty = true;
            }
        },
        Effect::React {
            room_id,
            target_event_id,
            key,
        } => {
            if !client.react(&room_id, &target_event_id, &key) {
                unreachable_daemon(app, "react");
            }
        }
        Effect::Redact { room_id, event_id } => {
            if !client.redact(&room_id, &event_id) {
                unreachable_daemon(app, "redact");
            }
        }
        Effect::Edit {
            room_id,
            event_id,
            new_body,
        } => {
            if !client.edit_message(&room_id, &event_id, &new_body) {
                unreachable_daemon(app, "edit message");
            }
        }
        Effect::Reply {
            room_id,
            target_event_id,
            body,
            thread,
        } => {
            if !client.reply(&room_id, &target_event_id, &body, thread) {
                unreachable_daemon(app, "reply");
            }
        }
        Effect::OpenMedia {
            mxc_uri,
            file_name,
            force,
        } => {
            if !client.open_media(&mxc_uri, file_name.as_deref(), force) {
                unreachable_daemon(app, "open attachment");
            } else {
                app.say("opening attachment…".to_string());
            }
        }
        Effect::Resync => {
            if !client.resync() {
                unreachable_daemon(app, "resync");
            }
        }
        Effect::Relogin => {
            if !client.relogin() {
                unreachable_daemon(app, "re-authenticate");
            }
        }
        Effect::Logout => {
            if !client.logout() {
                unreachable_daemon(app, "log out");
                return;
            }
            // Optimistic: the daemon answers with the logged-out status within
            // a moment, and the login screen is where a logout leads no matter
            // what -- waiting for the broadcast to prove it would leave the
            // user looking at an account that is already gone.
            app.open_login_screen();
        }
        Effect::Login { user, password } => {
            if !client.login(&user, &password) {
                unreachable_daemon(app, "log in");
            }
        }
        Effect::StartVerification(user_id) => {
            app.say(format!("requesting verification from {user_id}…"));
            app.dirty = true;
            if !client.start_verification(&user_id) {
                unreachable_daemon(app, "start verification");
            }
        }
        Effect::AcceptVerification {
            user_id,
            transaction_id,
        } => {
            if !client.accept_verification(&user_id, &transaction_id) {
                unreachable_daemon(app, "accept verification");
            }
        }
        Effect::ConfirmVerification {
            user_id,
            transaction_id,
        } => {
            if !client.confirm_verification(&user_id, &transaction_id) {
                unreachable_daemon(app, "confirm verification");
            }
        }
        Effect::CancelVerification {
            user_id,
            transaction_id,
        } => {
            if !client.cancel_verification(&user_id, &transaction_id) {
                unreachable_daemon(app, "cancel verification");
            }
        }
        Effect::FocusComposer => app.focus_composer = true,
        // Handled by `apply_theme` in the event loop, before this is reached:
        // a theme switch never crosses the socket.
        Effect::SetTheme(_) => {}
        Effect::RecoveryStatus => {
            app.say("checking recovery…".to_string());
            if !client.recovery_status() {
                unreachable_daemon(app, "recovery status");
            }
        }
        Effect::RecoveryEnable { passphrase } => {
            app.say("setting up recovery…".to_string());
            if !client.recovery_enable(passphrase.as_deref()) {
                unreachable_daemon(app, "enable recovery");
            }
        }
        Effect::RecoveryRecover { key } => {
            app.say("recovering…".to_string());
            if !client.recovery_recover(&key) {
                unreachable_daemon(app, "recover");
            }
        }
        Effect::BootstrapCrossSigning { password } => {
            app.say("setting up cross-signing…".to_string());
            if !client.bootstrap_cross_signing(password.as_deref()) {
                unreachable_daemon(app, "bootstrap cross-signing");
            }
        }
        Effect::ResetIdentity { password } => {
            app.say("resetting identity…".to_string());
            if !client.reset_identity(&password) {
                unreachable_daemon(app, "reset identity");
            }
        }
    }
}

/// Puts `text` on the clipboard, through whatever the desktop offers.
///
/// OSC 52 first: it works over ssh and needs no helper. A terminal that does not
/// implement it answers with nothing at all, so the helper programs are tried
/// next, and the reader is told what happened either way -- a copy that silently
/// fails is indistinguishable from a copy that worked, and the address is gone.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write as _;
    // OSC 52: the terminal puts the base64 of the payload on the clipboard.
    // Written straight to the terminal, bypassing ratatui's frame entirely.
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    write!(out, "\u{1b}]52;c;{encoded}\u{7}").map_err(|error| error.to_string())?;
    out.flush().map_err(|error| error.to_string())?;

    for program in ["xclip", "wl-copy"] {
        if std::process::Command::new(program)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .and_then(|mut child| {
                std::io::Write::write_all(
                    child.stdin.as_mut().expect("stdin was piped"),
                    text.as_bytes(),
                )
                .and_then(|()| child.wait())
            })
            .is_ok()
        {
            return Ok(());
        }
    }
    Ok(())
}

/// Reads the system clipboard, through whatever the desktop offers.
///
/// The mirror of [`copy_to_clipboard`]: `wl-paste` for Wayland, `xclip` for
/// X11, tried in that order and without a shell. OSC 52 is deliberately absent
/// -- it writes the clipboard, but reading it back is a terminal-specific reply
/// crossterm has no synchronous call for. An empty string is the reader's own
/// empty clipboard, not a failure; a helper missing from an otherwise present
/// desktop falls through to the next one.
fn read_from_clipboard() -> Result<String, String> {
    let mut last_error = "no clipboard helper found (tried wl-paste, xclip)".to_string();
    for (program, args) in [
        ("wl-paste", &["--no-newline"][..]),
        ("xclip", &["-selection", "clipboard", "-o"][..]),
    ] {
        match std::process::Command::new(program).args(args).output() {
            Ok(output) if output.status.success() => {
                return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            Ok(_) => last_error = format!("{program} exited with an error"),
            Err(error) => last_error = format!("{program}: {error}"),
        }
    }
    Err(last_error)
}

/// Explains a failed send in the status line instead of failing silently.
///
/// A silent no-op here is the worst option: the user pressed a key, nothing
/// happened, and there is no way to tell a bug from a daemon that is restarting.
fn unreachable_daemon(app: &mut App, action: &str) {
    app.complain(format!("daemon unreachable: cannot {action}"));
    app.invalidate();
}

/// Tells the daemon which room is on screen.
///
/// The TUI owns the terminal, so being open *is* being visible; there is no
/// separate notion of focus to infer. The daemon uses this to suppress toasts
/// for the room the user is already reading, so a stale value would silence a
/// notification the user is waiting for.
fn report_focus(app: &mut App, client: &Client) {
    if app.should_quit || app.read_only {
        // See `App::read_only`: a focus report tells the daemon to stop
        // notifying about this room, which a preview window must not do.
        return;
    }
    if app.last_reported_focus.as_ref() == Some(&app.focused_room) {
        // Already known daemon-side; re-announcing it would only wake the
        // publisher (see `App::last_reported_focus`).
        return;
    }
    // A failed send leaves the remembered value untouched, so the next pass
    // tries again -- which is what makes a reconnect re-report the focus the
    // daemon lost when the socket dropped.
    if client.report_focus(app.focused_room.as_deref(), true) {
        app.last_reported_focus = Some(app.focused_room.clone());
    }
}

/// Applies a mouse event: dragging a divider resizes a pane, and the wheel
/// scrolls the way the arrow keys do.
///
/// The divider columns are the ones the last draw recorded, so a click is only
/// ever grabbable where a seam is actually on screen.
fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    // Every handled event can change what is on screen -- a drag moves a divider,
    // the wheel scrolls -- so the frame is marked once here, not in each arm.
    app.dirty = true;
    let on = |divider: Option<u16>| divider.is_some_and(|x| x.abs_diff(mouse.column) <= 1);

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // The info pane is checked first: it sits further right, so a click
            // there can never be meant for the room list's seam.
            app.dragging = if on(app.info_divider) {
                Some(Divider::Info)
            } else if on(app.sidebar_divider) {
                Some(Divider::Sidebar)
            } else {
                None
            };
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(divider) = app.dragging {
                app.drag_divider(divider, mouse.column);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.dragging = None;
        }
        // The wheel acts on the pane under the pointer, not the focused one:
        // over the room list it moves the selection, over the timeline it walks
        // the messages. The info pane is a static card with nothing to scroll,
        // so the wheel over it does nothing rather than jumping the focus.
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let step = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                -1
            } else {
                1
            };
            let column = mouse.column;
            if app.sidebar_divider.is_some_and(|x| column < x) {
                app.move_selection(step);
            } else if !app.info_divider.is_some_and(|x| column >= x) {
                app.move_cursor(step);
            }
        }
        _ => {}
    }
}

/// Maps a crossterm key to an [`Action`] and applies it.
fn handle_key(app: &mut App, key: KeyEvent) {
    // Ctrl-c always quits, in every mode, without waiting for a keymap lookup.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        app.dirty = true;
        return;
    }

    let translated = translate(&key);
    let Some(translated) = translated else { return };

    // The recovery key is shown once and cannot be recovered if it is scrolled
    // away, so while it is on screen the first keypress only dismisses it. The
    // key that dismisses it does nothing else.
    if app.recovery.key().is_some() {
        app.recovery.dismiss();
        app.say("recovery key hidden".to_string());
        app.dirty = true;
        return;
    }

    // The theme picker owns j/k, the arrows, Enter and Esc while it is open. A
    // key that is not its own dismisses it and is then handled as itself, so the
    // overlay never traps the reader.
    if app.theme_picker.is_some() {
        if ui::theme_picker_key(app, &translated) {
            app.dirty = true;
            return;
        }
        app.theme_picker = None;
        app.dirty = true;
    }

    // The help popup closes on Esc. Esc is the overlay "leave this screen" key
    // and has no Normal-mode binding -- it is handled per-overlay, the way the
    // login screen catches it -- so it is intercepted here. The popup's other
    // keys (j/k, PageUp/Down, q, ?) are real bindings and reach `act`, which
    // routes them to the popup while it is up.
    //
    // While the palette filter is open, Esc means "clear the filter" rather
    // than "close the popup", so it is routed to `act` in that one case. The
    // arrow keys are handled here too: they are unbound in Normal mode, and the
    // filter's text slot would otherwise swallow them as nothing.
    if app.show_help && app.help_filter_mode {
        match &translated {
            crate::keymap::Key::Named(name) if name == "esc" => {
                app.act(crate::keymap::Action::Esc);
                return;
            }
            crate::keymap::Key::Named(name) if name == "up" => {
                app.act(crate::keymap::Action::Up);
                return;
            }
            crate::keymap::Key::Named(name) if name == "down" => {
                app.act(crate::keymap::Action::Down);
                return;
            }
            _ => {}
        }
    }
    if app.show_help && matches!(&translated, crate::keymap::Key::Named(name) if name == "esc") {
        app.show_help = false;
        app.dirty = true;
        return;
    }

    // A two-key sequence: `g` waits one keypress for the rest, so `gg` reaches
    // the top and `gx`/`gy` the link verbs without the keymap growing a
    // multi-key parser. The wait is always one key long, and any key that is
    // not the second half is handled as itself.
    // The link list owns the keys that answer it, and only those: a digit
    // jumps straight to a link, and a key that is not one of its own dismisses
    // it and is then handled as itself. A reader who reached for the wrong key
    // is answering a question, not trapped by one.
    if app.link_picker.is_some() {
        // Which keys answer the list: a digit settles on one link, `j`/`k` walk
        // it, Enter settles on the cursor and Escape leaves. Everything else
        // closes the list first and is then handled as the keypress it was, so a
        // reader who reached for the wrong key is answering a question rather
        // than trapped by one.
        let answers_list = match &translated {
            crate::keymap::Key::Char('j' | 'k') => true,
            crate::keymap::Key::Named(name) => {
                matches!(name.as_str(), "down" | "up" | "enter" | "esc")
            }
            crate::keymap::Key::Char(_) => false,
            crate::keymap::Key::Modified { .. } => false,
        };
        if let crate::keymap::Key::Char(digit @ '1'..='9') = &translated {
            let index = digit.to_digit(10).unwrap_or(1) as usize - 1;
            app.pending = Some(app.resolve_link_picker(index));
            app.dirty = true;
            return;
        }
        if !answers_list {
            app.link_picker = None;
            app.dirty = true;
        }
    }

    if app.mode == Mode::Normal && app.pending_prefix == Some('g') {
        app.pending_prefix = None;
        if let crate::keymap::Key::Char(next) = &translated {
            let combined = crate::keymap::Key::parse(&format!("g{next}"));
            if let Some(action) = combined.and_then(|key| app.keymap.lookup(app.mode, &key)) {
                app.act(action);
                return;
            }
        }
    }
    if app.mode == Mode::Normal && matches!(translated, crate::keymap::Key::Char('g')) {
        app.pending_prefix = Some('g');
        return;
    }

    if app.mode == Mode::Login {
        match &translated {
            crate::keymap::Key::Named(n) if n == "tab" => {
                app.login_focus = match app.login_focus {
                    ui::LoginFocus::User => ui::LoginFocus::Pass,
                    ui::LoginFocus::Pass => ui::LoginFocus::User,
                };
                app.dirty = true;
                return;
            }
            crate::keymap::Key::Named(n) if n == "backtab" => {
                app.login_focus = match app.login_focus {
                    ui::LoginFocus::User => ui::LoginFocus::Pass,
                    ui::LoginFocus::Pass => ui::LoginFocus::User,
                };
                app.dirty = true;
                return;
            }
            crate::keymap::Key::Named(n) if n == "enter" => {
                let user = app.login_user.trim().to_string();
                let pass = app.login_pass.clone();
                if !user.is_empty() && !pass.is_empty() {
                    app.pending = Some(ui::Effect::Login {
                        user,
                        password: pass,
                    });
                    // The form has done its job. Leaving the popup up after
                    // Enter would look like the keystroke was ignored, and the
                    // password has no business sitting in memory once it has
                    // been handed to the daemon. An empty field keeps the popup
                    // open instead: there was nothing to submit. The cursor goes
                    // with it -- it is a byte index into text that no longer
                    // exists, and the next insert would slice mid-string.
                    app.login_pass.clear();
                    app.login_pass_cursor = 0;
                    app.mode = Mode::Normal;
                    app.dirty = true;
                }
                return;
            }
            crate::keymap::Key::Modified { modifier, key } if modifier == "ctrl" && key == "o" => {
                // Help a reader who has no Matrix account yet: open the
                // registration page for the configured homeserver in the
                // system browser. Never automatic, never blocking login.
                let url = crate::ui::login::signup_url(&app.homeserver);
                match crate::links::open(&url, &app.link_options.opener) {
                    Ok(()) => app.say(match aura_core::i18n::system_lang() {
                        aura_core::i18n::Lang::Fr => {
                            format!("ouverture du navigateur pour créer un compte : {url}")
                        }
                        _ => format!("opening browser to create an account: {url}"),
                    }),
                    Err(err) => app.complain(match aura_core::i18n::system_lang() {
                        aura_core::i18n::Lang::Fr => format!(
                            "impossible d'ouvrir le navigateur ({err}). Crée un compte ici : {url}"
                        ),
                        _ => format!("could not open browser ({err}). Create an account at: {url}"),
                    }),
                }
                app.dirty = true;
                return;
            }
            crate::keymap::Key::Named(n) if n == "esc" => {
                // The password typed so far is discarded, not kept for the
                // next attempt: Esc means "I am not doing this right now".
                // The cursor follows the text it was counting into.
                app.login_pass.clear();
                app.login_pass_cursor = 0;
                app.mode = Mode::Normal;
                app.dirty = true;
                return;
            }
            _ => {}
        }
        if handle_text_entry(app, &translated) {
            app.dirty = true;
        }
        return;
    }

    // The create dialog owns its keys while it is up. The parent picker, when
    // open, takes j/k and the arrows to walk the spaces and Enter to take one;
    // Esc backs out to the form, not out of the dialog. On the form itself, Tab
    // walks the fields, Enter flips the toggle or opens the picker or submits,
    // Esc abandons the whole creation, and anything else is text for the field
    // under focus (through the shared editor, which ignores the toggle and the
    // picker).
    if app.mode == Mode::Create {
        let picker_open = app
            .create
            .as_ref()
            .is_some_and(|form| form.picker.is_some());
        if picker_open {
            let mut changed = true;
            match &translated {
                crate::keymap::Key::Char('j') => {
                    if let Some(picker) = app.create.as_mut().and_then(|form| form.picker.as_mut())
                    {
                        picker.move_by(1);
                    }
                }
                crate::keymap::Key::Char('k') => {
                    if let Some(picker) = app.create.as_mut().and_then(|form| form.picker.as_mut())
                    {
                        picker.move_by(-1);
                    }
                }
                crate::keymap::Key::Named(n) if n == "down" => {
                    if let Some(picker) = app.create.as_mut().and_then(|form| form.picker.as_mut())
                    {
                        picker.move_by(1);
                    }
                }
                crate::keymap::Key::Named(n) if n == "up" => {
                    if let Some(picker) = app.create.as_mut().and_then(|form| form.picker.as_mut())
                    {
                        picker.move_by(-1);
                    }
                }
                crate::keymap::Key::Named(n) if n == "enter" => {
                    app.choose_parent();
                }
                crate::keymap::Key::Named(n) if n == "esc" => {
                    // Back to the form, the field it was on, and the parent it
                    // had: Esc here is one step out, not the whole way.
                    if let Some(form) = app.create.as_mut() {
                        form.picker = None;
                    }
                }
                _ => {
                    changed = false;
                }
            }
            if changed {
                app.dirty = true;
            }
            return;
        }

        match &translated {
            crate::keymap::Key::Named(n) if n == "tab" => {
                if let Some(form) = app.create.as_mut() {
                    form.move_focus(true);
                    app.dirty = true;
                }
            }
            crate::keymap::Key::Named(n) if n == "backtab" => {
                if let Some(form) = app.create.as_mut() {
                    form.move_focus(false);
                    app.dirty = true;
                }
            }
            crate::keymap::Key::Named(n) if n == "enter" => {
                match app.create.as_ref().map(|f| f.focus) {
                    Some(ui::CreateFocus::Visibility) => {
                        if let Some(form) = app.create.as_mut() {
                            form.toggle_visibility();
                            app.dirty = true;
                        }
                    }
                    Some(ui::CreateFocus::Parent) => {
                        app.open_parent_picker();
                        app.dirty = true;
                    }
                    _ => {
                        if let Some(request) = app.submit_create() {
                            app.pending = Some(ui::Effect::CreateRoom(request));
                        }
                        app.dirty = true;
                    }
                }
            }
            crate::keymap::Key::Named(n) if n == "esc" => {
                // Abandon the creation: nothing is sent, the dialog closes, and
                // the reader is back in the room they were reading.
                app.create = None;
                app.mode = Mode::Normal;
                app.dirty = true;
            }
            _ => {
                if handle_text_entry(app, &translated) {
                    app.dirty = true;
                }
            }
        }
        return;
    }

    // Search prompt uses a dedicated mode/keymap, but keep text entry first so
    // typing stays natural.
    if app.mode == Mode::Search && app.search.is_some() {
        if handle_text_entry(app, &translated) {
            app.dirty = true;
            return;
        }
    }

    // Text entry is checked before the keymap, so typing a literal character
    // inserts text instead of triggering the binding for that character.
    // Esc, Enter and composer-bound Ctrl combos reach the keymap.
    if handle_text_entry(app, &translated) {
        app.dirty = true;
        return;
    }

    // First-sync welcome screen: q quits, r retries the sync.
    // Don't intercept keys while a text prompt/composer is active.
    if app.show_first_sync_banner
        && !matches!(
            app.mode,
            Mode::Insert | Mode::Search | Mode::Command | Mode::Login | Mode::Create
        )
        && !app.show_help
    {
        match &translated {
            crate::keymap::Key::Char('q') => {
                app.should_quit = true;
                app.dirty = true;
                return;
            }
            crate::keymap::Key::Char('r') => {
                app.pending = Some(ui::Effect::Resync);
                app.dirty = true;
                return;
            }
            _ => {}
        }
    }

    if let Some(action) = app.keymap.lookup(app.mode, &translated) {
        let effect = app.act(action);
        app.pending = Some(effect);
        app.dirty = true;
    }
}

/// Which buffer a keystroke goes to.
///
/// An open `/` search wins over an open `:` command line, because opening a
/// command line replaces the search prompt anyway.
enum TextSlot {
    Search,
    Command,
    Composer,
    LoginUser,
    LoginPass,
    HelpFilter,
    Create,
}

fn active_text_slot(app: &App) -> Option<TextSlot> {
    // The palette filter is the topmost modal: while it is open every ordinary
    // character is filter text, not a binding.
    if app.show_help && app.help_filter_mode {
        return Some(TextSlot::HelpFilter);
    }
    if app.mode == Mode::Search && app.search.is_some() {
        return Some(TextSlot::Search);
    }
    if app.mode == Mode::Command && app.command_line.is_some() {
        return Some(TextSlot::Command);
    }
    if app.mode == Mode::Login {
        return match app.login_focus {
            ui::LoginFocus::User => Some(TextSlot::LoginUser),
            ui::LoginFocus::Pass => Some(TextSlot::LoginPass),
        };
    }
    // The create dialog takes text only in its text fields, and only while the
    // parent picker is closed: on the toggle or the space field, or over the
    // picker, there is no buffer to type into.
    if app.mode == Mode::Create {
        let form = app.create.as_ref()?;
        if form.picker.is_none() && form.focus.is_text() {
            return Some(TextSlot::Create);
        }
        return None;
    }
    if app.mode == Mode::Insert && app.pane == ui::Pane::Composer {
        return Some(TextSlot::Composer);
    }
    None
}

/// Applies a keystroke to the active text buffer. Returns whether it was eaten.
fn handle_text_entry(app: &mut App, key: &Key) -> bool {
    let Some(slot) = active_text_slot(app) else {
        return false;
    };

    // The composer keeps an undo stack, and every edit gets one snapshot taken
    // before it. Only an edit that will change something is recorded: a
    // backspace at the start of the draft has nothing to take back, and
    // snapshotting it would spend an undo on a no-op. Probed here, before the
    // mutable borrows below, since `note_composer_edit` needs the whole app.
    if matches!(slot, TextSlot::Composer) {
        let edits = match key {
            Key::Char(_) => true,
            Key::Named(name) if name == "backspace" => app.composer_cursor > 0,
            _ => false,
        };
        if edits {
            app.note_composer_edit();
        }
    }

    let (text, cursor) = match slot {
        TextSlot::Search => (
            app.search.as_mut().expect("slot implies an open search"),
            &mut app.search_cursor,
        ),
        TextSlot::Command => (
            app.command_line
                .as_mut()
                .expect("slot implies an open command line"),
            &mut app.command_cursor,
        ),
        TextSlot::Composer => (&mut app.composer, &mut app.composer_cursor),
        TextSlot::LoginUser => (&mut app.login_user, &mut app.login_user_cursor),
        TextSlot::LoginPass => (&mut app.login_pass, &mut app.login_pass_cursor),
        TextSlot::HelpFilter => (&mut app.help_filter, &mut app.help_filter_cursor),
        TextSlot::Create => {
            let form = app.create.as_mut().expect("slot implies an open dialog");
            let focus = form.focus;
            form.text_mut(focus).expect("slot implies a text field")
        }
    };

    let is_composer = matches!(slot, TextSlot::Composer);
    let eaten = match key {
        Key::Char(c) => {
            text.insert(*cursor, *c);
            *cursor += c.len_utf8();
            true
        }
        Key::Named(name) if name == "backspace" => {
            if *cursor > 0 {
                // Step back one char, not one byte: slicing mid-character would
                // panic.
                let previous = text[..*cursor]
                    .char_indices()
                    .next_back()
                    .map(|(index, _)| index)
                    .unwrap_or(0);
                text.remove(previous);
                *cursor = previous;
            }
            true
        }
        Key::Named(name) if !is_composer && name == "delete" => {
            let at = (*cursor).min(text.len());
            if at < text.len() {
                text.remove(at);
            }
            true
        }
        Key::Named(name) if !is_composer && name == "left" => {
            let at = (*cursor).min(text.len());
            if at > 0 {
                *cursor = text[..at]
                    .char_indices()
                    .next_back()
                    .map(|(index, _)| index)
                    .unwrap_or(0);
            }
            true
        }
        Key::Named(name) if !is_composer && name == "right" => {
            let at = (*cursor).min(text.len());
            if let Some(ch) = text[at..].chars().next() {
                *cursor = at + ch.len_utf8();
            }
            true
        }
        Key::Named(name) if !is_composer && name == "home" => {
            *cursor = 0;
            true
        }
        Key::Named(name) if !is_composer && name == "end" => {
            *cursor = text.len();
            true
        }
        Key::Modified { modifier, key } if !is_composer && modifier == "ctrl" && key == "u" => {
            let at = (*cursor).min(text.len());
            text.drain(..at);
            *cursor = 0;
            true
        }
        Key::Modified { modifier, key } if !is_composer && modifier == "ctrl" && key == "w" => {
            let at = (*cursor).min(text.len());
            let mut start = at;
            let mut chars = text[..at].char_indices().rev().peekable();
            while let Some(&(index, ch)) = chars.peek() {
                if ch == ' ' || ch == '\t' {
                    start = index;
                    chars.next();
                } else {
                    break;
                }
            }
            while let Some(&(index, ch)) = chars.peek() {
                if ch == ' ' || ch == '\t' {
                    break;
                }
                start = index;
                chars.next();
            }
            text.replace_range(start..at, "");
            *cursor = start;
            true
        }
        _ => false,
    };

    // Both prompts have a listener: every edit re-filters the suggestions
    // under them, so the list tracks what is typed instead of lagging a
    // keystroke behind. Keys that were not edits (the arrows, Tab) fall through
    // to the keymap untouched.
    if eaten {
        match slot {
            TextSlot::Command => {
                let line = app.command_line.clone().unwrap_or_default();
                app.autocomplete.update_input(&line, app.command_cursor);
            }
            TextSlot::Search => {
                let query = app.search.clone().unwrap_or_default();
                app.autocomplete.update_input(&query, app.search_cursor);
            }
            // Every edit re-filters the action list, and the selection snaps
            // back to the top so the best match is the one under the cursor.
            TextSlot::HelpFilter => {
                app.help_selected = 0;
            }
            _ => {}
        }
    }
    eaten
}

/// Cleans pasted text for the buffer it is bound for.
///
/// A paste is not keystrokes: the terminal hands over whatever was copied,
/// control bytes and all, and those must not reach the drawing as escape
/// sequences. Carriage returns become newlines (a CRLF is one break, not two),
/// every other control character is dropped, and tabs survive. `multiline`
/// keeps the newlines -- the composer is multi-line -- while the one-line
/// prompts flatten each break to a single space.
fn sanitize_paste(text: &str, multiline: bool) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\n' if multiline => out.push('\n'),
            '\n' => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            '\t' => out.push('\t'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Applies a bracketed-paste event to whatever buffer owns the keys.
///
/// The whole block is one edit rather than a keystroke per character, which is
/// the point of bracketed paste: without it a three-line paste into the
/// composer would arrive as three Enters and send the message line by line. The
/// composer takes newlines as they came; the one-line prompts flatten them. With
/// no prompt open the paste goes to the composer and opens it, the way `p`
/// does -- a reader who pastes text is usually starting a message.
/// Returns true when a modal or overlay currently owns focus, so a stray
/// bracketed paste does not leak into the composer behind it.
fn modal_blocks_composer_paste(app: &App) -> bool {
    app.mode == Mode::Create
        || app.mode == Mode::Login
        || app.mode == Mode::Command
        || app.show_help
        || app.theme_picker.is_some()
        || app.link_picker.is_some()
        || app.space_browser.is_some()
        || app.recovery.key().is_some()
}

fn handle_paste(app: &mut App, text: &str) {
    let slot = active_text_slot(app);
    if slot.is_none() && modal_blocks_composer_paste(app) {
        return;
    }
    if matches!(slot.as_ref(), None | Some(TextSlot::Composer)) {
        let cleaned = sanitize_paste(text, true);
        if !cleaned.is_empty() {
            app.insert_pasted(&cleaned);
            app.dirty = true;
        }
        return;
    }

    let Some(slot) = slot else {
        return;
    };
    let cleaned = sanitize_paste(text, false);
    if cleaned.is_empty() {
        return;
    }
    app.dirty = true;

    {
        let (buffer, cursor) = match slot {
            TextSlot::Search => (
                app.search.as_mut().expect("slot implies an open search"),
                &mut app.search_cursor,
            ),
            TextSlot::Command => (
                app.command_line
                    .as_mut()
                    .expect("slot implies an open command line"),
                &mut app.command_cursor,
            ),
            TextSlot::LoginUser => (&mut app.login_user, &mut app.login_user_cursor),
            TextSlot::LoginPass => (&mut app.login_pass, &mut app.login_pass_cursor),
            TextSlot::HelpFilter => (&mut app.help_filter, &mut app.help_filter_cursor),
            TextSlot::Create => {
                let form = app.create.as_mut().expect("slot implies an open dialog");
                let focus = form.focus;
                form.text_mut(focus).expect("slot implies a text field")
            }
            TextSlot::Composer => unreachable!("the composer was handled above"),
        };
        let at = (*cursor).min(buffer.len());
        buffer.insert_str(at, &cleaned);
        *cursor = at + cleaned.len();
    }

    // Both prompts have a listener: one re-filter of the suggestion list is
    // enough for a whole paste, where text entry would have done one per char.
    match slot {
        TextSlot::Command => {
            let line = app.command_line.clone().unwrap_or_default();
            app.autocomplete.update_input(&line, app.command_cursor);
        }
        TextSlot::Search => {
            let query = app.search.clone().unwrap_or_default();
            app.autocomplete.update_input(&query, app.search_cursor);
        }
        TextSlot::HelpFilter => app.help_selected = 0,
        _ => {}
    }
}

/// Crossterm event to the keymap's spelling.
fn translate(key: &KeyEvent) -> Option<Key> {
    use crossterm::event::KeyCode;

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return match key.code {
            KeyCode::Char(c) => Some(Key::Modified {
                modifier: "ctrl".to_string(),
                key: c.to_string(),
            }),
            KeyCode::Up => Some(Key::Named("ctrl-up".into())),
            _ => None,
        };
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        return match key.code {
            KeyCode::Char(c) => Some(Key::Modified {
                modifier: "alt".to_string(),
                key: c.to_string(),
            }),
            _ => None,
        };
    }
    // Shift on its own is not reported for ordinary keys -- a shifted letter
    // already arrives uppercased -- but with the keyboard-enhancement protocol
    // the terminal marks Shift-Enter, which is a newline rather than a send.
    if key.modifiers.contains(KeyModifiers::SHIFT) && matches!(key.code, KeyCode::Enter) {
        return Some(Key::Modified {
            modifier: "shift".to_string(),
            key: "enter".to_string(),
        });
    }

    match key.code {
        KeyCode::Char(c) => Some(Key::Char(c)),
        KeyCode::Esc => Some(Key::Named("esc".into())),
        KeyCode::Enter => Some(Key::Named("enter".into())),
        KeyCode::Tab => Some(Key::Named("tab".into())),
        KeyCode::BackTab => Some(Key::Named("backtab".into())),
        KeyCode::Backspace => Some(Key::Named("backspace".into())),
        KeyCode::Delete => Some(Key::Named("delete".into())),
        KeyCode::Left => Some(Key::Named("left".into())),
        KeyCode::Right => Some(Key::Named("right".into())),
        KeyCode::Up => Some(Key::Named("up".into())),
        KeyCode::Down => Some(Key::Named("down".into())),
        KeyCode::Home => Some(Key::Named("home".into())),
        KeyCode::End => Some(Key::Named("end".into())),
        KeyCode::PageUp => Some(Key::Named("pageup".into())),
        KeyCode::PageDown => Some(Key::Named("pagedown".into())),
        _ => None,
    }
}

/// Width of a string in terminal cells, counting wide CJK glyphs as two.
///
/// Needed for the composer: a naive `str::len()` or `chars().count()` makes the
/// cursor drift as soon as a message mixes Latin and CJK.
pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_event, display_width, handle_key, handle_paste, handle_text_entry, sanitize_paste,
        translate,
    };
    use crate::keymap::Key;
    use crate::preview;
    use crate::ui::test_util::{app_with, row};
    use crate::ui::{self, App, Pane};
    use aura_core::{Event, RoomSummary};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseEvent, MouseEventKind,
    };

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn ctrl(letter: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(letter),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn alt(letter: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(letter),
            modifiers: KeyModifiers::ALT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    #[test]
    fn wheel_scrolling_to_five_messages_from_the_top_requests_older_history() {
        let mut app = app_with(vec![room("!a", "a", 0, 0)]);
        for index in 0..10 {
            app.push_message(row(&format!("$m{index}"), index, "line"), "!a");
        }
        app.sidebar_divider = Some(30);

        for _ in 0..5 {
            super::handle_mouse(
                &mut app,
                MouseEvent {
                    kind: MouseEventKind::ScrollUp,
                    column: 40,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                },
            );
        }

        assert_eq!(
            app.take_older_request().as_deref(),
            Some("!a"),
            "the wheel and keyboard share the same top threshold"
        );
    }

    #[test]
    fn a_plain_launch_follows_the_daemon() {
        // Regression: deriving `Default` made `follow` false, and no argument
        // ever set it true, so the compiler proved the `Client::connect` branch
        // unreachable and deleted it -- a plain `aura-tui` sat on "connecting…"
        // with no socket at all.
        let options = super::Options::default();
        assert!(
            options.follow,
            "the default client must attach to the daemon"
        );
        assert!(
            !options.preview,
            "the default shows real data, not the fixture"
        );
    }

    fn room(id: &str, name: &str, unread: u64, mentions: u64) -> aura_core::RoomSummary {
        aura_core::RoomSummary {
            room_id: id.into(),
            name: name.into(),
            kind: aura_core::RoomKind::Direct,
            counts: aura_core::RoomCounts {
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
    fn joining_a_parent_space_does_not_open_a_conversation() {
        let mut space = room("!s:matrix.org", "Grand salon", 0, 0);
        space.is_space = true;
        space.unjoined = true;
        let mut app = app_with(vec![space]);
        app.space_joins_in_progress
            .insert("!s:matrix.org".to_string());
        let (client, _) = crate::client::Client::detached();

        super::apply_event(
            &mut app,
            &client,
            Event::Joined {
                room_or_alias: "!s:matrix.org".to_string(),
                room_id: "!s:matrix.org".to_string(),
            },
        );

        assert!(
            app.focused_room.is_none(),
            "a metadata-only space must not take conversation focus"
        );
        assert!(
            !app.has_history("!s:matrix.org"),
            "joining a space must not request or create a timeline"
        );
        assert!(
            app.space_joins_in_progress.is_empty(),
            "the in-flight marker is cleared by the join result"
        );
    }

    /// The crossterm event a real terminal would send for a keymap key.
    fn event_for(key: &Key) -> Option<KeyEvent> {
        let event = match key {
            Key::Char(c) => press(KeyCode::Char(*c)),
            Key::Modified {
                modifier,
                key: letter,
            } if modifier == "ctrl" && letter.chars().count() == 1 => {
                ctrl(letter.chars().next().expect("one char"))
            }
            Key::Modified {
                modifier,
                key: letter,
            } if modifier == "alt" && letter.chars().count() == 1 => {
                alt(letter.chars().next().expect("one char"))
            }
            Key::Named(name) => match name.as_str() {
                "esc" => press(KeyCode::Esc),
                "enter" => press(KeyCode::Enter),
                "tab" => press(KeyCode::Tab),
                "backtab" => press(KeyCode::BackTab),
                "backspace" => press(KeyCode::Backspace),
                "delete" => press(KeyCode::Delete),
                "left" => press(KeyCode::Left),
                "right" => press(KeyCode::Right),
                "up" => press(KeyCode::Up),
                "down" => press(KeyCode::Down),
                "home" => press(KeyCode::Home),
                "end" => press(KeyCode::End),
                "pageup" => press(KeyCode::PageUp),
                "pagedown" => press(KeyCode::PageDown),
                _ => return None,
            },
            _ => return None,
        };
        Some(event)
    }

    #[test]
    fn every_default_binding_is_reachable_from_a_real_key_event() {
        // Regression: defaults once spelled Ctrl bindings as `Named("ctrl-d")`
        // and `/` as `Named("slash")`, but translate() only ever produces
        // `Modified` and `Char('/')`. Those bindings were listed in the help
        // pane and silently did nothing.
        let map = crate::keymap::defaults();
        for (mode, key, action) in map.all() {
            let Some(event) = event_for(&key) else {
                continue;
            };
            let translated =
                translate(&event).unwrap_or_else(|| panic!("{key:?} has no crossterm translation"));
            assert_eq!(&translated, &key, "translation of {mode:?} {key:?}");
            assert_eq!(
                map.lookup(mode, &translated),
                Some(action),
                "{mode:?} {key:?} does not resolve to {action:?}"
            );
        }
    }

    #[test]
    fn q_quits_and_q_uppercase_forces_it() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char('q')));
        assert!(app.should_quit);

        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char('Q')));
        assert!(app.should_quit);
    }

    #[test]
    fn typing_in_insert_mode_never_triggers_a_binding() {
        // `j` and `k` are navigation in normal mode; inside the composer they
        // must be text, or writing a message is impossible.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char('i')));
        assert_eq!(app.mode, crate::keymap::Mode::Insert);
        assert_eq!(app.pane, Pane::Composer);

        for c in "jki/a".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        assert_eq!(app.composer, "jki/a");
    }

    #[test]
    fn the_create_dialog_takes_its_text_and_submits_on_enter() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.open_create(false, String::new());
        assert_eq!(app.mode, crate::keymap::Mode::Create);

        for c in "Projet".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        assert_eq!(app.create.as_ref().unwrap().name, "Projet");

        handle_key(&mut app, press(KeyCode::Enter));
        match app.pending.take() {
            Some(ui::Effect::CreateRoom(request)) => {
                assert_eq!(request.name, "Projet");
                assert!(!request.space);
            }
            other => panic!("expected a create effect, got {other:?}"),
        }
        assert!(app.create.is_none(), "the dialog closed on submit");
        assert_eq!(app.mode, crate::keymap::Mode::Normal);
    }

    #[test]
    fn tab_walks_the_create_fields_and_esc_backs_out() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.open_create(false, String::new());

        // Tab advances through the fields in order, dropping the caret at the
        // end of each text field it lands in.
        handle_key(&mut app, press(KeyCode::Tab));
        assert_eq!(app.create.as_ref().unwrap().focus, ui::CreateFocus::Topic);
        handle_key(&mut app, press(KeyCode::Tab));
        assert_eq!(
            app.create.as_ref().unwrap().focus,
            ui::CreateFocus::Visibility
        );
        // Enter on the toggle flips it rather than submitting.
        handle_key(&mut app, press(KeyCode::Enter));
        assert!(app.create.as_ref().unwrap().public);
        assert!(app.pending.is_none(), "the toggle did not submit");

        // And Esc abandons the whole dialog.
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(app.create.is_none(), "Esc left the dialog");
        assert_eq!(app.mode, crate::keymap::Mode::Normal);
    }

    /// The space field opens the picker, which walks with `j`/`k` and takes a
    /// row on Enter; Esc there backs out to the form, not out of the dialog.
    #[test]
    fn the_create_dialog_picks_a_parent_space() {
        let mut space = room("!s:matrix.org", "Café", 0, 0);
        space.is_space = true;
        let mut app = App::new(
            aura_theme::Theme::default(),
            aura_core::Status {
                rooms: vec![space],
                ..Default::default()
            },
        );
        app.open_create(false, "Projet".to_string());

        for _ in 0..4 {
            handle_key(&mut app, press(KeyCode::Tab));
        }
        assert_eq!(app.create.as_ref().unwrap().focus, ui::CreateFocus::Parent);
        handle_key(&mut app, press(KeyCode::Enter));
        assert!(
            app.create.as_ref().unwrap().picker.is_some(),
            "Enter opened the picker"
        );

        // Esc leaves the picker, the dialog and the field still there.
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(app.create.as_ref().unwrap().picker.is_none());
        assert_eq!(app.create.as_ref().unwrap().focus, ui::CreateFocus::Parent);

        // Reopen, walk past "(no space)" to the space, and take it.
        handle_key(&mut app, press(KeyCode::Enter));
        handle_key(&mut app, press(KeyCode::Char('j')));
        handle_key(&mut app, press(KeyCode::Enter));
        let form = app.create.as_ref().unwrap();
        assert_eq!(
            form.parent.as_ref().map(|(id, _)| id.as_str()),
            Some("!s:matrix.org")
        );
        assert_eq!(app.mode, crate::keymap::Mode::Create, "still in the dialog");
    }

    #[test]
    fn backspace_removes_one_character_not_one_byte() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.mode = crate::keymap::Mode::Insert;
        app.pane = Pane::Composer;
        for c in "aé".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        assert_eq!(app.composer, "aé");

        // Backspace on a 2-byte character must not slice it in half.
        handle_key(&mut app, press(KeyCode::Backspace));
        assert_eq!(app.composer, "a");
        assert_eq!(app.composer_cursor, 1);
    }

    #[test]
    fn the_command_line_and_search_prompt_take_text() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char(':')));
        for c in "theme".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        assert_eq!(app.command_line.as_deref(), Some("theme"));

        handle_key(&mut app, press(KeyCode::Esc));
        assert!(app.command_line.is_none());

        // `n` is "next match" in normal mode, but `/n` must type an "n".
        handle_key(&mut app, press(KeyCode::Char('/')));
        for c in "needle".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        assert_eq!(app.search.as_deref(), Some("needle"));

        handle_key(&mut app, press(KeyCode::Esc));
        assert!(app.search.is_none());
    }

    #[test]
    fn escape_closes_the_help_popup() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.show_help = true;
        handle_key(&mut app, press(KeyCode::Esc));
        assert!(!app.show_help, "Esc is the way out of the modal help");
    }

    /// The bottom line was, for a long time, permanent: set once and replaced
    /// only by whatever came next, so a complaint about a problem the reader
    /// had already got past sat there in red for the rest of the session. The
    /// three setters now carry a deadline and a tone, and the two cases that
    /// must *not* expire are the ones that would be lying if they did.
    #[test]
    fn the_bottom_line_expires_and_the_tone_says_what_it_is() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());

        // Confirmations leave on their own.
        app.say("theme: burnt-orange");
        assert_eq!(app.status_tone, ui::Tone::Info);
        assert!(
            app.status_expires.is_some(),
            "a confirmation has a deadline"
        );
        let info_for = app.status_expires.unwrap();

        // A complaint outlives a confirmation: an error is something to act on.
        app.complain("no room selected");
        assert_eq!(app.status_tone, ui::Tone::Error);
        let error_for = app.status_expires.unwrap();
        assert!(
            error_for > info_for,
            "a complaint stays up longer than a confirmation"
        );

        // A question -- `:leave` waiting for its `:yes` -- never expires:
        // letting it fade would read as the answer having been accepted.
        app.ask("leave? type :yes to confirm");
        assert_eq!(app.status_tone, ui::Tone::Ask);
        assert_eq!(
            app.status_expires, None,
            "a question waits for the reader, not for a timer"
        );
    }

    #[test]
    fn an_expired_line_goes_away_by_itself() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.say("theme: burnt-orange");
        assert!(app.status_line.is_some());

        // Deadline in the past: `tick_status` is called from the run loop every
        // 250 ms, whether or not a key was pressed, so the line goes away while
        // the reader is doing nothing at all.
        app.status_expires = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        app.tick_status();
        assert!(app.status_line.is_none(), "the line went away on its own");
        assert!(app.dirty, "and the frame is marked for redraw");
    }

    #[test]
    fn a_reconnect_drops_the_complaint_but_not_the_confirmation() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());

        app.complain("daemon unreachable: cannot join");
        app.clear_complaint();
        assert!(
            app.status_line.is_none(),
            "the socket came back: say no more"
        );

        app.say("joining #general:example.com…");
        app.ask("leave? type :yes to confirm");
        app.clear_complaint();
        assert_eq!(
            app.status_line.as_deref(),
            Some("leave? type :yes to confirm"),
            "a question still waits for its answer"
        );
    }

    /// The one case where a warning outlives the thing it warned about: a link
    /// whose label did not match its destination. Folding the success onto it
    /// keeps both halves and keeps the tone of the more serious one.
    #[test]
    fn a_label_warning_survives_the_link_that_opened_anyway() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());

        app.complain("the link says \"bamk\" but goes to bank.com");
        app.keep_warning("opened bank.com");
        assert_eq!(
            app.status_line.as_deref(),
            Some("the link says \"bamk\" but goes to bank.com — opened bank.com"),
            "both halves stay, the warning first"
        );
        assert_eq!(
            app.status_tone,
            ui::Tone::Error,
            "and it is still a complaint, not a success"
        );

        // With nothing to warn about, it is just a confirmation, and a
        // confirmation expires.
        app.say("copied");
        app.keep_warning("opened example.org");
        assert_eq!(app.status_line.as_deref(), Some("opened example.org"));
        assert_eq!(app.status_tone, ui::Tone::Info);
    }

    #[test]
    fn text_entry_is_refused_when_no_prompt_is_open() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        assert!(!handle_text_entry(&mut app, &Key::Char('a')));
        assert_eq!(app.composer, "");
    }

    /// The Ctrl-c guard in `handle_key` has to work in every mode.
    ///
    /// It is the unconditional escape hatch, and the hint bar advertises it
    /// next to `q`. But `q` only quits in Normal mode, so a user who typed into
    /// the composer and then reached for Ctrl-c must not be trapped: that is the
    /// whole reason the chord is checked before the keymap.
    #[test]
    fn ctrl_c_quits_from_every_mode() {
        let event = KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };

        for mode in [
            crate::keymap::Mode::Normal,
            crate::keymap::Mode::Insert,
            crate::keymap::Mode::Command,
        ] {
            let mut app = App::new(aura_theme::Theme::default(), aura_core::Status::default());
            app.mode = mode;
            assert!(!app.should_quit, "precondition for {mode:?}");

            handle_key(&mut app, event);

            assert!(
                app.should_quit,
                "Ctrl-c must quit in {mode:?} mode; only Normal mode has the `q` binding"
            );
        }
    }

    #[test]
    fn translates_plain_characters() {
        assert_eq!(translate(&press(KeyCode::Char('j'))), Some(Key::Char('j')));
        assert_eq!(translate(&press(KeyCode::Char('/'))), Some(Key::Char('/')));
        assert_eq!(translate(&press(KeyCode::Char(':'))), Some(Key::Char(':')));
    }

    #[test]
    fn translates_special_keys_to_keymap_spellings() {
        assert_eq!(
            translate(&press(KeyCode::Esc)),
            Some(Key::Named("esc".into()))
        );
        assert_eq!(
            translate(&press(KeyCode::Enter)),
            Some(Key::Named("enter".into()))
        );
        assert_eq!(
            translate(&press(KeyCode::Tab)),
            Some(Key::Named("tab".into()))
        );
    }

    #[test]
    fn translates_ctrl_combinations() {
        let event = KeyEvent {
            code: KeyCode::Char('u'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        assert_eq!(
            translate(&event),
            Some(Key::Modified {
                modifier: "ctrl".into(),
                key: "u".into()
            })
        );
    }

    #[test]
    fn translates_shift_enter_to_its_own_key() {
        // Bare Enter is the keymap's `enter`; Shift-Enter is reported with the
        // modifier only under the keyboard-enhancement protocol, and is the key
        // that becomes a newline rather than a send.
        assert_eq!(
            translate(&press(KeyCode::Enter)),
            Some(Key::Named("enter".into()))
        );
        let shifted = KeyEvent {
            code: KeyCode::Enter,
            modifiers: KeyModifiers::SHIFT,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        assert_eq!(
            translate(&shifted),
            Some(Key::Modified {
                modifier: "shift".into(),
                key: "enter".into()
            })
        );
    }

    #[test]
    fn a_real_snapshot_takes_over_from_the_preview() {
        use aura_core::RoomCounts;

        // A preview is only ever a starting point. If a daemon turns up while the
        // user is looking at fixture data, the numbers on screen have to become
        // the daemon's -- otherwise a preview silently masquerades as live data,
        // which is the one thing it must never do.
        let mut app = preview::app(aura_theme::Theme::default());
        assert!(matches!(app.connection, ui::Connection::Preview));
        assert!(app.status.rooms.len() > 1, "the preview had rooms");
        assert!(!app.status.connected, "and did not pretend to be live");

        apply_event(
            &mut app,
            &crate::Client::detached().0,
            Event::Status(Box::new(aura_core::Status {
                revision: 42,
                connected: true,
                rooms: vec![RoomSummary {
                    room_id: "!real:matrix.org".to_string(),
                    name: "Réel".to_string(),
                    kind: aura_core::RoomKind::Direct,
                    counts: RoomCounts::default(),
                    last_activity: 0,
                    notification_count: 0,
                    preview: "vrai".to_string(),
                    is_space: false,
                    depth: 0,
                    ..Default::default()
                }],
                ..aura_core::Status::default()
            })),
        );

        assert_eq!(app.status.rooms.len(), 1, "the fixture is gone");
        assert_eq!(app.status.rooms[0].name, "Réel");
        assert!(app.status.connected, "the daemon is the one telling us so");
    }

    #[test]
    fn connecting_to_a_daemon_ends_the_preview() {
        let mut app = preview::app(aura_theme::Theme::default());
        assert!(matches!(app.connection, ui::Connection::Preview));
        app.set_connection(ui::Connection::Live);
        assert!(matches!(app.connection, ui::Connection::Live));
    }

    #[test]
    fn a_bar_click_lands_the_tui_on_that_room() {
        // The bar sends `Open`; the daemon answers by broadcasting it. Without
        // this the badge would clear while the TUI sat on the previous room.
        let mut app = App::new(
            aura_theme::Theme::default(),
            aura_core::Status {
                connected: true,
                // The ids have to match the event below exactly. An earlier
                // version of this test listed "!b" and opened "!b:matrix.org",
                // which only passed because the focus was being set
                // unconditionally -- the very bug the unknown-room test guards.
                rooms: vec![
                    room("!a:matrix.org", "Ana", 0, 0),
                    room("!b:matrix.org", "Brune", 4, 1),
                ],
                ..aura_core::Status::default()
            },
        );
        app.select_room("!a:matrix.org");
        app.set_focused_room(Some("!a:matrix.org".into()));

        apply_event(
            &mut app,
            &crate::Client::detached().0,
            Event::OpenRoom {
                room_id: "!b:matrix.org".to_string(),
            },
        );

        assert_eq!(app.pane, Pane::Timeline, "a bar click opens the timeline");
        assert_eq!(
            app.focused_room.as_deref(),
            Some("!b:matrix.org"),
            "focus follows the click, or the daemon keeps silencing the old room"
        );
    }

    #[test]
    fn a_bar_click_backfills_a_room_that_has_no_history() {
        // Without this, clicking a room in the bar lands on an empty pane: the
        // room list has a preview line, the timeline has nothing, and the user
        // cannot read the conversation they just asked for.
        let mut app = App::new(
            aura_theme::Theme::default(),
            aura_core::Status {
                connected: true,
                rooms: vec![room("!a:matrix.org", "Ana", 0, 0)],
                ..aura_core::Status::default()
            },
        );
        assert!(
            !app.has_history("!a:matrix.org"),
            "precondition: nothing loaded"
        );
        let (client, sent) = crate::Client::recording();

        apply_event(
            &mut app,
            &client,
            Event::OpenRoom {
                room_id: "!a:matrix.org".to_string(),
            },
        );

        // The daemon is what fills the timeline, so the assertion is that the
        // request went out -- not that rows appeared.
        assert!(
            matches!(
                sent.try_recv(),
                Ok(aura_core::Command::History { room_id, older: false }) if room_id == "!a:matrix.org"
            ),
            "a bar click must ask the daemon for that room's history"
        );
    }

    #[test]
    fn a_bar_click_does_not_re_request_history_it_already_has() {
        // Re-fetching fifty messages the TUI is already showing is pure traffic,
        // and on a busy room the user switches between, it is what makes switching
        // feel slow.
        let mut app = App::new(
            aura_theme::Theme::default(),
            aura_core::Status {
                connected: true,
                rooms: vec![room("!a:matrix.org", "Ana", 0, 0)],
                ..aura_core::Status::default()
            },
        );
        app.push_message(
            ui::Message {
                event_id: "$e".into(),
                sender: "@ana:matrix.org".into(),
                body: "salut".into(),
                timestamp: 1,
                decrypted: true,
                is_own: false,
                thread_root: None,
                mxc_uri: None,
                file_name: None,
                reply: None,
                reactions: Vec::new(),
            },
            "!a:matrix.org",
        );
        let (client, sent) = crate::Client::recording();

        apply_event(
            &mut app,
            &client,
            Event::OpenRoom {
                room_id: "!a:matrix.org".to_string(),
            },
        );

        let requested_history = sent
            .try_recv()
            .is_ok_and(|command| matches!(command, aura_core::Command::History { .. }));
        assert!(
            !requested_history,
            "the room already had rows, so no second backfill is warranted"
        );
    }

    #[test]
    fn a_bar_click_on_an_unknown_room_does_not_panic() {
        // A room can be left between the status write and the click; the TUI
        // has to survive that and say so rather than index out of bounds.
        let mut app = App::new(
            aura_theme::Theme::default(),
            aura_core::Status {
                connected: true,
                rooms: vec![room("!a:matrix.org", "Ana", 0, 0)],
                ..aura_core::Status::default()
            },
        );
        app.select_room("!a:matrix.org");
        app.set_focused_room(Some("!a:matrix.org".into()));

        apply_event(
            &mut app,
            &crate::Client::detached().0,
            Event::OpenRoom {
                room_id: "!gone:matrix.org".to_string(),
            },
        );

        // The view must not move: the user was reading !a before the click, and
        // a click on a room that no longer exists should leave them there rather
        // than dumping them back into the room list.
        assert_eq!(app.pane, Pane::Timeline, "the view must not move");
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|line| line.contains("!gone")),
            "and it says which room it could not open"
        );
        // Focus must stay where it was: claiming a room with no timeline would
        // tell the daemon to suppress notifications for a conversation the user
        // cannot see.
        assert_eq!(
            app.focused_room.as_deref(),
            Some("!a:matrix.org"),
            "an unknown room must not take the focus"
        );
        assert_eq!(
            app.selected().map(|room| room.room_id.as_str()),
            Some("!a:matrix.org"),
            "the selection must not move either"
        );
    }

    #[test]
    fn wide_characters_count_as_two_cells() {
        // The reason display_width exists: "é" is one cell, "漢" is two, and an
        // emoji is two as well.
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("é"), 1);
        assert_eq!(display_width("漢字"), 4);
        assert_eq!(display_width("a漢b"), 4);
        assert_eq!(display_width(""), 0);
    }

    /// A login form filled in and submitted.
    fn login_form() -> App {
        let mut app = App::new(aura_theme::Theme::default(), aura_core::Status::default());
        app.mode = crate::keymap::Mode::Login;
        app.login_user = "@me:matrix.org".to_string();
        app.login_pass = "pw".to_string();
        app
    }

    #[test]
    fn enter_on_the_login_screen_submits_and_closes_it() {
        // Regression: Enter queued the login but left the popup open, so the
        // keystroke looked ignored -- and the password stayed in memory for
        // as long as the window was open.
        let mut app = login_form();

        handle_key(&mut app, press(KeyCode::Enter));

        assert_eq!(
            app.mode,
            crate::keymap::Mode::Normal,
            "the popup must close"
        );
        assert_eq!(
            app.pending,
            Some(ui::Effect::Login {
                user: "@me:matrix.org".to_string(),
                password: "pw".to_string(),
            }),
            "and the credentials must actually be queued"
        );
        assert!(
            app.login_pass.is_empty(),
            "the password has no business lingering once it has been sent"
        );
    }

    #[test]
    fn enter_with_an_empty_login_field_keeps_the_form_open() {
        // Nothing was submitted, so closing the popup would look like the
        // credentials had been rejected.
        let mut app = login_form();
        app.login_pass.clear();

        handle_key(&mut app, press(KeyCode::Enter));

        assert_eq!(
            app.mode,
            crate::keymap::Mode::Login,
            "nothing to submit yet"
        );
        assert_eq!(app.pending, None, "and nothing was queued");
    }

    #[test]
    fn esc_on_the_login_screen_cancels_and_forgets_the_password() {
        let mut app = login_form();

        handle_key(&mut app, press(KeyCode::Esc));

        assert_eq!(app.mode, crate::keymap::Mode::Normal);
        assert_eq!(app.pending, None, "cancelling must not send anything");
        assert!(
            app.login_pass.is_empty(),
            "Esc means \"not right now\", so what was typed is discarded"
        );
        // The user id is worth keeping: retyping it is pure friction.
        assert_eq!(app.login_user, "@me:matrix.org");
    }

    #[test]
    fn retyping_a_password_after_a_submission_does_not_take_the_tui_down() {
        // Regression: Enter emptied the password but left its cursor where
        // the old text ended. When the refusal reopened the screen, the next
        // character hit `String::insert` mid-string (`is_char_boundary`) and
        // panicked the whole interface away.
        let mut app = login_form();
        app.login_pass_cursor = app.login_pass.len();

        handle_key(&mut app, press(KeyCode::Enter));
        assert_eq!(
            app.login_pass_cursor, 0,
            "the cursor follows the text it counted into"
        );

        // The daemon refuses and the screen reopens (see the SyncError rule).
        app.open_login_screen();
        app.login_focus = ui::LoginFocus::Pass;
        handle_key(&mut app, press(KeyCode::Char('x')));

        assert_eq!(app.login_pass, "x", "typing starts from the cleared field");
    }

    #[test]
    fn retyping_a_password_after_cancelling_does_not_take_the_tui_down() {
        // Same trap through Esc, which discards the password the same way
        // Enter consumes it.
        let mut app = login_form();
        app.login_pass_cursor = app.login_pass.len();

        handle_key(&mut app, press(KeyCode::Esc));
        assert_eq!(app.login_pass_cursor, 0);

        app.open_login_screen();
        app.login_focus = ui::LoginFocus::Pass;
        handle_key(&mut app, press(KeyCode::Char('y')));

        assert_eq!(app.login_pass, "y");
    }

    #[test]
    fn a_configured_username_beats_the_daemons_last_account() {
        // `username` in the config is a deliberate choice; the daemon's id is
        // only the account of the last session. When both exist, the login
        // screen opens on the configured one.
        let mut app = App::new(aura_theme::Theme::default(), aura_core::Status::default());
        app.status.user_id = "@daemon:example.org".to_string();
        app.login_user = "@configured:example.org".to_string();
        app.open_login_screen();
        assert_eq!(
            app.login_user, "@configured:example.org",
            "the configured account is offered first"
        );

        // With none configured, the daemon's remembered id is the fallback.
        let mut fallback = App::new(aura_theme::Theme::default(), aura_core::Status::default());
        fallback.status.user_id = "@daemon:example.org".to_string();
        fallback.open_login_screen();
        assert_eq!(fallback.login_user, "@daemon:example.org");
    }

    #[test]
    fn the_login_flag_parses() {
        // `aura` decides to start on the login screen; the TUI only carries
        // the word, so a dropped flag would show a fresh machine the empty
        // room list this whole flow exists to avoid.
        let options = super::parse_from(["--login".to_string()]).expect("--login is a flag");
        assert!(options.login);
        assert!(!options.preview, "the flag implies nothing else");
        assert!(options.follow, "and the daemon is still followed");

        let plain = super::parse_from(Vec::new()).expect("no arguments is fine");
        assert!(!plain.login, "a plain aura-tui never forces the screen");
    }

    #[test]
    fn logout_lands_on_the_login_screen() {
        // A logout has nowhere to lead but back in: the room list that
        // remains belongs to an account that no longer exists.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        let (client, sent) = super::Client::recording();

        super::apply_effect(&mut app, ui::Effect::Logout, &client);

        assert_eq!(
            app.mode,
            crate::keymap::Mode::Login,
            "the login screen follows a logout"
        );
        assert!(
            matches!(
                sent.try_recv().expect("the logout was sent"),
                aura_core::Command::Logout
            ),
            "and the daemon was actually told"
        );
    }

    #[test]
    fn a_logout_that_could_not_be_sent_stays_where_it_is() {
        // Switching screens on a send that never happened would leave the
        // user logging into an account that was never logged out.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        let (client, _sent) = super::Client::detached();

        super::apply_effect(&mut app, ui::Effect::Logout, &client);

        assert_eq!(app.mode, crate::keymap::Mode::Normal);
        assert!(
            app.status_line
                .as_deref()
                .is_some_and(|line| line.contains("daemon unreachable")),
            "and the failure is explained"
        );
    }

    #[test]
    fn a_refusal_with_no_account_behind_it_reopens_the_login_screen() {
        // Enter closes the form optimistically, so a refusal arrives to a
        // Normal-mode window; with no account anywhere in the TUI the only
        // useful reaction is the screen the user can retry from.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        let (client, _sent) = super::Client::detached();

        apply_event(
            &mut app,
            &client,
            Event::SyncError {
                message: "login failed: M_FORBIDDEN".to_string(),
            },
        );

        assert_eq!(app.mode, crate::keymap::Mode::Login);
        assert_eq!(
            app.status_line.as_deref(),
            Some("login failed: M_FORBIDDEN"),
            "the reason stays visible under the popup"
        );
    }

    #[test]
    fn the_focus_is_reported_once_per_change() {
        // The daemon answers a focus report with a status event, and a status
        // event starts the next pass: reporting unconditionally kept both
        // processes in a loop that rewrote status.json several times a second
        // for as long as the TUI ran.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        let (client, sent) = crate::Client::recording();

        app.set_focused_room(Some("!a:matrix.org".into()));
        super::report_focus(&mut app, &client);
        super::report_focus(&mut app, &client);
        super::report_focus(&mut app, &client);

        let first = sent
            .try_recv()
            .expect("the first report reaches the daemon");
        assert!(matches!(first, aura_core::Command::Focus(_)));
        assert!(
            sent.try_recv().is_err(),
            "re-announcing the same room must not reach the daemon"
        );

        app.set_focused_room(Some("!b:matrix.org".into()));
        super::report_focus(&mut app, &client);
        let second = sent.try_recv().expect("a room change is reported");
        match second {
            aura_core::Command::Focus(update) => {
                assert_eq!(update.room_id.as_deref(), Some("!b:matrix.org"));
            }
            other => panic!("expected a focus report, got {other:?}"),
        }

        // A failed send is not remembered: after a reconnect the daemon has
        // forgotten the focus too, and the next pass has to try again.
        let offline = crate::Client::detached().0;
        let mut fresh = App::new(aura_theme::Theme::default(), Default::default());
        fresh.set_focused_room(Some("!a:matrix.org".into()));
        super::report_focus(&mut fresh, &offline);
        assert_eq!(
            fresh.last_reported_focus, None,
            "a send that never left must be retried"
        );
    }

    #[test]
    fn a_refusal_in_a_working_session_is_only_a_status_line() {
        // Yanking the login screen over a live session because one command
        // failed would be a worse surprise than the message itself.
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.set_status(super::Status {
            user_id: "@me:matrix.org".to_string(),
            ..super::Status::default()
        });
        let (client, _sent) = super::Client::detached();

        apply_event(
            &mut app,
            &client,
            Event::SyncError {
                message: "login failed: M_FORBIDDEN".to_string(),
            },
        );

        assert_eq!(app.mode, crate::keymap::Mode::Normal);
        assert!(app.status_line.is_some(), "the message still shows");
    }

    /// A paste is text, not keystrokes: the carriage returns some terminals send
    /// are normalized, control characters are dropped rather than typed, and a
    /// one-line prompt turns each break into a single space instead of accepting
    /// a newline it cannot hold.
    #[test]
    fn sanitize_paste_strips_controls_and_shapes_the_breaks() {
        assert_eq!(sanitize_paste("a\r\nb\rc", true), "a\nb\nc");

        // BEL and ESC are control characters: they never reach the buffer.
        assert_eq!(sanitize_paste("a\u{7}b\u{1b}[31m", true), "ab[31m");

        assert_eq!(sanitize_paste("a\nb", true), "a\nb");
        assert_eq!(sanitize_paste("a\nb", false), "a b");

        // A run of breaks must not pile up spaces in a one-line prompt.
        assert_eq!(sanitize_paste("a\n\n\nb", false), "a b");
        assert_eq!(sanitize_paste("\n", false), "");
    }

    /// The composer's whole reason for bracketed paste: a three-line block lands
    /// as one edit with its shape intact, so it is not sent a line at a time.
    #[test]
    fn a_multi_line_paste_lands_in_the_composer_in_one_piece() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_paste(&mut app, "première\ndeuxième");
        assert_eq!(app.composer, "première\ndeuxième", "the breaks survived");
        assert_eq!(app.pane, Pane::Composer, "and the composer opened");
        assert_eq!(app.composer_undo.len(), 1, "one edit, not one per line");
    }

    #[test]
    fn a_paste_into_the_command_line_is_flattened_to_one_line() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char(':')));
        handle_paste(&mut app, "theme\nburnt-orange");
        assert_eq!(app.command_line.as_deref(), Some("theme burnt-orange"));
    }

    #[test]
    fn a_control_only_paste_into_a_prompt_is_dropped() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        handle_key(&mut app, press(KeyCode::Char(':')));
        handle_paste(&mut app, "\u{1b}\u{7}");
        assert_eq!(
            app.command_line.as_deref(),
            Some(""),
            "nothing typed, nothing inserted"
        );
    }

    #[test]
    fn paste_is_isolated_behind_modal_non_text_controls() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.open_create(false, String::new());
        if let Some(form) = app.create.as_mut() {
            form.focus = crate::ui::CreateFocus::Visibility;
        }
        app.dirty = false;
        handle_paste(&mut app, "leaked secret");
        assert!(app.composer.is_empty(), "paste must not leak into composer");
        assert_eq!(app.mode, crate::keymap::Mode::Create);
        assert!(!app.dirty);
    }

    #[test]
    fn search_prompt_owns_line_editing_and_ignores_composer_shortcuts() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.composer = "keep my draft".into();
        app.composer_cursor = app.composer.len();
        handle_key(&mut app, press(KeyCode::Char('/')));
        for c in "hello world".chars() {
            handle_key(&mut app, press(KeyCode::Char(c)));
        }
        // Ctrl-w deletes a word inside search, NOT inside the composer.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.search.as_deref(), Some("hello "));
        assert_eq!(app.composer, "keep my draft");

        // Ctrl-u clears the search prompt, NOT the composer.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.search.as_deref(), Some(""));
        assert_eq!(app.composer, "keep my draft");

        // Ctrl-p (Insert Paste) and Ctrl-r (Insert Undo) are ignored in search.
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.composer, "keep my draft");
        assert!(app.search.is_some());
    }

    #[test]
    fn unbound_key_does_not_mark_app_dirty() {
        let mut app = App::new(aura_theme::Theme::default(), Default::default());
        app.dirty = false;
        handle_key(&mut app, press(KeyCode::Char('z')));
        assert!(!app.dirty, "an unbound key must not force a redraw");
    }
}
