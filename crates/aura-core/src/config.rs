//! Configuration.
//!
//! One account, per the project's scope decision: `matrix.org` only. The file
//! is TOML under `~/.config/aura/config.toml`, but every field has a default so
//! an empty (or absent) file still runs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// XDG config home, falling back to `$HOME/.config`.
fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"))
}

/// XDG state home, falling back to `$HOME/.local/state`.
///
/// `XDG_STATE_HOME` is already the state directory; appending `.local/state`
/// again would produce `~/.local/state/.local/state`, which silently loses the
/// theme. See `aura-theme`'s `resolve_state_dir` for the same guard on the
/// Omarchy side.
fn state_home() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/state"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/state"))
}

pub fn config_path() -> PathBuf {
    config_home().join("aura/config.toml")
}

/// User key bindings, layered over the built-in defaults.
pub fn keymap_path() -> PathBuf {
    config_home().join("aura/keymap.toml")
}

/// Directory holding the matrix-sdk sqlite store and the Olm machine state.
pub fn state_dir() -> PathBuf {
    state_home().join("aura")
}

pub fn store_path() -> PathBuf {
    state_dir().join("store.db")
}

/// Login tokens, written once by `aura login` and read by the daemon.
///
/// The SDK persists sync state and device keys in the sqlite store, but **not**
/// the access or refresh token: those belong to the application. Without this
/// file every daemon restart would be a fresh login and a brand new device,
/// which contacts see as an unverified session.
///
/// Created with mode `0600`; it is a bearer credential.
pub fn session_path() -> PathBuf {
    state_dir().join("session.json")
}

/// Written by the daemon and polled by the Omarchy bar widget.
///
/// Written in place (truncate + write) rather than via a temp-file rename: the
/// QML `FileView` watches this path, and a rename would break the watch the same
/// way Omarchy's own theme swap does.
pub fn status_path() -> PathBuf {
    state_dir().join("status.json")
}

/// Unix socket the TUI connects to.
pub fn socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    runtime.join("aura.sock")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Only `https://matrix.org` is supported for now.
    pub homeserver: String,
    /// User id used to offer the right identity on first login.
    pub username: Option<String>,
    /// Device name shown in the session list of other clients.
    pub device_name: String,

    /// Log only rooms the user is currently in. Reduces notification noise.
    pub notify_in_active_room: bool,
    /// Seconds a desktop toast stays up. `0` means "never expire".
    pub notify_timeout_ms: i64,

    /// Write `status.json` for the bar widget.
    pub publish_status: bool,

    /// Shell to run for command-mode actions (`:!cmd`).
    pub shell: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            homeserver: "https://matrix.org".to_string(),
            username: None,
            device_name: "aura".to_string(),
            notify_in_active_room: false,
            notify_timeout_ms: 5_000,
            publish_status: true,
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let source =
            std::fs::read_to_string(path).map_err(|source| ConfigError::io(path, source))?;
        let config: Self = toml::from_str(&source).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(config.sanitised())
    }

    /// Clamps values that would misbehave at runtime.
    ///
    /// A negative toast timeout would be passed to D-Bus as-is and rejected by
    /// the notification server, so the bound lives here rather than at each
    /// call site.
    fn sanitised(mut self) -> Self {
        self.notify_timeout_ms = self.notify_timeout_ms.max(0);
        if self.device_name.trim().is_empty() {
            self.device_name = "aura".to_string();
        }
        if self.homeserver.trim().is_empty() {
            self.homeserver = "https://matrix.org".to_string();
        }
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

impl ConfigError {
    /// Wraps an I/O failure with the path that produced it.
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn missing_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_from(&dir.path().join("absent.toml")).unwrap();
        assert_eq!(config.homeserver, "https://matrix.org");
        assert!(config.username.is_none());
        assert!(config.publish_status);
    }

    #[test]
    fn empty_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.device_name, "aura");
    }

    #[test]
    fn reads_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "device_name = \"aura-tui\"\npublish_status = false\nnotify_timeout_ms = 2500\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.device_name, "aura-tui");
        assert!(!config.publish_status);
        assert_eq!(config.notify_timeout_ms, 2500);
    }

    #[test]
    fn clamps_negative_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "notify_timeout_ms = -1\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().notify_timeout_ms, 0);
    }

    #[test]
    fn repairs_blank_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "device_name = \"  \"\nhomeserver = \"\"\n").unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.device_name, "aura");
        assert_eq!(config.homeserver, "https://matrix.org");
    }

    #[test]
    fn rejects_unknown_keys() {
        // A typo'd key silently ignored is worse than a loud failure here.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "device_nme = \"typo\"\n").unwrap();
        assert!(Config::load_from(&path).is_err());
    }

    #[test]
    fn rejects_malformed_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "device_name = \n").unwrap();
        assert!(Config::load_from(&path).is_err());
    }
}
