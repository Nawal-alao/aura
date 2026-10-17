//! `aura` — the command line front door.
//!
//! # The TUI is the front door now
//!
//! Bare `aura` starts the daemon (if no daemon holds the lock yet) and replaces
//! itself with the TUI. A fresh machine lands on the TUI's login screen via
//! `--login`; everything after that -- login, logout, re-login -- happens in
//! the TUI, where the daemon is always the one holding the session.
//!
//! The commands here remain for the things a TUI cannot do: scripted logins
//! (`--password-stdin`), diagnostics (`doctor`), and machines where the daemon
//! has to be operated by hand.

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use aura_core::{Command, Event};
use aura_daemon::session::{self, Options};

const USAGE: &str = "\
aura — a vim-like Matrix client for Omarchy

usage:
  aura
        Open the TUI, starting the daemon first if none is running. Without a
        saved session you land on the TUI's login screen; there is nothing
        left to do in this terminal.
  aura login [--user <mxid>] [--password-stdin] [--homeserver <url>]
        Log in from the terminal: the credentials go to a running daemon, or
        to a local session when no daemon could be started. The password is
        read without echo; it is never stored or logged.
  aura logout
        Log out: the running daemon forgets the session, or the session file
        is removed directly when no daemon is running.
  aura open <room_id>
        Tell the daemon to open a room (used by notifications and the bar).
  aura doctor
        Report configuration, paths and whether a session is usable.
  aura status
        Print the current status.json as JSON.
  aura preview [--no-follow]
        Open the TUI on fixture data, to look at the layout without an account.
        If a daemon is running, its updates replace the fixture as they arrive.
  aura --help | --version
";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // `aura login` needs a token it can reach, so its error messages matter;
    // everything else is quiet unless asked.
    let quiet = matches!(args.first().map(String::as_str), Some("login"));
    if !quiet {
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "aura_cli=info,aura_daemon=warn".into()),
            )
            .init();
    }

    match dispatch(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // `{error:#}` prints the whole anyhow chain, which is what makes a
            // homeserver rejection legible instead of "unknown error".
            eprintln!("aura: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(args: &[String]) -> anyhow::Result<()> {
    let Some(command) = args.first().map(String::as_str) else {
        return open_tui();
    };

    match command {
        "login" => login(&args[1..]).await,
        "logout" => logout().await,
        "open" => open(&args[1..]),
        "doctor" => doctor(),
        "status" => status(),
        "preview" => preview(&args[1..]),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("aura {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}

/// Bare `aura` — the daemon first, then the TUI in this process.
///
/// The TUI is a view onto the daemon, so the daemon has to exist before it
/// opens: without a session it starts anyway, waiting for the login screen to
/// bring one. `--login` is what puts a fresh machine straight on that screen;
/// this terminal's old interactive login flow is gone with it.
fn open_tui() -> anyhow::Result<()> {
    let options = Options::from_env().context("loading Aura configuration")?;
    if !start_daemon(&options) {
        bail!("{}", install_help("aura-daemon could not be started"));
    }

    let mut tui_args = Vec::new();
    if session::load_session(&options.state.session)?.is_none() {
        tui_args.push("--login".to_string());
    }
    exec_tui(&tui_args)
}

/// Starts the daemon in the background, unless one is already running.
///
/// The lock decides, not the socket: a socket file left behind by a crash
/// looks alive to `test -S` but answers no connection. The spawned process is
/// detached into its own process group and logs beside the state directory, so
/// it survives this command (and `exec`'s terminal hand-over) untouched.
fn start_daemon(options: &Options) -> bool {
    if aura_daemon::instance::is_running(&options.socket) {
        return true;
    }

    let program = daemon_binary();
    let log_path = aura_core::state_dir().join("daemon.log");
    let log = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        Ok(log) => log,
        Err(error) => {
            eprintln!("aura: could not open {}: {error}", log_path.display());
            return false;
        }
    };
    let err_log = match log.try_clone() {
        Ok(log) => log,
        Err(error) => {
            eprintln!("aura: could not open {}: {error}", log_path.display());
            return false;
        }
    };

    let mut command = std::process::Command::new(&program);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(err_log));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own group: the daemon must not receive the terminal's job-control
        // signals when this process hands the terminal over to the TUI.
        command.process_group(0);
    }

    match command.spawn() {
        Ok(_) => true,
        Err(error) => {
            eprintln!("aura: could not start {}: {error}", program.display());
            false
        }
    }
}

/// Replaces this process with `aura-tui`.
///
/// The TUI is a separate binary that owns the terminal; reimplementing or
/// duplicating its event loop here would mean two copies of the thing the user
/// is looking at. `exec` on unix keeps the exit status honest and avoids a shell
/// in between.
fn exec_tui(args: &[String]) -> anyhow::Result<()> {
    let program = tui_binary();
    let mut command = std::process::Command::new(&program);
    command.args(args);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        bail!(
            "{}",
            install_help(&format!("could not run {}: {error}", program.display()))
        )
    }
    #[cfg(not(unix))]
    {
        let status = command.status()?;
        if !status.success() {
            bail!("{} exited with {status}", program.display())
        }
        Ok(())
    }
}

/// `aura preview`
///
/// Execs `aura-tui --preview`.
fn preview(args: &[String]) -> anyhow::Result<()> {
    let mut follow = true;
    for arg in args {
        match arg.as_str() {
            "--no-follow" => follow = false,
            "-h" | "--help" => {
                println!("{}", PREVIEW_USAGE);
                return Ok(());
            }
            other => bail!("unknown option `{other}` for `aura preview`\n\n{PREVIEW_USAGE}"),
        }
    }

    let mut tui_args = vec!["--preview".to_string()];
    if !follow {
        tui_args.push("--no-follow".to_string());
    }
    exec_tui(&tui_args)
}

const PREVIEW_USAGE: &str = "\
usage: aura preview [--no-follow]

  --no-follow   Do not attach to a running daemon; keep the fixture for the
                whole session. By default a live daemon takes over the preview
                as soon as it sends a snapshot, so the preview is never
                mistaken for real data.";

/// Locates `aura-tui`, preferring one next to this binary so a fresh build is
/// used rather than an older one on `PATH`.
fn tui_binary() -> std::path::PathBuf {
    named_binary("aura-tui")
}

/// Locates `aura-daemon`, with the same sibling-first rule as [`tui_binary`].
fn daemon_binary() -> std::path::PathBuf {
    named_binary("aura-daemon")
}

fn named_binary(name: &str) -> std::path::PathBuf {
    let named = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Ok(current) = std::env::current_exe()
        && let Some(sibling) = current.parent().map(|dir| dir.join(&named))
        && sibling.is_file()
    {
        return sibling;
    }
    named.into()
}

/// The three crates that a `cargo install` needs for a complete Aura: the CLI,
/// the TUI it execs, and the daemon it spawns.
const AURA_CRATES: &str = "aura-matrix aura-matrix-tui aura-matrix-daemon";

/// Builds the "a sibling binary is missing" message: the reason, the Aura
/// wordmark, and the exact command that installs all three binaries.
///
/// A terminal that got this far is running a Rust build, so it can always
/// reach crates.io; naming the command is the whole point of the message.
fn install_help(reason: &str) -> String {
    format!(
        "{reason}\n\n{}\n\ninstall the Aura binaries with:\n\n    cargo install {AURA_CRATES}",
        aura_core::WORDMARK
    )
}

/// Connects to the daemon, retrying briefly for one that was just spawned.
///
/// The socket appears a moment after the spawn (config, lock, bind), so an
/// immediate connect would fail a login that works half a second later.
/// `attempts` × 100 ms bounds the wait.
fn connect(options: &Options, attempts: u32) -> anyhow::Result<std::os::unix::net::UnixStream> {
    let mut last = None;
    for _ in 0..attempts.max(1) {
        match std::os::unix::net::UnixStream::connect(&options.socket) {
            Ok(stream) => return Ok(stream),
            Err(error) => {
                last = Some(error);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err(anyhow::anyhow!(
        "the daemon does not answer at {}: {}",
        options.socket.display(),
        last.map_or_else(
            || "no attempt was made".to_string(),
            |error| error.to_string()
        )
    ))
}

/// Sends one command to the daemon and waits for the answer that is meant for
/// us, skipping the broadcasts that belong to everybody.
///
/// The daemon opens every connection with a snapshot, and the sync loop
/// broadcasts statuses in the background; neither is a reply. `Event::Status`
/// after a session change is the acknowledgment, `Event::SyncError` is the
/// refusal, and everything else is read past.
fn request(stream: std::os::unix::net::UnixStream, command: Command) -> anyhow::Result<()> {
    // A login takes a round trip to the homeserver, whose own request timeout
    // is two minutes; the read timeout is only there to end a wedged daemon.
    stream.set_read_timeout(Some(Duration::from_secs(150)))?;

    let mut writer = io::BufWriter::new(stream.try_clone()?);
    aura_core::ipc::write_line(&mut writer, &command).context("sending the command")?;

    let mut reader = io::BufReader::new(stream);
    loop {
        let event: Event =
            aura_core::ipc::read_line(&mut reader).context("reading the daemon's answer")?;
        match event {
            Event::Status(_) => return Ok(()),
            Event::SyncError { message } => bail!("{message}"),
            _ => continue,
        }
    }
}

/// `aura login`
async fn login(args: &[String]) -> anyhow::Result<()> {
    let mut username = None;
    let mut password_from_stdin = false;
    let mut homeserver = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--user" | "-u" => {
                let value = args
                    .get(index + 1)
                    .context("--user needs a Matrix ID, e.g. --user @me:matrix.org")?;
                username = Some(value.clone());
                index += 2;
            }
            "--homeserver" => {
                let value = args.get(index + 1).context("--homeserver needs a URL")?;
                homeserver = Some(value.clone());
                index += 2;
            }
            // Reading from stdin is what makes login scriptable without ever
            // putting the password in argv, where every process on the machine
            // can read it out of /proc.
            "--password-stdin" => {
                password_from_stdin = true;
                index += 1;
            }
            other => bail!("unknown option `{other}`\n\n{USAGE}"),
        }
    }

    let mut options = Options::from_env().context("loading Aura configuration")?;
    if let Some(url) = &homeserver {
        options.config.homeserver = url.clone();
    }

    let username = match username {
        Some(username) => username,
        None => prompt(
            "Matrix ID (@user:server): ",
            options.config.username.as_deref(),
        )?,
    };
    if !username.starts_with('@') {
        bail!("`{username}` is not a Matrix ID; it has to look like @user:server");
    }

    let password = if password_from_stdin {
        let mut password = String::new();
        io::stdin().read_line(&mut password)?;
        password
    } else {
        prompt_secret("Password: ")?
    };

    // A trailing newline is a paste artefact, and an empty password is always a
    // mistake rather than a valid credential.
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    if password.is_empty() {
        bail!("no password given");
    }

    let command = Command::Login {
        user: username.clone(),
        password: password.clone(),
        // Only an explicit `--homeserver` pins the URL: forwarding the
        // configuration would undo the server a previous session adopted.
        homeserver,
    };

    // The daemon owns the store whenever it runs, so the credentials go to it
    // over the socket; opening the store beside it is the double-open that
    // matrix-sdk cannot tolerate.
    let reachable = start_daemon(&options)
        .then(|| connect(&options, 100).ok())
        .flatten();
    if let Some(stream) = reachable {
        request(stream, command)?;
        // Dropped as soon as it is no longer needed so it does not sit in this
        // process's memory for the rest of its life.
        drop(password);
        println!(
            "logged in; session saved to {}",
            options.state.session.display()
        );
        return Ok(());
    }
    if aura_daemon::instance::is_running(&options.socket) {
        drop(password);
        bail!("a daemon holds the lock but its socket does not answer");
    }

    // No daemon: log in here, under the same lock a daemon would take, so the
    // store still has exactly one owner even against a racing start.
    let _instance = match aura_daemon::instance::acquire(&options.socket) {
        Ok(guard) => guard,
        Err(_) => {
            // A daemon appeared while the password was being typed; it owns
            // the store now, so ask it instead of opening the store here.
            let stream = connect(&options, 100)?;
            request(stream, command)?;
            drop(password);
            println!(
                "logged in; session saved to {}",
                options.state.session.display()
            );
            return Ok(());
        }
    };

    // The store is stashed for the duration, so a leftover account from an
    // earlier session cannot refuse this fresh login; the client is dropped
    // on return, before the daemon below opens the store itself.
    session::login_fresh(&options, &username, &password, None).await?;

    // Dropped as soon as it is no longer needed so it does not sit in this
    // process's memory for the rest of its life.
    drop(password);
    drop(_instance);

    // The daemon is what makes the session useful; starting it here means
    // `aura login` on a fresh machine leaves the same state `aura` would.
    let _ = start_daemon(&options);

    println!(
        "logged in; session saved to {}",
        options.state.session.display()
    );
    Ok(())
}

/// `aura logout`
async fn logout() -> anyhow::Result<()> {
    let options = Options::from_env()?;

    // A running daemon is still syncing with the session: deleting the file
    // underneath it would leave a live client behind a token the next start
    // no longer finds. The request goes to the daemon; the file only goes
    // directly when there is no daemon to ask.
    if aura_daemon::instance::is_running(&options.socket) {
        let stream = connect(&options, 50)?;
        request(stream, Command::Logout)?;
        println!("logged out");
        return Ok(());
    }

    if session::forget_session(&options.state.session)? {
        println!("removed {}", options.state.session.display());
    } else {
        println!("no session to remove");
    }
    Ok(())
}

/// `aura doctor`
///
/// Prints facts and checks rather than exiting non-zero on any single problem:
/// the point is to show everything wrong at once, so the user does not fix one
/// thing per run.
fn doctor() -> anyhow::Result<()> {
    let options = Options::from_env()?;

    println!("homeserver: {}", options.config.homeserver);
    println!("device:     {}", display(&options.config.device_name));
    println!("config:     {}", aura_core::config_path().display());
    println!("store:      {}", options.state.store.display());
    println!("status:     {}", options.state.status.display());
    println!("session:    {}", options.state.session.display());
    println!("socket:     {}", options.socket.display());

    let mut problems = 0;

    match std::fs::metadata(&options.state.session) {
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                // The access token in this file is a bearer credential. A group
                // or world-readable mode is the one problem here that silently
                // leaks the account.
                if mode & 0o077 != 0 {
                    println!("\n!! session is readable by others (mode {mode:o})");
                    println!("   fix with: chmod 600 {}", options.state.session.display());
                    problems += 1;
                }
            }
            #[cfg(not(unix))]
            let _ = metadata;

            match session::load_session(&options.state.session) {
                Ok(Some(saved)) => {
                    let server = saved
                        .homeserver
                        .as_deref()
                        .unwrap_or(&options.config.homeserver);
                    println!(
                        "session:    valid ({} on {} via {server})",
                        saved.session.meta.user_id, saved.session.meta.device_id
                    );
                }
                Ok(None) => {
                    println!("\n!! session file is unreadable or corrupt; log in again");
                    problems += 1;
                }
                Err(error) => {
                    println!("\n!! could not read session: {error:#}");
                    problems += 1;
                }
            }
        }
        Err(_) => {
            println!("\n!! no session yet; run `aura` for the login screen");
            problems += 1;
        }
    }

    match std::fs::read_to_string(&options.state.status) {
        Ok(raw) => match serde_json::from_str::<aura_core::Status>(&raw) {
            Ok(status) => {
                let badge = status.badge_count();
                println!(
                    "status:     revision {}, phase {}, connected={}, {} rooms, badge {badge}",
                    status.revision,
                    phase_label(status.phase),
                    status.connected,
                    status.rooms.len()
                );
                if status.phase == aura_core::Phase::Error {
                    for warning in &status.warnings {
                        println!("\n!! phase error: {warning}");
                    }
                    problems += 1;
                } else if status.connected {
                    println!("\ndaemon looks running; the socket should exist");
                } else if status.phase == aura_core::Phase::Syncing {
                    println!("\ninitial sync in progress; the room list is still filling in");
                } else {
                    println!("\n!! daemon has not reported a connection yet");
                    problems += 1;
                }
            }
            Err(error) => {
                println!("\n!! status.json does not parse: {error}");
                problems += 1;
            }
        },
        Err(_) => {
            println!("\n!! no status.json; the daemon has probably not run");
            problems += 1;
        }
    }

    // The lock, not the socket file: a crash leaves the file behind, and only
    // a holder of the lock is a daemon that will answer.
    if aura_daemon::instance::is_running(&options.socket) {
        println!("daemon:     running");
    } else {
        println!("daemon:     not running (`aura` starts it on demand)");
    }

    if problems == 0 {
        println!("\nall good");
    }
    Ok(())
}

/// `aura status`
fn status() -> anyhow::Result<()> {
    let options = Options::from_env()?;
    let raw = std::fs::read_to_string(&options.state.status)
        .with_context(|| format!("reading {}", options.state.status.display()))?;
    // Re-serialised rather than echoed: the file may have been written by an
    // older version with fields this build does not know, and piping it straight
    // through would hand the user something that is not valid for them.
    let status: aura_core::Status = serde_json::from_str(&raw).context("parsing status.json")?;
    println!("{}", serde_json::to_string_pretty(&status)?);
    Ok(())
}

/// Reads a visible line, for values that are not secret.
///
/// `default` is the value `username` in the configuration offers: it is shown
/// in the prompt and returned when the reader just presses Enter, so a single
/// account does not have to be retyped. A non-interactive run still requires the
/// value on the command line, so a script cannot silently log in as whoever the
/// configuration happens to name.
fn prompt(what: &str, default: Option<&str>) -> anyhow::Result<String> {
    if !io::stdin().is_terminal() {
        bail!("{what} is required when stdin is not a terminal; pass --user");
    }
    match default {
        Some(value) => eprint!("{what}[{value}] "),
        None => eprint!("{what}"),
    }
    io::stderr().flush()?;
    let mut line = String::new();
    let read = io::stdin()
        .read_line(&mut line)
        .context("reading from stdin")?;
    if read == 0 {
        bail!("no input");
    }
    let line = line.trim();
    match (line.is_empty(), default) {
        (true, Some(value)) => Ok(value.to_string()),
        _ => Ok(line.to_string()),
    }
}

/// Reads a line with terminal echo off, so the password is not left on screen.
///
/// Falls back to a plain read when stdin is not a terminal, which keeps
/// `printf 'pw' | aura login --user ...` working for scripted setups.
fn prompt_secret(what: &str) -> anyhow::Result<String> {
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        return Ok(line);
    }

    eprint!("{what}");
    io::stderr().flush()?;

    let _echo = EchoGuard::disable().context("disabling terminal echo")?;
    let mut line = String::new();
    // A read error here must not skip the restore, so the guard is dropped after
    // the read rather than restored inline.
    let result = io::stdin()
        .read_line(&mut line)
        .context("reading from stdin");
    drop(_echo);
    // The user's newline was never echoed, so print one to leave the cursor sane.
    eprintln!();
    result?;

    Ok(line)
}

/// Restores terminal echo when dropped, including on a panic or an early return.
///
/// Without this, a failed login would leave the user's shell with echo off, and
/// every subsequent command would be invisible.
struct EchoGuard {
    restored: bool,
}

impl EchoGuard {
    #[cfg(unix)]
    fn disable() -> io::Result<Self> {
        let mut original = libc::termios {
            c_iflag: 0,
            c_oflag: 0,
            c_cflag: 0,
            c_lflag: 0,
            c_line: 0,
            c_cc: [0; libc::NCCS],
            c_ispeed: 0,
            c_ospeed: 0,
        };
        // SAFETY: `termios` is a plain C struct of integers and a fixed array;
        // zeroed is a valid value and the kernel fills it in. `STDIN_FILENO` is
        // always a valid descriptor for the calling process, and the pointer is
        // to a live local for the duration of the call.
        let checked = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) };
        if checked != 0 {
            return Err(io::Error::last_os_error());
        }

        let mut quiet = original;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: as above, with a copy of a struct the kernel just filled in.
        let set = unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { restored: false })
    }

    #[cfg(not(unix))]
    fn disable() -> io::Result<Self> {
        Ok(Self { restored: false })
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        // Best effort: there is nothing useful to do with an error during drop,
        // and losing the original settings means the terminal has to be reset by
        // hand anyway.
        let mut termios = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: as in `disable`.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut termios) } == 0 {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios) };
        }
        self.restored = true;
    }
}

fn display(value: &str) -> &str {
    if value.is_empty() { "(unset)" } else { value }
}

/// `aura open <room_id>`
fn open(args: &[String]) -> anyhow::Result<()> {
    let room_id = args.first().context("usage: aura open <room_id>")?;
    if !room_id.starts_with('!') {
        bail!("`{room_id}` is not a room id; it has to look like !room:server");
    }
    let options = Options::from_env().context("loading Aura configuration")?;
    if !aura_daemon::instance::is_running(&options.socket) {
        bail!("aura-daemon is not running; nothing would open");
    }
    let stream = connect(&options, 50)?;
    let command = Command::Open {
        room_id: room_id.clone(),
    };
    let mut writer = io::BufWriter::new(stream.try_clone()?);
    aura_core::ipc::write_line(&mut writer, &command).context("sending the open command")?;
    Ok(())
}

/// One-word description of the sync phase for `aura doctor`.
fn phase_label(phase: aura_core::Phase) -> &'static str {
    match phase {
        aura_core::Phase::Connecting => "connecting",
        aura_core::Phase::Syncing => "syncing",
        aura_core::Phase::Live => "live",
        aura_core::Phase::Error => "error",
    }
}
