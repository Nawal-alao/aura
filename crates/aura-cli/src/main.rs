//! `aura` — the command line front door.
//!
//! # Why login lives here and not in the TUI
//!
//! Logging in needs a password typed by a human, and the TUI has no way to ask for
//! one without either blocking its own render loop or shipping a password box in
//! every pane. The daemon has the opposite problem: it has no terminal at all, by
//! design, because it is started from a service manager.
//!
//! So the sequence is: `aura login` once, in a terminal, and then the daemon
//! picks up `session.json` on every subsequent start. The TUI never sees a
//! password, and the daemon never has one to leak.

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use anyhow::{Context, bail};
use aura_daemon::session::{self, Options};

const USAGE: &str = "\
aura — a vim-like Matrix client for Omarchy

usage:
  aura
        Open the TUI. If no session is saved yet, the login flow runs first,
        right here in this terminal, and the TUI follows.
  aura login [--user <mxid>] [--password-stdin]
        Log in to the homeserver and save a session for the daemon.
        The password is read without echo; it is never stored or logged.
  aura logout
        Delete the saved session. The daemon will refuse to start until
        you log in again.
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
        return open_tui().await;
    };

    match command {
        "login" => login(&args[1..]).await,
        "logout" => logout(),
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

/// Bare `aura` — open the TUI, or log in first when there is no session.
///
/// The usage text used to be the whole answer to `aura`, which made the command
/// a dead end: someone who types `aura` gets told what subcommands exist instead
/// of the client they were trying to start. With a saved session the TUI is
/// unambiguous, so it replaces this process. Without one, login is the only
/// thing that leads anywhere, so it happens right here in the terminal instead
/// of leaving the user to discover `aura login` on their own.
async fn open_tui() -> anyhow::Result<()> {
    let options = Options::from_env().context("loading Aura configuration")?;
    if session::load_session(&options.state.session)?.is_some() {
        return exec_tui(&[]);
    }
    login(&[]).await?;
    exec_tui(&[])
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
            "could not run {}: {error}\n\nis it installed?",
            program.display()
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
    let named = if cfg!(windows) {
        "aura-tui.exe"
    } else {
        "aura-tui"
    };
    if let Ok(current) = std::env::current_exe()
        && let Some(sibling) = current.parent().map(|dir| dir.join(named))
        && sibling.is_file()
    {
        return sibling;
    }
    named.into()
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
    if let Some(homeserver) = homeserver {
        options.config.homeserver = homeserver;
    }

    let username = match username {
        Some(username) => username,
        None => prompt("Matrix ID (@user:server): ")?,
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

    let client = session::build_client(&options).await?;
    session::login(
        &client,
        &options.state.session,
        &options.config,
        &username,
        &password,
    )
    .await?;

    // Dropped as soon as it is no longer needed so it does not sit in this
    // process's memory for the rest of its life.
    drop(password);

    println!(
        "logged in; session saved to {}",
        options.state.session.display()
    );
    println!("start the daemon with `aura-daemon`");
    Ok(())
}

/// `aura logout`
fn logout() -> anyhow::Result<()> {
    let options = Options::from_env()?;
    session::forget_session(&options.state.session)?;
    println!("removed {}", options.state.session.display());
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
                Ok(Some(session)) => println!(
                    "session:    valid ({} on {})",
                    session.meta.user_id, session.meta.device_id
                ),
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
            println!("\n!! no session yet; run `aura login`");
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

    if options.socket.exists() {
        println!("socket:     present");
    } else {
        println!("\n!! socket missing; start the daemon with `aura-daemon`");
        problems += 1;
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
fn prompt(what: &str) -> anyhow::Result<String> {
    if !io::stdin().is_terminal() {
        bail!("{what} is required when stdin is not a terminal; pass --user");
    }
    eprint!("{what}");
    io::stderr().flush()?;
    let mut line = String::new();
    let read = io::stdin()
        .read_line(&mut line)
        .context("reading from stdin")?;
    if read == 0 {
        bail!("no input");
    }
    Ok(line.trim().to_string())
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

/// One-word description of the sync phase for `aura doctor`.
fn phase_label(phase: aura_core::Phase) -> &'static str {
    match phase {
        aura_core::Phase::Connecting => "connecting",
        aura_core::Phase::Syncing => "syncing",
        aura_core::Phase::Live => "live",
        aura_core::Phase::Error => "error",
    }
}
