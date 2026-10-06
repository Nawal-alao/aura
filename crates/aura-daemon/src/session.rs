//! Aura daemon: the single owner of the Matrix session.
//!
//! # Why a daemon at all
//!
//! `matrix-sdk` keeps the sqlite store and the Olm machine in process memory,
//! and neither tolerates a second writer. So exactly one process may own the
//! session, and it has to outlive the TUI: the bar badge and desktop toasts must
//! keep working when no terminal is open.

use aura_core::{Config, Phase, Status};
use aura_theme::{Paths, load_detailed};
use matrix_sdk::Client;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::RequestConfig;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Options {
    pub config: Config,
    pub state: StatePaths,
    pub socket: PathBuf,
}

pub struct StatePaths {
    pub store: PathBuf,
    pub status: PathBuf,
    /// Login tokens. Written by `aura login`, never by the daemon.
    pub session: PathBuf,
}

impl Options {
    pub fn from_env() -> anyhow::Result<Self> {
        let config = Config::load()?;
        anyhow::ensure!(
            aura_core::state_dir().exists()
                || std::fs::create_dir_all(aura_core::state_dir()).is_ok(),
            "could not create the Aura state directory"
        );
        Ok(Self {
            config,
            state: StatePaths {
                store: aura_core::store_path(),
                status: aura_core::status_path(),
                session: aura_core::session_path(),
            },
            socket: aura_core::socket_path(),
        })
    }
}

/// Builds the Matrix client.
///
/// `sqlite_store` is what makes the session resumable: without it every restart
/// is a fresh login and a fresh set of device keys, which shows up to contacts
/// as a new unverified session.
pub async fn build_client(options: &Options) -> anyhow::Result<Client> {
    let homeserver = url::Url::parse(&options.config.homeserver)?;
    let client = Client::builder()
        .homeserver_url(homeserver)
        .sqlite_store(&options.state.store, None::<&str>)
        // matrix.org holds `/sync` open for its own `timeout` (30 s by default),
        // and the SDK adds that on top of the client's request timeout. A base
        // of 30 s therefore means the whole exchange must fit in 60 s -- which
        // a first full_state sync over a busy account can easily exceed, and
        // which showed up as "operation timed out" while decoding the response
        // body. Give the request a generous base and an even more generous read
        // gap, so a slower network or a large initial state is a delay and not
        // a daemon-killing error.
        .request_config(
            RequestConfig::new()
                .timeout(Duration::from_secs(120))
                .read_timeout(Duration::from_secs(300)),
        )
        .build()
        .await?;
    Ok(client)
}

/// Restores a previously saved session, if there is one.
///
/// Returns whether the client is logged in afterwards. A missing file is the
/// normal first-run case, not an error.
pub async fn restore(client: &Client, path: &Path) -> anyhow::Result<bool> {
    let Some(session) = load_session(path)? else {
        return Ok(false);
    };

    if let Err(error) = client.restore_session(session).await {
        // A rejected token is the normal case after a password change or a
        // revoked session. Report it and let the caller re-login rather than
        // aborting: the daemon should degrade to "logged out", not "dead".
        tracing::warn!(%error, "saved session could not be restored, needs re-login");
        return Ok(false);
    }

    match client.matrix_auth().session() {
        Some(session) => tracing::info!(user = %session.meta.user_id, "session restored"),
        None => tracing::warn!("restore reported success but no session is present"),
    }
    Ok(true)
}

/// Logs in and saves the resulting tokens.
///
/// `request_refresh_token` is mandatory: without it the SDK discards the refresh
/// token, so the session would expire with no way to renew it and the daemon
/// would need a password prompt on a machine with no terminal.
pub async fn login(
    client: &Client,
    path: &Path,
    config: &Config,
    username: &str,
    password: &str,
) -> anyhow::Result<()> {
    let mut login = client
        .matrix_auth()
        .login_username(username, password)
        .request_refresh_token();
    if !config.device_name.is_empty() {
        login = login.initial_device_display_name(&config.device_name);
    }

    let response = login.send().await?;
    let session: MatrixSession = (&response).into();
    tracing::info!(user = %session.meta.user_id, device = %session.meta.device_id, "logged in");
    save_session(path, &session)?;
    Ok(())
}

/// Reads the saved session, treating an absent or truncated file as "no session".
pub fn load_session(path: &Path) -> anyhow::Result<Option<MatrixSession>> {
    if !path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read_to_string(path)?;
    match serde_json::from_str::<MatrixSession>(&raw) {
        Ok(session) => Ok(Some(session)),
        Err(error) => {
            // Half-written (killed mid-write) is indistinguishable from corrupt.
            // Either way the user has to log in again, so treat it as absent and
            // leave the file for `aura doctor` to report.
            tracing::warn!(path = %path.display(), %error, "session file is unusable");
            Ok(None)
        }
    }
}

/// Writes the session with owner-only permissions.
///
/// The access token is a bearer credential: anyone who reads the file is
/// logged in as the user. `write` then `set_permissions` rather than an
/// `OpenOptions::mode` so the mode also applies when the file already exists.
pub fn save_session(path: &Path, session: &MatrixSession) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut file = std::fs::File::create(path)?;
    file.write_all(&serde_json::to_vec_pretty(session)?)?;
    file.sync_all()?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Drops the saved session, forcing a fresh login.
pub fn forget_session(path: &Path) -> anyhow::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Publishes a disconnected status after the sync loop has stopped.
///
/// Without this the bar would keep rendering the last good status -- green dot,
/// zero unread, hours old -- long after the account stopped syncing. A stale
/// healthy status is worse than an honest "offline", because the user has no way
/// to tell it apart from a live one.
///
/// Room data is deliberately carried over rather than cleared: the list of rooms
/// is still true, only the connection is not, and blanking it would make the bar
/// flicker empty on every daemon restart.
///
/// Best effort by design: this runs on the failure path, where a write error is
/// almost certainly the same underlying problem, and replacing the original error
/// with a secondary one would hide the cause.
pub fn publish_disconnected(options: &Options, reason: &str) {
    let previous = std::fs::read_to_string(&options.state.status)
        .ok()
        .and_then(|raw| serde_json::from_str::<Status>(&raw).ok())
        .unwrap_or_default();

    // Every field is spelled out: a new field added to `Status` has to be a
    // decision here rather than silently inheriting a default, since the sensible
    // value for a dropped session is not always `Default::default()`.
    let status = Status {
        revision: previous.revision + 1,
        connected: false,
        client_attached: false,
        last_sync: previous.last_sync,
        totals: previous.totals,
        rooms: previous.rooms,
        warnings: vec![reason.to_string()],
        user_id: previous.user_id.clone(),
        phase: Phase::Error,
    };

    if let Err(error) = write_status(&options.state.status, &status) {
        tracing::warn!(%error, "could not publish the disconnected status");
    } else {
        tracing::info!(reason, "published a disconnected status");
    }
}

/// Loads the initial status and publishes it to disk.
pub fn publish_initial(options: &Options) -> anyhow::Result<Status> {
    let paths = Paths::omarchy();
    let loaded = load_detailed(&paths);

    match &loaded.slug {
        Some(slug) => tracing::info!(
            theme = %slug,
            mode = ?loaded.mode(),
            "palette resolved from Omarchy"
        ),
        None => tracing::warn!("no active Omarchy theme found, using the built-in palette"),
    }

    // The account is known before the first sync lands: a session is a promise
    // of *which* account the daemon is about to restore, so the header never
    // has to wait for the network to show who is logged in. A session that does
    // not parse is skipped; the daemon reports it a moment later anyway.
    let user_id = load_session(&options.state.session)
        .ok()
        .flatten()
        .map(|session| session.meta.user_id.to_string())
        .unwrap_or_default();

    let status = Status {
        connected: false,
        revision: 1,
        user_id,
        ..Status::default()
    };

    write_status(&options.state.status, &status)?;
    Ok(status)
}

/// Writes `status.json` for the bar widget.
///
/// In-place truncate + write, never a temp-file rename: the QML `FileView`
/// watches this path, and a rename breaks the watch the same way Omarchy's own
/// theme swap does.
pub fn write_status(path: &std::path::Path, status: &Status) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let encoded = serde_json::to_vec_pretty(status)?;
    std::fs::write(path, encoded)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Options, StatePaths, publish_disconnected, write_status};
    use aura_core::{Config, RoomCounts, RoomKind, RoomSummary, Status};

    /// A daemon pointed at a throwaway status path, so tests never touch the
    /// real one the bar widget is watching.
    fn options_in(dir: &std::path::Path) -> Options {
        Options {
            config: Config::default(),
            state: StatePaths {
                store: dir.join("store.db"),
                status: dir.join("status.json"),
                session: dir.join("session.json"),
            },
            socket: dir.join("aura.sock"),
        }
    }

    fn room() -> RoomSummary {
        RoomSummary {
            room_id: "!a:matrix.org".into(),
            name: "Ana".into(),
            kind: RoomKind::Direct,
            counts: RoomCounts {
                unread: 3,
                mentions: 1,
                pending_echo: 0,
            },
            last_activity: 1_700_000_000,
            notification_count: 0,
            preview: "salut".into(),
        }
    }

    #[test]
    fn a_dropped_session_publishes_an_offline_status_that_keeps_the_rooms() {
        // Leaving the last good status in place would show a green dot and zero
        // unread for an account that is no longer syncing, and the user has no
        // way to tell that apart from a live one.
        let dir = tempfile::tempdir().unwrap();
        let options = options_in(dir.path());

        let mut healthy = Status {
            connected: true,
            revision: 7,
            last_sync: 1_700_000_000,
            client_attached: true,
            rooms: vec![room()],
            user_id: "@me:example.org".into(),
            ..Status::default()
        };
        healthy.recompute_totals();
        write_status(&options.state.status, &healthy).unwrap();

        publish_disconnected(&options, "sync loop stopped");

        let raw = std::fs::read_to_string(&options.state.status).unwrap();
        let parsed: Status = serde_json::from_str(&raw).unwrap();

        assert!(!parsed.connected, "must not claim to be connected");
        assert!(
            parsed.revision > healthy.revision,
            "the revision has to move so a reader can tell the files apart"
        );
        assert_eq!(
            parsed.user_id, healthy.user_id,
            "dropping the connection must not drop the account identity"
        );
        assert!(!parsed.client_attached, "a dead daemon has no TUI attached");
        assert_eq!(
            parsed.rooms.len(),
            1,
            "the room list is still true; only the connection is not"
        );
        assert_eq!(parsed.totals.mentions, 1, "totals survive the disconnect");
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.contains("sync loop stopped")),
            "the reason has to reach the bar: {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn a_disconnect_with_no_previous_status_still_writes_one() {
        // A daemon that dies before its first sync must not leave the bar reading
        // a file that does not exist.
        let dir = tempfile::tempdir().unwrap();
        let options = options_in(dir.path());

        publish_disconnected(&options, "no session");

        let raw = std::fs::read_to_string(&options.state.status).unwrap();
        let parsed: Status = serde_json::from_str(&raw).unwrap();
        assert!(!parsed.connected);
        assert_eq!(parsed.revision, 1);
        assert!(parsed.rooms.is_empty());
    }

    #[test]
    fn status_file_is_published_where_the_bar_expects_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.json");

        let mut status = Status {
            connected: true,
            revision: 1,
            rooms: vec![RoomSummary {
                room_id: "!a:matrix.org".into(),
                name: "Ana".into(),
                kind: RoomKind::Direct,
                counts: RoomCounts {
                    unread: 2,
                    mentions: 1,
                    pending_echo: 0,
                },
                last_activity: 1_700_000_000,
                notification_count: 0,
                preview: "salut".into(),
            }],
            ..Status::default()
        };
        status.recompute_totals();

        write_status(&path, &status).unwrap();

        let parsed: Status =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed.badge_count(), 2);
        assert_eq!(parsed.totals.mentions, 1);
    }

    #[test]
    fn status_write_creates_missing_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/state/status.json");
        write_status(&path, &Status::default()).unwrap();
        assert!(path.exists());
    }
}
