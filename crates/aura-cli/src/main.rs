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
  aura omarchy install [--path <repo>] [--force] [--no-bar]
        Install the Omarchy bar widget and theme hook, enable the widget and put it on the bar.
  aura omarchy status
        Show whether the Omarchy widget and theme hook are installed.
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
        "omarchy" => omarchy(&args[1..]),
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

/// Builds the "a sibling binary is missing" message: the reason, the Aura
/// wordmark, and the exact commands that install all three binaries.
///
/// Aura is not published on crates.io, so `cargo install aura-matrix ...`
/// fails with "could not find crate in registry". The binaries come from the
/// source checkout, one `--path` per crate.
fn install_help(reason: &str) -> String {
    format!(
        "{reason}\n\n{}\n\ninstall the Aura binaries from the source checkout (not on crates.io):\n\n    cargo install --path <repo>/crates/aura-cli\n    cargo install --path <repo>/crates/aura-tui\n    cargo install --path <repo>/crates/aura-daemon",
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
                "{} {}",
                aura_core::i18n::t(aura_core::i18n::Msg::LoggedIn),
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
        "{} {}",
        aura_core::i18n::t(aura_core::i18n::Msg::LoggedIn),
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
        println!("{}", aura_core::i18n::t(aura_core::i18n::Msg::LoggedOut));
        return Ok(());
    }

    if session::forget_session(&options.state.session)? {
        println!("{} {}", aura_core::i18n::t(aura_core::i18n::Msg::LoggedOut), options.state.session.display());
    } else {
        println!("{}", aura_core::i18n::t(aura_core::i18n::Msg::NoSession));
    }
    Ok(())
}

fn omarchy(args: &[String]) -> anyhow::Result<()> {
    match args.first().map(String::as_str) {
        Some("install") => omarchy_install(&args[1..]),
        Some("status") | None => omarchy_status(),
        Some(other) => bail!("unknown omarchy command `{other}` (expected: install|status)"),
    }
}

fn omarchy_plugin_dir() -> std::path::PathBuf {
    aura_core::config::config_home_dir().join("omarchy/plugins/aura.matrix")
}

fn omarchy_hook_dir() -> std::path::PathBuf {
    aura_core::config::config_home_dir().join("omarchy/hooks/theme-set.d")
}

/// Where `omarchy tui install` writes the launcher. `XDG_DATA_HOME` when set,
/// otherwise the `~/.local/share` next to the config home.
fn omarchy_desktop_file() -> std::path::PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            aura_core::config::config_home_dir()
                .parent()
                .unwrap_or_else(|| std::path::Path::new("/"))
                .join("local/share")
        });
    data.join("applications/Aura.desktop")
}

fn repo_omarchy_assets(explicit: Option<&str>) -> anyhow::Result<std::path::PathBuf> {
    if let Some(p) = explicit {
        let root = std::path::PathBuf::from(p);
        let plugin = root.join("omarchy/aura.matrix");
        if plugin.is_dir() { return Ok(root); }
        bail!("{} does not contain omarchy/aura.matrix", root.display());
    }
    // Prefer the repo this binary was built from (compile-time), then cwd.
    let compile = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(root) = compile.parent().and_then(|p| p.parent()) {
        let plugin = root.join("omarchy/aura.matrix");
        if plugin.is_dir() { return Ok(root.to_path_buf()); }
    }
    let cwd = std::env::current_dir()?;
    let plugin = cwd.join("omarchy/aura.matrix");
    if plugin.is_dir() { return Ok(cwd); }
    bail!("could not locate the Aura repo (omarchy/aura.matrix). Run from the repo or pass --path <repo>.")
}

fn symlink_dir(src: &std::path::Path, dst: &std::path::Path, force: bool) -> anyhow::Result<&'static str> {
    if let Ok(meta) = std::fs::symlink_metadata(dst) {
        if meta.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(dst) {
                if target == src { return Ok("ok (already)"); }
            }
            if !force { bail!("{} exists and points elsewhere (use --force to replace)", dst.display()); }
            std::fs::remove_file(dst)?;
        } else {
            if !force { bail!("{} exists and is not a symlink (use --force to replace)", dst.display()); }
            if meta.is_dir() { std::fs::remove_dir_all(dst)?; } else { std::fs::remove_file(dst)?; }
        }
    }
    if let Some(parent) = dst.parent() { std::fs::create_dir_all(parent)?; }
    #[cfg(unix)]
    std::os::unix::fs::symlink(src, dst)?;
    #[cfg(not(unix))]
    bail!("symlinks are only supported on unix");
    Ok("linked")
}

/// Makes the linked plugin a live bar widget.
///
/// A symlink alone is invisible to Omarchy's plugin registry: the shell has to
/// rescan, enable the plugin, and place it in a bar section. All three steps
/// are best effort -- a machine without Omarchy, or a reader who arranges the
/// bar themselves, must not fail the install. `bar put` is idempotent.
fn omarchy_activate_widget() -> Vec<String> {
    let mut notes = Vec::new();
    let steps = [
        ("omarchy-shell", vec!["shell", "rescanPlugins"], "plugins rescanned"),
        ("omarchy", vec!["plugin", "enable", "aura.matrix"], "widget enabled"),
        ("omarchy", vec!["bar", "put", "aura.matrix", "--section", "right"], "widget placed on the bar"),
    ];
    for (program, args, label) in steps {
        match std::process::Command::new(program)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => notes.push(label.to_string()),
            Ok(status) => notes.push(format!("{label} skipped ({program} exited {status})")),
            Err(_) => notes.push(format!("{label} skipped ({program} not found)")),
        }
    }
    notes
}

fn omarchy_install(args: &[String]) -> anyhow::Result<()> {
    let mut force = false;
    let mut no_bar = false;
    let mut path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--force" => { force = true; i += 1; }
            "--no-bar" => { no_bar = true; i += 1; }
            "--path" => { path = args.get(i+1).cloned(); i += 2; }
            other => bail!("unknown option `{other}`"),
        }
    }
    let root = repo_omarchy_assets(path.as_deref())?;
    let plugin_src = root.join("omarchy/aura.matrix");
    let hook_src = root.join("omarchy/aura.matrix/aura.hook");

    let plugin_dst = omarchy_plugin_dir();
    let hook_dst = omarchy_hook_dir().join("aura.hook");

    let ps = symlink_dir(&plugin_src, &plugin_dst, force)?;
    let hs = symlink_dir(&hook_src, &hook_dst, force)?;

    println!("widget: {} -> {} ({ps})", plugin_dst.display(), plugin_src.display());
    println!("hook:   {} -> {} ({hs})", hook_dst.display(), hook_src.display());
    let mut notes = if no_bar {
        vec!["widget not enabled on the bar (--no-bar)".to_string()]
    } else {
        omarchy_activate_widget()
    };
    // The app launcher is the other way in: `aura` is a TUI, but it should be
    // findable like Neovim or any other terminal app from Super+Space. Omarchy's
    // TUI installer writes the .desktop file and copies the icon from this repo.
    let icon = root.join("assets/aura.png");
    if icon.is_file() {
        match std::process::Command::new("omarchy")
            .args(["tui", "install", "Aura", "aura", "float"])
            .arg(&icon)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) if status.success() => {
                // Omarchy's template uses the name as the comment too, which
                // desktop-file-validate flags. Give the launcher a real one.
                let desktop = omarchy_desktop_file();
                if let Ok(text) = std::fs::read_to_string(&desktop) {
                    let text = text.replace(
                        "Comment=Aura\n",
                        "Comment=A vim-like Matrix client for Omarchy\n",
                    );
                    let _ = std::fs::write(&desktop, text);
                }
                notes.push("desktop launcher installed".to_string());
            }
            Ok(status) => notes.push(format!("desktop launcher skipped (omarchy exited {status})")),
            Err(_) => notes.push("desktop launcher skipped (omarchy not found)".to_string()),
        }
    } else {
        notes.push(format!("desktop launcher skipped ({} missing)", icon.display()));
    }
    for note in notes {
        println!("omarchy: {note}");
    }
    Ok(())
}

fn omarchy_status() -> anyhow::Result<()> {
    let plugin_dst = omarchy_plugin_dir();
    let hook_dst = omarchy_hook_dir().join("aura.hook");
    for (label, dst) in [("widget", plugin_dst), ("hook", hook_dst)] {
        match std::fs::symlink_metadata(&dst) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&dst).unwrap_or_default();
                let ok = target.exists();
                println!("{label}: {} -> {}{}", dst.display(), target.display(), if ok { "" } else { " (broken)" });
            }
            Ok(_) => println!("{label}: {} (exists, not a symlink)", dst.display()),
            Err(_) => println!("{label}: {} (not installed)", dst.display()),
        }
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

    // Omarchy integration (optional)
    let plugin_dst = omarchy_plugin_dir();
    let hook_dst = omarchy_hook_dir().join("aura.hook");
    for (label, dst) in [("omarchy widget", plugin_dst), ("omarchy hook", hook_dst)] {
        match std::fs::symlink_metadata(&dst) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&dst).unwrap_or_default();
                if target.exists() {
                    println!("{label}: ok -> {}", target.display());
                } else {
                    println!("\n!! {label}: broken symlink -> {}", target.display());
                    println!("   fix with: aura omarchy install --force --path <repo>");
                    problems += 1;
                }
            }
            Ok(_) => {
                println!("\n!! {label}: exists but is not a symlink ({})", dst.display());
                problems += 1;
            }
            Err(_) => {
                println!("{label}: not installed (optional). install: aura omarchy install --path <repo>");
            }
        }
    }
    if options.socket.exists() {
        println!("daemon:     socket present ({})", options.socket.display());
    } else {
        println!("daemon:     no socket (start with `aura` or `aura-daemon`)");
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
                    println!("status:     healthy");
                } else if status.phase == aura_core::Phase::Syncing {
                    println!("status:     syncing (not fully live yet)");
                }
            }
            Err(error) => {
                println!("\n!! status.json does not parse: {error}");
                problems += 1;
            }
        },
        Err(_) => {
            println!("status:     no status.json (daemon has probably not run yet)");
        }
    }

    // The lock, not the socket file: a crash leaves the file behind, and only
    // a holder of the lock is a daemon that will answer.
    if aura_daemon::instance::is_running(&options.socket) {
        println!("daemon:     running (lock held)");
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
