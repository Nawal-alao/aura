//! The TUI's connection to the daemon.
//!
//! # Why a thread and not a runtime
//!
//! The terminal loop blocks on [`crossterm::event::poll`], so anything reading the
//! socket has to live somewhere else. A thread that owns the `UnixStream` and
//! hands finished work over an `mpsc` channel fits that shape exactly: no runtime,
//! no re-entrancy into the draw loop, and the socket keeps draining while the
//! main thread is busy redrawing.
//!
//! # Why one thread and not a reader plus a writer
//!
//! A second thread would need its own connection, because a reconnecting writer
//! cannot share the reader's socket. Two connections would look like two clients
//! to the daemon, and the daemon uses the number of attached clients to decide
//! whether Aura counts as attached at all. So the socket stays single and the
//! thread owns it.
//!
//! That forces one subtlety: the thread must both wait for commands and wait for
//! events, so it uses a read timeout. A timeout on a `BufReader` is a trap —
//! `read_line` consumes bytes before it can fail, so a timeout mid-line loses the
//! front of that line and the next read starts in the middle of an event. Instead
//! the bytes go into a buffer this module owns, which makes a timeout mid-line
//! harmless: the partial line simply stays put until the rest arrives.
//!
//! # The rule that keeps this sound
//!
//! This thread never touches [`App`](crate::ui::App). It produces values; the
//! main loop is the only thing that mutates the UI.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::Duration;

use aura_core::{Command, CreateRoom, Event, FocusUpdate};

/// How long to wait between attempts to reach a daemon that is not there yet.
const RETRY: Duration = Duration::from_millis(250);

/// How long to wait between attempts once the daemon has been gone a while.
///
/// One try every five seconds keeps a permanently absent daemon from burning
/// anything, while still reconnecting within moments of it coming back.
const RETRY_SLOW: Duration = Duration::from_secs(5);

/// How long a single read waits before the thread checks for outgoing commands.
///
/// Short enough that a keystroke is not visibly delayed, long enough that an idle
/// daemon costs nothing.
const READ_SLICE: Duration = Duration::from_millis(50);

/// After this many consecutive failures the reader reports "offline" once.
///
/// Roughly two minutes at [`RETRY`]: long enough to cover a machine still
/// booting, short enough that a genuinely wrong socket path surfaces as
/// "offline" rather than a TUI that claims to be connecting forever. It does
/// not stop retrying: [`RETRY_SLOW`] takes over so a daemon that returns
/// later is still picked up.
const MAX_ATTEMPTS: u32 = 480;

/// What the IPC thread hands to the main loop.
#[derive(Debug)]
pub enum Incoming {
    /// The socket just opened, so the UI can leave "connecting".
    Connected,
    /// A message, a status update or a snapshot.
    ///
    /// Boxed because [`Event`] is by far the largest variant and the enum is
    /// moved through a channel: without the indirection every wake-up, including
    /// a bare reconnect, would pay for a snapshot-sized copy.
    Event(Box<Event>),
    /// The connection is gone. This is a status line, not a dialog: the daemon
    /// restarting is routine, and a modal would only be in the way.
    Disconnected(String),
}

/// A connection to the daemon, or a plan to make one.
///
/// There is no "render nothing" mode: the TUI stays useful without the daemon
/// (local navigation, help, theme), and this reconnect loop is what keeps it
/// useful across daemon restarts.
pub struct Client {
    /// `None` when there is deliberately no socket behind this client, which is
    /// what `--no-follow` asks for. An `Option` rather than a channel whose
    /// receiver was dropped, so a send reports "not sent" instead of racing a
    /// closed channel and looking like a daemon failure.
    outgoing: Option<mpsc::Sender<Command>>,
}

impl Client {
    /// Starts connecting, returning the client and the channel to drain.
    pub fn connect(path: PathBuf) -> (Self, Receiver<Incoming>) {
        let (outgoing, outgoing_rx) = mpsc::channel();
        let (incoming_tx, incoming_rx) = mpsc::channel();

        // Detached rather than joined: the thread outliving `main` is harmless,
        // and joining would mean the TUI cannot exit while the daemon is down.
        let _thread: JoinHandle<()> = std::thread::Builder::new()
            .name("aura-ipc".to_string())
            .spawn(move || pump(path, outgoing_rx, incoming_tx))
            .expect("spawning a thread cannot fail without exhausting memory");

        (
            Self {
                outgoing: Some(outgoing),
            },
            incoming_rx,
        )
    }

    /// A client that never talks to a daemon, paired with a channel that stays
    /// empty for the whole session.
    ///
    /// Used by `--no-follow`: the fixture has to survive until `q`, so not even
    /// connecting is the honest implementation. A socket that was opened and then
    /// ignored would still mark the bar as attached and could still deliver a
    /// snapshot, which is the very thing the flag promises not to happen.
    pub fn detached() -> (Self, Receiver<Incoming>) {
        let (_incoming, incoming_rx) = mpsc::channel();
        (Self { outgoing: None }, incoming_rx)
    }

    /// A client that queues commands instead of writing them to a socket.
    ///
    /// For tests that need to assert *what* the TUI asked the daemon for. Without
    /// it, "the bar click backfills the room" is untestable: a detached client
    /// reports every send as failed and a connected one needs a real daemon, so
    /// both make the request invisible.
    #[cfg(test)]
    pub fn recording() -> (Self, mpsc::Receiver<Command>) {
        let (outgoing, outgoing_rx) = mpsc::channel();
        (
            Self {
                outgoing: Some(outgoing),
            },
            outgoing_rx,
        )
    }

    /// Sends a command.
    ///
    /// Reports failure instead of panicking: the IPC thread can exit at any
    /// moment, and a send on a closed channel would otherwise take the TUI down
    /// with it, losing the user's scroll position over a daemon restart.
    pub fn send(&self, command: Command) -> bool {
        self.outgoing
            .as_ref()
            .is_some_and(|outgoing| outgoing.send(command).is_ok())
    }

    pub fn mark_read(&self, room_id: &str) -> bool {
        self.send(Command::MarkRead {
            room_id: room_id.to_string(),
        })
    }

    pub fn open_room(&self, room_id: &str) -> bool {
        self.send(Command::Open {
            room_id: room_id.to_string(),
        })
    }

    /// Asks the daemon to join a room by alias or id.
    ///
    /// The answer comes back as a broadcast [`Event::Joined`] once the daemon
    /// has resolved the alias, so this deliberately does not open anything
    /// locally: a reader who asked for `#general:example.com` ends up in a room
    /// whose id they never typed.
    pub fn join_room(&self, room_or_alias: &str) -> bool {
        self.send(Command::Join {
            room_or_alias: room_or_alias.to_string(),
            via: Vec::new(),
        })
    }

    /// Tells the daemon to stop acting on a join the reader called off.
    ///
    /// The homeserver call cannot be recalled once it is on the wire, so this is
    /// not an abort: it is the promise not to drag the reader into the room when
    /// the join lands.
    pub fn cancel_join(&self, room_or_alias: &str) -> bool {
        self.send(Command::CancelJoin {
            room_or_alias: room_or_alias.to_string(),
        })
    }

    /// Leaves a room, by id; `forget` also erases it once the leave lands.
    pub fn leave_room(&self, room_id: &str, forget: bool) -> bool {
        self.send(Command::Leave {
            room_id: room_id.to_string(),
            forget,
        })
    }

    /// Creates a room or a space from the dialog's request.
    ///
    /// The answer comes back as a broadcast [`Event::Created`] once the daemon
    /// has made the room and linked it under its parent space, so this does not
    /// open anything locally: a space has no room to land in, and the room's id
    /// is the daemon's to report.
    pub fn create_room(&self, request: &CreateRoom) -> bool {
        self.send(Command::CreateRoom(request.clone()))
    }

    /// Invites a user, by id, to a room the account is in.
    pub fn invite(&self, room_id: &str, user_id: &str) -> bool {
        self.send(Command::Invite {
            room_id: room_id.to_string(),
            user_id: user_id.to_string(),
        })
    }

    pub fn send_message(&self, room_id: &str, body: &str) -> bool {
        self.send(Command::Send {
            room_id: room_id.to_string(),
            body: body.to_string(),
        })
    }

    /// Annotates a message with an emoji.
    pub fn react(&self, room_id: &str, target_event_id: &str, key: &str) -> bool {
        self.send(Command::React {
            room_id: room_id.to_string(),
            target_event_id: target_event_id.to_string(),
            key: key.to_string(),
        })
    }

    /// Removes one event, which is how the reader's own reaction is taken back.
    pub fn redact(&self, room_id: &str, event_id: &str) -> bool {
        self.send(Command::Redact {
            room_id: room_id.to_string(),
            event_id: event_id.to_string(),
        })
    }

    /// Replaces the body of one of the user's own messages.
    pub fn edit_message(&self, room_id: &str, event_id: &str, new_body: &str) -> bool {
        self.send(Command::Edit {
            room_id: room_id.to_string(),
            event_id: event_id.to_string(),
            new_body: new_body.to_string(),
        })
    }

    /// Answers a message below it. `thread` forces the answer into a thread
    /// rooted at the target.
    pub fn reply(&self, room_id: &str, target_event_id: &str, body: &str, thread: bool) -> bool {
        self.send(Command::Reply {
            room_id: room_id.to_string(),
            target_event_id: target_event_id.to_string(),
            body: body.to_string(),
            thread,
        })
    }

    /// Asks the daemon to download and open an attachment.
    ///
    /// The TUI cannot fetch media itself: the daemon owns the access token, and
    /// encrypted media can only be decrypted on that side. `force` skips the
    /// confirmation the daemon would otherwise ask for a risky file type.
    pub fn open_media(&self, mxc_uri: &str, file_name: Option<&str>, force: bool) -> bool {
        self.send(Command::OpenMedia {
            mxc_uri: mxc_uri.to_string(),
            file_name: file_name.map(str::to_string),
            force,
        })
    }

    /// Asks the daemon to download an attachment to a local file. The daemon
    /// answers with [`aura_core::Event::MediaReady`] carrying the path.
    pub fn fetch_media(&self, mxc_uri: &str, file_name: Option<&str>) -> bool {
        self.send(Command::FetchMedia {
            mxc_uri: mxc_uri.to_string(),
            file_name: file_name.map(str::to_string),
        })
    }

    /// Asks the daemon for the rooms of a space.
    ///
    /// The tree arrives as a broadcast [`Event::SpaceHierarchy`] or a
    /// `SpaceHierarchyFailed`, both carrying the space id, so a reply to a
    /// browser the reader has already closed can be ignored rather than drawn.
    pub fn space_hierarchy(&self, room_id: &str) -> bool {
        self.send(Command::SpaceHierarchy {
            room_id: room_id.to_string(),
        })
    }

    /// Asks the daemon to describe a room the reader has not joined.
    ///
    /// The answer is the broadcast [`Event::RoomPreview`], or a
    /// [`Event::RoomPreviewFailed`] line, both naming the room so a panel that
    /// was closed or superseded can ignore a preview it no longer wants.
    pub fn room_preview(&self, room_id: &str) -> bool {
        self.send(Command::RoomPreview {
            room_id: room_id.to_string(),
        })
    }

    /// Asks for a room's history: the newest page, or the one before it.
    ///
    /// `older` pages backwards from wherever the daemon's stored token points,
    /// which is how the reader reaches a room's past from the top of the list.
    pub fn load_history(&self, room_id: &str, older: bool) -> bool {
        self.send(Command::History {
            room_id: room_id.to_string(),
            older,
        })
    }

    /// Tells the daemon which room is on screen and whether the TUI is focused.
    ///
    /// This is what suppresses toasts for the room the user is already reading,
    /// and what decides whether the bar treats Aura as attached.
    pub fn report_focus(&self, room_id: Option<&str>, visible: bool) -> bool {
        self.send(Command::Focus(FocusUpdate {
            room_id: room_id.map(str::to_string),
            visible,
        }))
    }

    pub fn resync(&self) -> bool {
        self.send(Command::Resync)
    }

    pub fn relogin(&self) -> bool {
        self.send(Command::Relogin)
    }

    pub fn logout(&self) -> bool {
        self.send(Command::Logout)
    }

    pub fn login(&self, user: &str, pass: &str) -> bool {
        self.send(Command::Login {
            user: user.into(),
            password: pass.into(),
            // The login screen has no homeserver field: `None` keeps the
            // daemon's configuration (or the server the last session used).
            homeserver: None,
        })
    }

    /// Asks the daemon to start verifying another user's devices.
    pub fn start_verification(&self, user_id: &str) -> bool {
        self.send(Command::StartVerification {
            user_id: user_id.to_string(),
        })
    }

    /// Asks the daemon to accept a request that arrived from `user_id`.
    pub fn accept_verification(&self, user_id: &str, transaction_id: &str) -> bool {
        self.send(Command::AcceptVerification {
            user_id: user_id.to_string(),
            transaction_id: transaction_id.to_string(),
        })
    }

    /// Tells the daemon the emoji matched, completing the flow.
    pub fn confirm_verification(&self, user_id: &str, transaction_id: &str) -> bool {
        self.send(Command::ConfirmVerification {
            user_id: user_id.to_string(),
            transaction_id: transaction_id.to_string(),
        })
    }

    /// Drops a waiting request or a live flow.
    pub fn cancel_verification(&self, user_id: &str, transaction_id: &str) -> bool {
        self.send(Command::CancelVerification {
            user_id: user_id.to_string(),
            transaction_id: transaction_id.to_string(),
        })
    }

    /// Asks the daemon where key backup and recovery stand.
    pub fn recovery_status(&self) -> bool {
        self.send(Command::RecoveryStatus)
    }

    /// Asks the daemon to create a recovery key (and a key backup if needed).
    pub fn recovery_enable(&self, passphrase: Option<&str>) -> bool {
        self.send(Command::RecoveryEnable {
            passphrase: passphrase.map(str::to_string),
        })
    }

    /// Asks the daemon to unlock the account with a recovery key.
    pub fn recovery_recover(&self, key: &str) -> bool {
        self.send(Command::RecoveryRecover {
            key: key.to_string(),
        })
    }

    /// Asks the daemon to finish the cross-signing setup, optionally with the
    /// password the homeserver demands as interactive auth.
    pub fn bootstrap_cross_signing(&self, password: Option<&str>) -> bool {
        self.send(Command::BootstrapCrossSigning {
            password: password.map(str::to_string),
        })
    }

    /// Asks the daemon to regenerate the cross-signing identity, proving it
    /// with `password`. Other sessions of the account de-verify.
    pub fn reset_identity(&self, password: &str) -> bool {
        self.send(Command::ResetIdentity {
            password: password.to_string(),
        })
    }
}

/// Connects, and serves each connection until it breaks.
fn pump(path: PathBuf, outgoing: Receiver<Command>, incoming: mpsc::Sender<Incoming>) {
    let mut attempts: u32 = 0;

    loop {
        match UnixStream::connect(&path) {
            Ok(stream) => {
                attempts = 0;
                match serve(stream, &outgoing, &incoming) {
                    // The main loop stopped receiving, so it is exiting.
                    Ok(()) => return,
                    Err(error) => tracing::debug!(%error, "socket closed, reconnecting"),
                }
            }
            Err(error) => {
                attempts += 1;
                if attempts == 1 || attempts.is_multiple_of(20) {
                    tracing::info!(
                        socket = %path.display(),
                        %error,
                        attempts,
                        "daemon unreachable"
                    );
                }
                if attempts == MAX_ATTEMPTS {
                    // Report offline once, but keep trying: a daemon that comes
                    // back twenty minutes later (upgrade, reboot, crash) must be
                    // picked up without restarting the TUI, which is exactly the
                    // "quit and reopen" ritual this loop exists to avoid.
                    let _ = incoming.send(Incoming::Disconnected(format!(
                        "no daemon at {} — run `aura-daemon`",
                        path.display()
                    )));
                }
                // Commands queued while disconnected describe a room state that
                // has since changed, so they are dropped rather than replayed
                // later against a different timeline.
                drain(&outgoing);
                // Fast at first, then one attempt every few seconds: cheap while
                // the machine boots, quiet while the daemon is genuinely gone.
                let delay = if attempts > MAX_ATTEMPTS {
                    RETRY_SLOW
                } else {
                    RETRY
                };
                std::thread::sleep(delay);
            }
        }
    }
}

/// Drops everything queued, so a stale command cannot fire much later.
fn drain(outgoing: &Receiver<Command>) {
    while outgoing.try_recv().is_ok() {
        tracing::debug!("dropped a command sent while disconnected");
    }
}

/// Serves one connection. `Ok` means the main loop is gone, `Err` means retry.
fn serve(
    mut stream: UnixStream,
    outgoing: &Receiver<Command>,
    incoming: &mpsc::Sender<Incoming>,
) -> std::io::Result<()> {
    // Any nonzero timeout makes `read` return instead of blocking, which is how
    // outgoing commands get a turn without a second thread.
    stream.set_read_timeout(Some(READ_SLICE))?;

    let mut writer = stream.try_clone()?;
    let mut pending: Vec<u8> = Vec::new();

    // Asking explicitly is belt and braces: the daemon sends a snapshot on
    // attach, but a TUI reconnecting to a daemon that has been up for hours would
    // otherwise show nothing until the next status write.
    // A failed snapshot write is not fatal on its own: the peer may have gone
    // away between connecting and writing, and the read below reports that
    // properly. Propagating it here would misreport a dead daemon as a bug.
    let _ = write_line(&mut writer, &Command::Snapshot);
    let _ = incoming.send(Incoming::Connected);

    loop {
        flush_commands(&mut writer, outgoing)?;

        let mut chunk = [0u8; 4096];
        let read = match stream.read(&mut chunk) {
            Ok(0) => return Err(std::io::Error::other("daemon closed the socket")),
            Ok(read) => read,
            Err(error) if is_timeout(&error) => continue,
            Err(error) => return Err(error),
        };

        pending.extend_from_slice(&chunk[..read]);

        // Everything up to the last newline is complete; whatever follows is a
        // partial line and stays buffered for the next read.
        while let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = pending.drain(..=newline).collect();
            if !deliver(&line[..line.len() - 1], incoming) {
                return Ok(());
            }
        }

        // A hostile or broken peer could stream newlines forever without ever
        // forming a valid event; the cap keeps the TUI's memory bounded.
        if pending.len() > MAX_PENDING {
            pending.clear();
            tracing::warn!("discarded an oversized socket read");
        }
    }
}

/// Ceiling on an unterminated line, matching the daemon's write-side limit.
const MAX_PENDING: usize = 8 * 1024 * 1024;

/// Writes every queued command. Returns `false` if the main loop has exited.
fn flush_commands(writer: &mut UnixStream, outgoing: &Receiver<Command>) -> std::io::Result<bool> {
    loop {
        match outgoing.try_recv() {
            Ok(command) => write_line(writer, &command)?,
            // The main loop dropped the sender, so the TUI is exiting.
            Err(mpsc::TryRecvError::Disconnected) => return Ok(false),
            Err(mpsc::TryRecvError::Empty) => return Ok(true),
        }
    }
}

/// Parses one line and forwards it. Returns `false` if the main loop has exited.
fn deliver(line: &[u8], incoming: &mpsc::Sender<Incoming>) -> bool {
    let trimmed = trim(line);
    if trimmed.is_empty() {
        return true;
    }

    match serde_json::from_slice::<Event>(trimmed) {
        Ok(event) => incoming.send(Incoming::Event(Box::new(event))).is_ok(),
        // One malformed line does not justify dropping a working connection: in
        // practice both ends are the same build, so this only happens across a
        // version skew, and the next event is fine.
        Err(error) => {
            tracing::warn!(%error, "ignoring an unreadable event");
            true
        }
    }
}

fn write_line(writer: &mut UnixStream, command: &Command) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    aura_core::ipc::write_line(&mut buffer, command)?;
    writer.write_all(&buffer)?;
    writer.flush()
}

/// Whitespace without pulling in a dependency for a two-line job.
fn trim(line: &[u8]) -> &[u8] {
    let start = line
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    &line[start..end]
}

/// Whether a read error is the timeout this loop relies on.
fn is_timeout(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock || error.kind() == std::io::ErrorKind::TimedOut
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_detached_client_reports_every_command_as_unsent() {
        let (client, incoming) = Client::detached();
        assert!(!client.send(Command::MarkRead {
            room_id: "!a:matrix.org".to_string(),
        }));
        assert!(!client.open_room("!a:matrix.org"));
        assert!(!client.send_message("!a:matrix.org", "hi"));
        assert!(!client.mark_read("!a:matrix.org"));
        assert!(!client.resync());
        assert!(!client.relogin());
        assert!(!client.report_focus(Some("!a:matrix.org"), true));
        // And nothing arrives, which is what keeps the fixture on screen.
        assert!(incoming.try_recv().is_err());
    }

    #[test]
    fn a_connected_client_reports_a_command_as_sent() {
        let (client, _incoming) = Client::connect(std::env::temp_dir().join("aura-test-none"));
        // The queue accepts the command even though nothing will ever read it, so
        // this asserts the send path itself rather than the daemon's presence.
        assert!(client.send(Command::MarkRead {
            room_id: "!a:matrix.org".to_string(),
        }));
    }

    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn trimming_ignores_only_whitespace() {
        assert_eq!(trim(b"  hello \r"), b"hello");
        assert_eq!(trim(b"\t\n"), b"");
        assert_eq!(trim(b"   "), b"");
        assert_eq!(trim(b"a b"), b"a b");
    }

    /// A daemon that hangs up immediately must be retryable, not fatal.
    #[test]
    fn a_server_that_hangs_up_is_not_fatal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("aura.sock");

        let listener = UnixListener::bind(&path).expect("bind");
        // `accept` blocks until somebody connects, so it runs on its own thread.
        let address = path.clone();
        let server = std::thread::spawn(move || {
            let (_held, _peer) = listener.accept().expect("accept");
            // Dropped immediately, so the client's next read sees EOF.
        });

        let client_side = UnixStream::connect(&address).expect("connect");
        server.join().expect("join");

        let (_outgoing, outgoing_rx) = mpsc::channel();
        let (incoming, incoming_rx) = mpsc::channel();

        let outcome = serve(client_side, &outgoing_rx, &incoming);
        assert!(outcome.is_err(), "a hang-up should be retryable");

        // It asks for a snapshot before reading, which is what lets a TUI
        // attached to an already-running daemon populate itself.
        assert!(matches!(incoming_rx.try_recv(), Ok(Incoming::Connected)));
    }

    #[test]
    fn events_are_delivered_and_the_loop_exits_when_the_receiver_drops() {
        let (incoming_tx, incoming_rx) = mpsc::channel();
        let line = br#"{"event":"heartbeat"}"#;

        assert!(deliver(line, &incoming_tx));
        match incoming_rx.try_recv() {
            Ok(Incoming::Event(event)) if matches!(*event, Event::Heartbeat) => {}
            other => panic!("expected a heartbeat, got {other:?}"),
        }

        // Once the main loop is gone the thread must stop instead of spinning.
        drop(incoming_rx);
        assert!(!deliver(line, &incoming_tx));
    }

    #[test]
    fn a_malformed_line_is_skipped_rather_than_fatal() {
        let (incoming_tx, incoming_rx) = mpsc::channel();
        assert!(deliver(b"{not json", &incoming_tx));
        assert!(
            incoming_rx.try_recv().is_err(),
            "no event should be produced"
        );
    }

    #[test]
    fn draining_discards_queued_commands() {
        let (tx, rx) = mpsc::channel();
        tx.send(Command::Resync).expect("send");
        tx.send(Command::Resync).expect("send");
        drain(&rx);
        assert!(rx.try_recv().is_err(), "the queue should be empty");
    }

    /// The socket read timeout is what lets one thread do both jobs; if the
    /// platform ever stopped honouring it, the loop would block forever.
    #[test]
    fn a_read_timeout_is_reported_as_a_timeout() {
        use std::time::Instant;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("slice.sock");

        let listener = UnixListener::bind(&path).expect("bind");
        // Accept has to run after connect, or it blocks with nobody to accept.
        let address = path.clone();
        let accepter = std::thread::spawn(move || {
            let (held, _peer) = listener.accept().expect("accept");
            // Held open for the whole test so the read really does time out
            // rather than seeing EOF.
            std::thread::sleep(Duration::from_secs(5));
            drop(held);
        });

        let mut client = UnixStream::connect(&address).expect("connect");
        client.set_read_timeout(Some(READ_SLICE)).expect("set");

        let start = Instant::now();
        let mut buf = [0u8; 8];
        let error = client.read(&mut buf).expect_err("nothing to read");

        assert!(is_timeout(&error), "got {error:?}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the read blocked instead of timing out"
        );

        drop(client);
        let _ = accepter.join();
    }

    #[test]
    fn the_client_reports_failure_rather_than_panicking_once_the_reader_is_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (client, incoming) = Client::connect(dir.path().join("absent.sock"));

        // Dropping the receiver makes the IPC thread give up, after which sending
        // has to report an error instead of panicking.
        drop(incoming);
        std::thread::sleep(Duration::from_millis(100));

        // Either the thread is still winding down (send succeeds) or it is gone
        // (send fails). Neither may panic.
        let _ = client.resync();
    }
}
