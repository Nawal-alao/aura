//! Aura daemon: the single owner of the Matrix session.
//!
//! # Why a daemon at all
//!
//! `matrix-sdk` keeps the sqlite store and the Olm machine in process memory,
//! and neither tolerates a second writer. So exactly one process may own the
//! session, and it has to outlive the TUI: the bar badge and desktop toasts must
//! keep working when no terminal is open.

use crate::sync::Shared;
use anyhow::Context;
use aura_core::{Config, Phase, Status, SyncStep};
use aura_theme::{Paths, load_detailed};
use matrix_sdk::Client;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::ruma::api::client::uiaa;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// `Clone` so a login against `--homeserver` can run on a scoped copy instead
/// of mutating the configuration the supervisor keeps for recovery.
#[derive(Clone)]
pub struct Options {
    pub config: Config,
    pub state: StatePaths,
    pub socket: PathBuf,
}

#[derive(Clone)]
pub struct StatePaths {
    pub store: PathBuf,
    pub status: PathBuf,
    /// Login tokens. Written by `aura login`, never by the daemon.
    pub session: PathBuf,
}

impl Options {
    pub fn from_env() -> anyhow::Result<Self> {
        let config = Config::load()?;
        // Owner-only, and recursive: the state holds device keys and history.
        aura_core::ensure_state_dir().context("creating the Aura state directory")?;
        let socket = aura_core::socket_path();
        // The socket's parent is `$XDG_RUNTIME_DIR` when one is set, or the
        // private `run/` directory beside the state. Creating it here means the
        // lock and the listener never land in a directory we do not own; only
        // the fallback is narrowed, since the runtime directory is already the
        // user's own and may be shared with other session services.
        if let Some(parent) = socket.parent() {
            if parent.starts_with(aura_core::state_dir()) {
                aura_core::ensure_private_dir(parent).with_context(|| {
                    format!("creating the socket directory {}", parent.display())
                })?;
            } else {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("creating the socket directory {}", parent.display())
                })?;
            }
        }
        Ok(Self {
            config,
            state: StatePaths {
                store: aura_core::store_path(),
                status: aura_core::status_path(),
                session: aura_core::session_path(),
            },
            socket,
        })
    }
}

/// Builds the Matrix client.
///
/// `sqlite_store` is what makes the session resumable: without it every restart
/// is a fresh login and a fresh set of device keys, which shows up to contacts
/// as a new unverified session.
///
/// The event cache subscription is not optional decoration: the SDK spawns the
/// task that listens to sync responses only on the first `subscribe()`. Without
/// it, room timelines are dropped on the floor, nothing is ever persisted for
/// history, and `Room::latest_event` stays empty forever, which shows up as a
/// room list where every preview is blank.
pub async fn build_client(
    options: &Options,
    reporter: Option<Arc<Shared>>,
) -> anyhow::Result<Client> {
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
    client
        .event_cache()
        .subscribe()
        .context("subscribing the event cache to sync responses")?;

    // The SDK initializes the Olm machine here: the account's own device
    // keys are loaded and the crypto store is set up. This is the
    // "préparation du chiffrement" step.
    if let Some(ref shared) = reporter {
        shared.set_step(SyncStep::PreparingEncryption);
    }
    client
        .encryption()
        .wait_for_e2ee_initialization_tasks()
        .await;

    // After the crypto store is up, every sqlite file the SDK opens exists, so
    // the recursive hardening reaches all of them rather than racing creation.
    harden_store(&options.state.store);

    Ok(client)
}

/// Tightens the sqlite store to owner-only, as defense in depth.
///
/// The store holds device keys, per-room Olm sessions and message history, but
/// `sqlite_store` creates it with the process umask, so on a permissive umask
/// it would be group- or world-readable. The `0700` state directory already
/// keeps other users out; narrowing the store too means a reader who somehow
/// gets past the directory (a copied tree, a backup) still cannot open it. The
/// store is a directory of sqlite files (`matrix-sdk-*.sqlite3` plus their
/// `-wal`/`-shm` siblings), so the whole tree is walked: directories `0700`,
/// files `0600`. Best effort: a failure is logged, not fatal.
fn harden_store(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut stack = vec![path.to_path_buf()];
        while let Some(current) = stack.pop() {
            let mode = if current.is_dir() { 0o700 } else { 0o600 };
            if let Err(error) =
                std::fs::set_permissions(&current, std::fs::Permissions::from_mode(mode))
            {
                tracing::warn!(%error, path = %current.display(), "could not tighten store permissions");
            }
            if current.is_dir()
                && let Ok(entries) = std::fs::read_dir(&current)
            {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
}

/// Restores a previously saved session, if there is one.
///
/// Returns whether the client is logged in afterwards. A missing file is the
/// normal first-run case, not an error.
pub async fn restore(
    client: &Client,
    path: &Path,
    reporter: Option<Arc<Shared>>,
) -> anyhow::Result<bool> {
    let Some(saved) = load_session(path)? else {
        return Ok(false);
    };

    if let Err(error) = client.restore_session(saved.session).await {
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

    // Cross-signing is an identity upgrade, not the session itself: a homeserver
    // demanding interactive auth (keys already exist, recovery in the way) must
    // not take the daemon down with it, or every restart becomes a coin flip.
    if let Err(error) = bootstrap_cross_signing(client, None, reporter).await {
        tracing::warn!(%error, "cross-signing not bootstrapped, continuing without it");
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
    reporter: Option<Arc<Shared>>,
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
    save_session(path, &session, &config.homeserver)?;

    // The session is saved; refusing the login over an optional identity step
    // would throw away a working token for something the next attempt can redo.
    if let Err(error) = bootstrap_cross_signing(client, None, reporter).await {
        tracing::warn!(%error, "cross-signing not bootstrapped, continuing without it");
    }
    Ok(())
}

/// Bootstraps cross-signing, answering the homeserver's interactive-auth
/// challenge when a password is provided.
///
/// The first attempt is always unauthenticated: a server with no conflicting
/// keys accepts it, and one that has cross-signing keys on record answers with
/// a [`UiaaResponse`], the session id of which is what a retry must carry.
/// `password` is used for that retry and dropped -- the daemon never stores or
/// logs it, exactly like the recovery key.
pub(crate) async fn bootstrap_cross_signing(
    client: &Client,
    password: Option<&str>,
    reporter: Option<Arc<Shared>>,
) -> anyhow::Result<()> {
    // The "chargement des clés" step: cross-signing keys are loaded or
    // created here. Report it before the potentially slow bootstrap.
    if let Some(ref shared) = reporter {
        shared.set_step(SyncStep::LoadingKeys);
    }
    let encryption = client.encryption();
    // Only the unattended path (daemon startup) makes use of the local check:
    // a store with private keys but an empty server must not be reported as
    // "already set up". An explicit `:bootstrap <password>` always attempts the
    // upload and lets the homeserver's interactive auth decide.
    let status = encryption.cross_signing_status().await;
    if password.is_none()
        && let Some(status) = status
        && status.is_complete()
    {
        tracing::info!("cross-signing already set up");
        return Ok(());
    }

    tracing::info!("bootstrapping cross-signing");
    match encryption.bootstrap_cross_signing(None).await {
        Ok(()) => (),
        Err(error) => {
            // A non-UIA failure is real: report it without a second attempt.
            let Some(response) = error.as_uiaa_response() else {
                return Err(error).context("bootstrapping cross-signing");
            };
            // The homeserver wants proof it is really us (keys already on
            // record). Without a password there is nothing more to try.
            let Some(password) = password else {
                return Err(anyhow::anyhow!(
                    "the homeserver wants interactive auth (your account password); \
                     run `:bootstrap <password>`"
                ));
            };
            let user = client.user_id().ok_or_else(|| {
                anyhow::anyhow!("no user id while answering the interactive-auth challenge")
            })?;
            let mut password = uiaa::Password::new(
                uiaa::MatrixUserIdentifier::from(user.to_owned()).into(),
                password.to_string(),
            );
            password.session = response.session.clone();
            encryption
                .bootstrap_cross_signing(Some(uiaa::AuthData::Password(password)))
                .await
                .context("bootstrapping cross-signing")?;
        }
    }
    tracing::info!("cross-signing bootstrapped");
    Ok(())
}

/// The sibling a stashed store is kept at while a fresh login runs.
fn stash_path(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_owned();
    name.push(".bak");
    PathBuf::from(name)
}

/// Removes a store, whether sqlite left a directory or a plain file behind.
fn remove_store(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Moves the crypto store aside so a fresh login gets an empty one.
///
/// The sqlite store is single-account: `matrix-sdk` refuses to open it when
/// the Olm machine it is about to build belongs to a different `(user, device)`
/// pair than the one already stored (`MismatchedAccount` — "the account in the
/// store doesn't match the account in the constructor"). A password login
/// without an explicit device id always mints a *new* device, so reusing the
/// store from a previous session turns every login after the very first into
/// that exact error: the tokens arrive, the SDK then balks at the old Olm
/// account, and the daemon logs "login refused" forever.
///
/// Renaming rather than deleting keeps the previous account alive for
/// [`unstash_store`], so a login that fails on a typo gives the active session
/// its Olm keys back instead of silently losing the history they decrypt. A
/// stash left behind by an interrupted attempt is dropped only when there is a
/// store in front of us to take its place: that store is the one the running
/// session (if any) actually uses, while the stash is all that is left of a
/// login that never finished.
pub fn stash_store(store: &Path) -> anyhow::Result<()> {
    let stash = stash_path(store);
    if !store.exists() {
        return Ok(());
    }
    if stash.exists() {
        remove_store(&stash)
            .with_context(|| format!("dropping the stashed store {}", stash.display()))?;
    }
    std::fs::rename(store, &stash)
        .with_context(|| format!("stashing the store {}", store.display()))?;
    Ok(())
}

/// Puts a stashed store back after a failed login.
///
/// Anything the failed attempt wrote to the store path is a half-built empty
/// or account-less directory -- its tokens were never saved -- so it is thrown
/// away in favour of the stash.
pub fn unstash_store(store: &Path) -> anyhow::Result<()> {
    let stash = stash_path(store);
    if !stash.exists() {
        return Ok(());
    }
    if store.exists() {
        remove_store(store).with_context(|| {
            format!(
                "dropping the store the failed attempt left {}",
                store.display()
            )
        })?;
    }
    std::fs::rename(&stash, store)
        .with_context(|| format!("restoring the stashed store {}", stash.display()))?;
    Ok(())
}

/// Throws the stash away after a successful login.
///
/// The stashed Olm account belongs to a device the new session has replaced;
/// its keys cannot decrypt anything the new device receives, and dropping it
/// here is what keeps an interrupted attempt from accumulating stores.
/// Best effort: a leftover stash is repaired by the next [`stash_store`].
pub fn drop_stash(store: &Path) {
    let stash = stash_path(store);
    if !stash.exists() {
        return;
    }
    match remove_store(&stash) {
        Ok(()) => {}
        Err(error) => {
            tracing::warn!(%error, path = %stash.display(), "could not drop the stashed store")
        }
    }
}

/// Logs in from scratch: builds the client, authenticates, saves the session.
///
/// The store is stashed for the duration (see [`stash_store`]): the client is
/// built on an empty one, and a failure puts the old store back before
/// returning the error, so `recover()` still finds the session that was active
/// before the attempt. The client is dropped before that rename, so no sqlite
/// handle outlives the store it was opened on.
pub async fn login_fresh(
    options: &Options,
    username: &str,
    password: &str,
    reporter: Option<Arc<Shared>>,
) -> anyhow::Result<Client> {
    stash_store(&options.state.store)?;
    let attempt = async {
        let client = build_client(options, reporter.clone()).await?;
        login(
            &client,
            &options.state.session,
            &options.config,
            username,
            password,
            reporter,
        )
        .await?;
        anyhow::Ok(client)
    }
    .await;

    match attempt {
        Ok(client) => {
            drop_stash(&options.state.store);
            Ok(client)
        }
        Err(error) => {
            unstash_store(&options.state.store)?;
            Err(error)
        }
    }
}

/// A session file, and the server that issued its token.
///
/// `matrix-sdk` sessions carry an access token but not the homeserver it
/// belongs to, while the daemon rebuilds its client from configuration on
/// every start. So the URL rides along inside the file: a login against
/// `--homeserver` still restores after a restart instead of being replayed
/// against the configured server and rejected. Files written before that field
/// existed read back as `None` and keep using the configuration.
pub struct SavedSession {
    pub session: MatrixSession,
    pub homeserver: Option<String>,
}

/// Reads the saved session, treating an absent or truncated file as "no session".
pub fn load_session(path: &Path) -> anyhow::Result<Option<SavedSession>> {
    if !path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read_to_string(path)?;
    match load_saved(&raw) {
        Ok(saved) => Ok(Some(saved)),
        Err(error) => {
            // Half-written (killed mid-write) is indistinguishable from corrupt.
            // Either way the user has to log in again, so treat it as absent and
            // leave the file for `aura doctor` to report.
            tracing::warn!(path = %path.display(), %error, "session file is unusable");
            Ok(None)
        }
    }
}

/// Parses one session file body.
///
/// The homeserver field is pulled out before the SDK sees the rest, so the
/// answer never depends on how `MatrixSession` treats unknown keys.
fn load_saved(raw: &str) -> anyhow::Result<SavedSession> {
    let mut value: serde_json::Value = serde_json::from_str(raw)?;
    let homeserver = value
        .as_object_mut()
        .and_then(|fields| fields.remove("homeserver"))
        .and_then(|url| match url {
            serde_json::Value::String(url) => Some(url),
            _ => None,
        });
    let session: MatrixSession = serde_json::from_value(value)?;
    Ok(SavedSession {
        session,
        homeserver,
    })
}

/// Writes the session with owner-only permissions.
///
/// The access token is a bearer credential: anyone who reads the file is
/// logged in as the user. The file is created mode `0600` from the start (see
/// below), and re-narrowed after the write for the case where an existing file
/// carried looser permissions from an older build.
pub fn save_session(path: &Path, session: &MatrixSession, homeserver: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // The SDK's own shape plus one field, kept beside the token it belongs to.
    let mut value = serde_json::to_value(session)?;
    let fields = value
        .as_object_mut()
        .context("a session serialises to a JSON object")?;
    fields.insert("homeserver".into(), homeserver.into());

    // `mode` applies only when the file is created, so a brand-new token is
    // never briefly world-readable; the explicit `set_permissions` afterwards
    // covers an existing file whose mode an older build left loose.
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&serde_json::to_vec_pretty(&value)?)?;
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
        step: SyncStep::Connecting,
        cached: false,
    };

    if let Err(error) = publish(options, &status) {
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
        .map(|saved| saved.session.meta.user_id.to_string())
        .unwrap_or_default();

    let status = Status {
        connected: false,
        revision: 1,
        user_id,
        ..Status::default()
    };

    publish(options, &status)?;
    Ok(status)
}

/// Writes the status file, unless the reader turned publishing off.
///
/// `status.json` exists for the Omarchy bar widget, so a machine without one can
/// keep the file out of the state directory with `publish_status = false`. Only
/// the file write is skipped: the in-memory status the socket serves is
/// unaffected, so the TUI and `aura status` still see the account.
pub fn publish(options: &Options, status: &Status) -> anyhow::Result<()> {
    if !options.config.publish_status {
        return Ok(());
    }
    write_status(&options.state.status, status)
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
    use super::{
        MatrixSession, Options, StatePaths, build_client, drop_stash, harden_store, publish,
        publish_disconnected, save_session, stash_store, unstash_store, write_status,
    };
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
            is_space: false,
            depth: 0,
            ..Default::default()
        }
    }

    #[test]
    fn a_saved_session_is_never_readable_by_another_user() {
        use std::os::unix::fs::PermissionsExt;

        // A brand-new file must be born 0600, not created 0644 and narrowed a
        // moment later: whoever reads it while it is loose is logged in as the
        // user whose token it holds.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        let raw = r#"{"user_id":"@u:example.org","device_id":"DEVICE","access_token":"tok"}"#;
        let session: MatrixSession = serde_json::from_str(raw).unwrap();

        save_session(&path, &session, "https://example.org").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "a fresh session file is owner-only"
        );

        // A file an older build left loose is narrowed on the next write.
        let loose = dir.path().join("loose.json");
        std::fs::write(&loose, b"{}").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_session(&loose, &session, "https://example.org").unwrap();
        assert_eq!(
            std::fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
            0o600,
            "an existing file is narrowed"
        );
    }

    #[test]
    fn hardening_the_store_narrows_every_sqlite_file() {
        use std::os::unix::fs::PermissionsExt;

        // `store.db/` is a directory of sqlite files, not a single file: the
        // SDK writes `matrix-sdk-*.sqlite3` beside their `-wal`/`-shm`
        // siblings, and the umask leaves them group- or world-readable. The
        // hardening must reach inside the directory, or a copied tree or backup
        // hands the device keys and history to whoever reads it.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.db");
        std::fs::create_dir(&store).unwrap();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o755)).unwrap();

        let state = store.join("matrix-sdk-state.sqlite3");
        std::fs::write(&state, b"").unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o644)).unwrap();

        let wal = store.join("matrix-sdk-state.sqlite3-wal");
        std::fs::write(&wal, b"").unwrap();
        std::fs::set_permissions(&wal, std::fs::Permissions::from_mode(0o644)).unwrap();

        harden_store(&store);

        assert_eq!(
            std::fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o700,
            "the store directory is owner-only"
        );
        assert_eq!(
            std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
            0o600,
            "the sqlite file is owner-only"
        );
        assert_eq!(
            std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
            0o600,
            "the -wal sibling is owner-only"
        );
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

    /// With `publish_status = false` the daemon still keeps a status in memory
    /// for the socket, but must not leave a `status.json` behind for the bar.
    #[test]
    fn publishing_off_keeps_the_status_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = options_in(dir.path());
        options.config.publish_status = false;

        publish(&options, &Status::default()).unwrap();
        publish_disconnected(&options, "no session");

        assert!(
            !options.state.status.exists(),
            "the file must not be written when publishing is off"
        );

        // Turning it back on writes again, so the switch is not sticky.
        options.config.publish_status = true;
        publish(&options, &Status::default()).unwrap();
        assert!(options.state.status.exists());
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
                is_space: false,
                depth: 0,
                ..Default::default()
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

    /// A store directory that remembers which account it held.
    fn store_with_marker(dir: &std::path::Path) -> std::path::PathBuf {
        let store = dir.join("store.db");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("account"), "device-07npZaaGex").unwrap();
        store
    }

    fn marker(store: &std::path::Path) -> String {
        std::fs::read_to_string(store.join("account")).unwrap()
    }

    #[test]
    fn stashing_moves_the_whole_store_aside() {
        // Regression: every login after the first failed with "the account in
        // the store doesn't match the account in the constructor" -- a fresh
        // login mints a new device, and matrix-sdk refuses to open a store
        // that still holds the old device's Olm account.
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_marker(dir.path());

        stash_store(&store).unwrap();

        assert!(
            !store.exists(),
            "the fresh login must not see the old account"
        );
        let stash = dir.path().join("store.db.bak");
        assert_eq!(
            marker(&stash),
            "device-07npZaaGex",
            "renamed, not deleted: the keys are still needed on failure"
        );
    }

    #[test]
    fn a_failed_login_gets_the_old_store_back() {
        // The failure path recovers the session that was active before the
        // attempt, and that session needs its Olm keys; the half-built store
        // the attempt left behind is not it.
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_marker(dir.path());
        stash_store(&store).unwrap();
        std::fs::create_dir_all(&store).unwrap();

        unstash_store(&store).unwrap();

        assert_eq!(marker(&store), "device-07npZaaGex");
        assert!(
            !dir.path().join("store.db.bak").exists(),
            "a restored stash must not linger"
        );
    }

    #[test]
    fn a_successful_login_drops_the_stash() {
        // The stashed Olm account belongs to a device the new session has
        // replaced; keeping it would pile one store up per interrupted attempt.
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_marker(dir.path());
        stash_store(&store).unwrap();

        drop_stash(&store);

        assert!(!dir.path().join("store.db.bak").exists());
    }

    #[test]
    fn an_interrupted_stash_is_repaired_instead_of_accumulated() {
        // A crash between the renames leaves a stash behind; the next attempt
        // must end with exactly one stash, holding the store in front of it.
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_marker(dir.path());
        let stash = dir.path().join("store.db.bak");
        std::fs::create_dir_all(&stash).unwrap();
        std::fs::write(stash.join("account"), "older").unwrap();

        stash_store(&store).unwrap();

        assert!(!store.exists());
        assert_eq!(
            marker(&stash),
            "device-07npZaaGex",
            "the store in use wins over a stash from a login that never finished"
        );
    }

    #[test]
    fn a_stash_with_no_store_in_front_of_it_is_left_alone() {
        // Crash right after the rename: the stash is all that remains of the
        // previous session's keys, and stashing again must not touch it --
        // only `unstash_store` (failure) or `drop_stash` (success) does.
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_marker(dir.path());
        stash_store(&store).unwrap();

        stash_store(&store).unwrap();

        assert_eq!(
            marker(&dir.path().join("store.db.bak")),
            "device-07npZaaGex"
        );
    }

    #[tokio::test]
    async fn a_built_client_subscribes_to_the_event_cache() {
        // The SDK spawns the task that persists room timelines only on the
        // first `subscribe()`, and computes `Room::latest_event` only for
        // rooms someone subscribed to. Without this line every preview in the
        // room list stays blank and nothing grows the history -- a runtime
        // failure no compile can catch, and one that took a real session to
        // notice. `build()` discovers nothing over the network for a plain
        // homeserver URL, so this stays an offline test.
        let dir = tempfile::tempdir().unwrap();
        let options = options_in(dir.path());

        let client = build_client(&options, None).await.expect("builds offline");

        assert!(
            client.event_cache().has_subscribed(),
            "build_client must subscribe, or sync responses are dropped on the floor"
        );
    }
}
