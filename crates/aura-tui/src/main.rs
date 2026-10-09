//! Aura — a vim-like Matrix client for Omarchy.
//!
//! The TUI is a thin client: the daemon owns the Matrix session and publishes
//! state, so this binary can be closed and reopened without dropping encryption
//! keys or missing notifications.

mod autocomplete;
mod client;
mod images;
mod keymap;
mod markdown;
mod preview;
mod search;
mod style;
mod ui;

use std::io::{self, Stdout};
use std::time::Duration;

use aura_core::{Event, Status, config::keymap_path, socket_path};
use aura_theme::{Paths, ThemeWatcher, load_detailed};
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use unicode_width::UnicodeWidthStr;

use crate::client::{Client, Incoming};
use crate::keymap::{Key, Mode};
use crate::ui::{App, Connection, Effect, Message, Pane};

/// How long to block waiting for input before checking the theme again.
///
/// This is what makes "redraw only on change" safe: the wait is bounded, so a
/// theme switch is picked up even if no other event ever arrives.
const POLL: Duration = Duration::from_millis(250);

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

fn main() -> anyhow::Result<()> {
    let options = parse_args()?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "aura_tui=info".into()),
        )
        .init();

    let paths = Paths::omarchy();
    let loaded = load_detailed(&paths);
    match &loaded.slug {
        Some(slug) => tracing::info!(theme = %slug, mode = ?loaded.mode(), "theme loaded"),
        None => tracing::warn!("no active Omarchy theme, using the built-in palette"),
    }

    let mut terminal = setup()?;
    // Restore before propagating: a panic inside `run` would otherwise leave the
    // terminal in raw mode with no visible cursor.
    let result = run(&mut terminal, paths, options);
    restore(&mut terminal)?;

    result
}

fn setup() -> anyhow::Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn restore(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> anyhow::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    paths: Paths,
    options: Options,
) -> anyhow::Result<()> {
    let loaded = load_detailed(&paths);
    let mut app = App::new(loaded.theme, Status::default());
    app.keymap = keymap::load(&keymap_path())?;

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

    let mut watcher = ThemeWatcher::start(paths);
    if !watcher.is_watching() {
        tracing::warn!("inotify unavailable, theme changes need a restart");
    }

    while !app.should_quit {
        if app.dirty {
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
            app.dirty = false;
        }

        match event::poll(POLL)? {
            // crossterm on some platforms emits both Press and Release for a
            // single key. Acting on Release would double every keystroke.
            true => match event::read()? {
                TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key(&mut app, key);
                }
                TermEvent::Resize(_, _) => app.dirty = true,
                _ => {}
            },
            false => {
                // Timed wakeup with no input: take the chance to notice a
                // theme switch, which generates no terminal event.
                if let Some(theme) = watcher.next_change_nonblocking() {
                    app.set_theme(theme);
                }
            }
        }

        // Drained before the draw so a message that arrived during the poll is
        // on screen in the same frame rather than one frame late.
        apply_incoming(&mut app, &client, &incoming);

        if let Some(effect) = take_effect(&mut app) {
            // Navigation is allowed through: opening a room only moves the
            // selection, and blocking it left the preview stuck on one timeline
            // with a room list that could not be opened. Everything that would
            // change daemon or Matrix state is dropped.
            let local_only = matches!(
                effect,
                Effect::None | Effect::FocusComposer | Effect::OpenRoom(_)
            );
            if app.read_only && !local_only {
                // Say so once, on the same line the user is already reading,
                // rather than letting Enter in the composer look like it sent.
                // Keyed off a flag, not off the status text: the preview hint
                // itself contains "aperçu", so matching on that never fired.
                if !app.read_only_warned {
                    app.read_only_warned = true;
                    app.status_line = Some("aperçu : rien n'a été envoyé au daemon".to_string());
                    app.invalidate();
                }
            } else {
                apply_effect(&mut app, effect, &client);
            }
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
            Incoming::Event(event) => apply_event(app, client, event),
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
                    let _ = client.load_history(room_id);
                }
            }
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
            app.status_line = Some(message.clone());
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
            app.status_line = Some(format!("key request from {who} in {place}"));
            app.invalidate();
        }
        Event::VerificationNeeded { user_id } => {
            app.status_line = Some(format!("cross-signing needed for {user_id}"));
            app.invalidate();
        }
        Event::VerificationStarted {
            transaction_id,
            other_user_id,
            other_device_id,
        } => {
            app.status_line = Some(format!(
                "verification started with {other_user_id} ({other_device_id})"
            ));
            app.verification_transaction_id = Some(transaction_id.clone());
            app.invalidate();
        }
        Event::VerificationEmoji {
            transaction_id,
            emoji,
        } => {
            if app.verification_transaction_id.as_deref() == Some(transaction_id) {
                let emoji_str = emoji.join(" ");
                app.status_line = Some(format!("verify emojis: {emoji_str}"));
                app.invalidate();
            }
        }
        Event::VerificationDone { transaction_id } => {
            if app.verification_transaction_id.as_deref() == Some(transaction_id) {
                app.status_line = Some("verification completed".to_string());
                app.verification_transaction_id = None;
                app.invalidate();
            }
        }
        Event::VerificationCancelled {
            transaction_id,
            reason,
        } => {
            if app.verification_transaction_id.as_deref() == Some(transaction_id) {
                app.status_line = Some(format!("verification cancelled: {reason}"));
                app.verification_transaction_id = None;
                app.invalidate();
            }
        }
        // A heartbeat carries no information, so there is nothing to redraw.
        Event::Heartbeat => {}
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

fn apply_effect(app: &mut App, effect: Effect, client: &Client) {
    match effect {
        Effect::None => {}
        Effect::OpenRoom(room_id) => {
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
                let _ = client.load_history(&room_id);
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
        } => {
            if !client.reply(&room_id, &target_event_id, &body) {
                unreachable_daemon(app, "reply");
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
        Effect::FocusComposer => app.focus_composer = true,
    }
}

/// Explains a failed send in the status line instead of failing silently.
///
/// A silent no-op here is the worst option: the user pressed a key, nothing
/// happened, and there is no way to tell a bug from a daemon that is restarting.
fn unreachable_daemon(app: &mut App, action: &str) {
    app.status_line = Some(format!("daemon unreachable: cannot {action}"));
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

/// Maps a crossterm key to an [`Action`] and applies it.
fn handle_key(app: &mut App, key: KeyEvent) {
    app.dirty = true;

    // Ctrl-c always quits, in every mode, without waiting for a keymap lookup.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }

    let translated = translate(&key);
    let Some(translated) = translated else { return };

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
            return;
        }
        return;
    }

    // Text entry is checked before the keymap, so typing a literal character
    // inserts text instead of triggering the binding for that character. Only
    // characters and Backspace are intercepted; Esc, Enter and Ctrl combos must
    // still reach the keymap.
    if handle_text_entry(app, &translated) {
        return;
    }

    if let Some(action) = app.keymap.lookup(app.mode, &translated) {
        let effect = app.act(action);
        app.pending = Some(effect);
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
}

fn active_text_slot(app: &App) -> Option<TextSlot> {
    if app.search.is_some() {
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
    };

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
        _ => false,
    };

    // The `:` prompt has a listener: every edit re-filters the suggestions
    // under it, so the list tracks what is typed instead of lagging a keystroke
    // behind. Keys that were not edits (the arrows, Tab) fall through to the
    // keymap untouched.
    if eaten && matches!(slot, TextSlot::Command) {
        let line = app.command_line.clone().unwrap_or_default();
        app.autocomplete.update_input(&line, app.command_cursor);
    }
    eaten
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
    use super::{apply_event, display_width, handle_key, handle_text_entry, translate};
    use crate::keymap::Key;
    use crate::preview;
    use crate::ui::{self, App, Pane};
    use aura_core::{Event, RoomSummary};
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};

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
        }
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
                Ok(aura_core::Command::History { room_id }) if room_id == "!a:matrix.org"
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
}
