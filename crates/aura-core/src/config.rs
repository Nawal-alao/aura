//! Configuration.
//!
//! One account at a time. Any Matrix homeserver works; `matrix.org` is only the
//! default. The file is TOML under `~/.config/aura/config.toml`, but every field
//! has a default so an empty (or absent) file still runs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// XDG config home, falling back to `$HOME/.config`.
pub fn config_home_dir() -> PathBuf {
    config_home()
}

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

/// Creates `dir` and its parents, leaving the leaf at mode `0700` on Unix.
///
/// The state directory holds device keys and message history, so it is kept
/// owner-only rather than at the umask default. Existing modes are not widened:
/// `set_permissions` only ever narrows the leaf, and a directory that is already
/// `0700` is left as it is. Best effort, because a failure here should surface
/// from the caller's own I/O, not from a permissions tweak.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Creates the state directory if it is missing.
pub fn ensure_state_dir() -> std::io::Result<()> {
    ensure_private_dir(&state_dir())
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

/// Unix socket the TUI connects to, and the lock beside it.
///
/// `$XDG_RUNTIME_DIR` when it is set: a per-session directory that is already
/// `0700`. Without one — a daemon started outside a login session — the socket
/// goes under a private `run/` directory beside the state, which Aura creates
/// `0700`, rather than a predictable name in the world-writable `/tmp`.
pub fn socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir().join("run"));
    runtime.join("aura.sock")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The homeserver to log in to. Any Matrix homeserver works; the default is
    /// `https://matrix.org`.
    pub homeserver: String,
    /// The matrix id to offer at login.
    ///
    /// `aura login` uses it as the prompt's default when `--user` is absent, and
    /// the TUI's login screen opens with it filled in. Optional: with none set,
    /// the prompt starts empty and the TUI prefills from the last account it saw.
    pub username: Option<String>,
    /// Device name shown in the session list of other clients.
    pub device_name: String,

    /// Whether a notification is suppressed while its room is on screen.
    ///
    /// Off by default: a reader who is looking at the room has already seen the
    /// message, and a toast on top of it is noise. Turned on, the daemon still
    /// notifies unless the room is the one the TUI is focused on.
    pub notify_in_active_room: bool,
    /// How long a notification stays on screen, in milliseconds.
    ///
    /// `0` means "never expire", which is what the notification server's own
    /// default asks for. Passed to the notification helper as its expiry.
    pub notify_timeout_ms: i64,

    /// Whether the daemon writes `status.json` for the Omarchy bar widget.
    ///
    /// On by default; turn it off to keep the state directory free of the file
    /// on a machine that does not run the widget.
    pub publish_status: bool,

    /// Show a link's destination domain beside its label.
    ///
    /// On by default: the cost is a few cells on a line, and the benefit is
    /// that a reader can see where a link goes before following it, which is
    /// the only thing standing between them and a label that says `docs.rs`
    /// over a host that has never heard of it.
    #[serde(default = "default_true")]
    pub link_domain_hint: bool,

    /// The program that opens a link.
    ///
    /// The address is passed as an argument, never through a shell, so this is
    /// a program name and not a command line.
    #[serde(default = "default_link_opener")]
    pub link_opener: String,

    /// The program that opens attachments (media).
    ///
    /// Defaults to `xdg-open`. Some file types (HTML, SVG, executables,
    /// `.desktop` files) are not opened automatically; they require explicit
    /// confirmation.
    #[serde(default = "default_media_opener")]
    pub media_opener: String,

    /// Which theme to draw with.
    ///
    /// `"auto"` (the default) follows the active Omarchy theme and falls back to
    /// Aura's own dark theme on a machine without Omarchy. A built-in slug
    /// (for example `"catppuccin-mocha"`, `"gruvbox-dark"`) pins that theme
    /// regardless of the system. `"omarchy"` is an explicit "follow the system".
    #[serde(default = "default_theme")]
    pub theme: String,

    /// Which glyph opens a quoted message: `"box"`, `"ascii"` or `"nerd"`.
    ///
    /// The default is the box drawing pair `╭─`, which needs a UTF-8 locale; a
    /// terminal without one is answered with `>` whatever this says, because the
    /// alternative is a mojibake line at the top of every reply.
    #[serde(default = "default_reply_glyph")]
    pub reply_glyph: String,

    /// What colour the reply's glyphs take: `"sender"` or `"muted"`.
    #[serde(default = "default_reply_glyph_colour")]
    pub reply_glyph_colour: String,

    /// Whether actions in flight and placeholders animate.
    ///
    /// The spinner on a join, the loading skeleton's shimmer and the welcome
    /// banner's sweep all redraw without new data, so they are what a reader on
    /// a slow link or a low-power machine might want to hold still. On by
    /// default: a join is a network call that can take seconds, and a screen
    /// with no movement on it reads as a key that did nothing.
    #[serde(default = "default_true")]
    pub animations: bool,

    /// Whether the first-sync welcome banner is shown.
    ///
    /// The banner is the short ASCII art with the sync steps underneath,
    /// shown only on a fresh login (no local cache). It disappears as soon
    /// as the first rooms arrive. On by default; turn off for a quieter
    /// startup on machines where the visual is not wanted.
    #[serde(default = "default_true")]
    pub sync_banner: bool,

    /// Timeout for the first sync, in seconds.
    ///
    /// If the initial `/sync` takes longer than this, the welcome screen
    /// replaces the spinner with a clear error message and a retry key.
    /// Zero means no timeout (the sync runs indefinitely).
    #[serde(default = "default_sync_timeout")]
    pub sync_timeout_s: u64,

    /// Replace ambiguous-width symbols with ASCII equivalents.
    ///
    /// Some terminals render emoji, variation selectors, zero-width joiners
    /// and other symbols at inconsistent widths, which shifts the rest of
    /// the line. When enabled, these are normalized to safe ASCII
    /// representations before drawing. Off by default: most modern
    /// terminals handle them correctly, and the replacement changes the
    /// visual.
    #[serde(default)]
    pub ascii_icons: bool,

    /// Draw the body panels without borders.
    ///
    /// When enabled the room list, timeline and room info pane drop their
    /// borders and are told apart by their recessed surface colour, a one-column
    /// inner margin and a quiet vertical rule where the surfaces do not
    /// separate on their own. Overlay windows keep their borders. Off by
    /// default.
    #[serde(default)]
    pub frameless: bool,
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
            link_domain_hint: true,
            link_opener: default_link_opener(),
            media_opener: default_media_opener(),
            theme: default_theme(),
            reply_glyph: default_reply_glyph(),
            reply_glyph_colour: default_reply_glyph_colour(),
            animations: true,
            sync_banner: true,
            sync_timeout_s: default_sync_timeout(),
            ascii_icons: false,
            frameless: false,
        }
    }
}

/// The theme choice meaning "follow the system theme, with a built-in
/// fallback". Kept in a function so the serde default and `Config::default`
/// cannot disagree.
fn default_theme() -> String {
    "auto".to_string()
}

fn default_reply_glyph() -> String {
    "box".to_string()
}

fn default_reply_glyph_colour() -> String {
    "sender".to_string()
}

fn default_sync_timeout() -> u64 {
    60
}

/// Which glyph opens a quoted message, and the rail that carries a long one
/// down to a second row.
///
/// The rail is a different glyph from the opener because it answers a different
/// question: the `╭─` says "this is a reference to something", the `│` says "the
/// same reference, continued". One box drawing column does both for free,
/// because `─` sits one cell to the right of `╭` and the rail below it lines up
/// with the text that follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyGlyph {
    /// `╭─`, with `│` under it.
    #[default]
    Box,
    /// `>`, which a terminal with no UTF-8 locale can still draw.
    Ascii,
    /// A nerd-font icon (`nf-md-reply`), for a terminal with one loaded.
    Nerd,
}

impl ReplyGlyph {
    /// Resolves the configured spelling, for the terminal this is running on.
    ///
    /// Two steps: the spelling names a preset, and the terminal may demote it to
    /// ascii -- see [`ReplyGlyph::for_locale`]. Split so the first can be tested
    /// without depending on the locale the test happens to run under.
    pub fn resolve(choice: &str) -> Self {
        Self::preset(choice).for_locale()
    }

    /// The preset the spelling names, ignoring what the terminal can draw.
    fn preset(choice: &str) -> Self {
        match choice.trim() {
            "ascii" => Self::Ascii,
            "nerd" => Self::Nerd,
            _ => Self::Box,
        }
    }

    /// The glyph itself, drawn immediately before the quoted author.
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Box => "\u{256d}\u{2500}", // ╭─
            Self::Ascii => ">",
            Self::Nerd => "\u{f045a}", //
        }
    }

    /// The glyph that starts the second row of a long quote.
    pub fn rail(self) -> &'static str {
        match self {
            // The box preset's rail is the box drawing stem, one column left of
            // the `─`, so the continued text lines up under the first row's. The
            // ascii and nerd presets have no stem of their own to match, so they
            // borrow it rather than draw nothing at all.
            Self::Box => "\u{2502}", // │
            Self::Ascii | Self::Nerd => ">",
        }
    }

    /// Falls back to ascii unless the locale names a UTF-8 encoding.
    ///
    /// A box drawing character in a `POSIX` locale arrives as two bytes of
    /// mojibake, which is worse than a plain `>`. The rule is deliberately about
    /// the locale rather than the terminal: `LANG` is what a terminal inherits
    /// and what a reader can actually see and change.
    fn for_locale(self) -> Self {
        if self == Self::Ascii {
            return self;
        }
        if locale_is_utf8(first_locale().as_deref()) {
            return self;
        }
        Self::Ascii
    }
}

/// What colour the glyphs and the rail of a quoted message are drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyGlyphColour {
    /// The quoted author's own colour, quieted down. The default: a reply reads
    /// as a continuation of the person who wrote it.
    #[default]
    Sender,
    /// The theme's own muted grey, for readers who want the glyphs to recede
    /// behind every author.
    Muted,
}

impl ReplyGlyphColour {
    /// Resolves the configured spelling; an unknown value answers `Sender`.
    pub fn resolve(choice: &str) -> Self {
        match choice.trim() {
            "muted" => Self::Muted,
            _ => Self::Sender,
        }
    }
}

/// The first locale the process was handed: `LC_ALL` overrides `LC_CTYPE`,
/// which overrides `LANG`, and the first one *set* wins. None set at all is
/// the POSIX locale, which is not UTF-8.
fn first_locale() -> Option<String> {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty())
        .map(|value| value.trim().to_owned())
}

/// Whether this terminal's locale can draw UTF-8 glyphs.
///
/// The spinner and the reply glyph both need the same answer, and the rule is
/// subtle enough (three variables, a POSIX default) that it lives in one place
/// rather than being spelled twice.
pub fn terminal_is_utf8() -> bool {
    locale_is_utf8(first_locale().as_deref())
}

/// True when the terminal advertises 24-bit ("truecolor") support.
///
/// The shimmer and every theme colour are drawn as `Color::Rgb`, which needs a
/// truecolor terminal to land exactly. The check is the conventional one:
/// `COLORTERM` naming `truecolor` or `24bit`, or a `TERM` that carries the same
/// words. A terminal that does not advertise it still gets the UI, just without
/// the moving highlight -- a silent mis-render is worse than a still frame.
pub fn terminal_is_truecolor() -> bool {
    let names_truecolor = |value: &std::ffi::OsStr| {
        let value = value.to_string_lossy().to_ascii_lowercase();
        value.contains("truecolor") || value.contains("24bit")
    };
    if std::env::var_os("COLORTERM").is_some_and(|value| names_truecolor(&value)) {
        return true;
    }
    std::env::var_os("TERM").is_some_and(|value| names_truecolor(&value))
}

/// True when `locale` names a UTF-8 encoding.
///
/// Matches the spellings a `locale` command actually prints: `en_US.UTF-8`,
/// `en_US.utf8`, and the bare `C.UTF-8`. Anything else -- `POSIX`, `C`, an
/// `ANSI_X3.4-1968` from a stripped-down container -- is treated as not UTF-8,
/// because a box drawing character there is mojibake.
fn locale_is_utf8(locale: Option<&str>) -> bool {
    let Some(locale) = locale else {
        return false;
    };
    let locale = locale.to_ascii_lowercase().replace('_', "-");
    locale.contains("utf-8") || locale.contains("utf8")
}

/// Returns the first command from env var, else fallback.
fn first_command_from_env(var: &str, fallback: &str) -> String {
    std::env::var(var).unwrap_or_else(|_| fallback.to_string())
}

/// Both link options want to be on unless the reader turned them off, so the
/// default has to live in a function: `#[serde(default)]` on a `bool` alone
/// would make an absent key read as `false`, which is the safe-looking answer
/// and the wrong one.
fn default_true() -> bool {
    true
}

/// The opener the desktop already uses, falling back to `xdg-open` for a
/// terminal started outside a session.
fn default_link_opener() -> String {
    first_command_from_env("BROWSER", "xdg-open")
}

fn default_media_opener() -> String {
    first_command_from_env("BROWSER", "xdg-open")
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
        // A username of only spaces is a key someone set to nothing; treat it as
        // absent so the prompt default is not a blank-looking prefill.
        if self
            .username
            .as_ref()
            .is_some_and(|name| name.trim().is_empty())
        {
            self.username = None;
        }
        if self.device_name.trim().is_empty() {
            self.device_name = "aura".to_string();
        }
        if self.homeserver.trim().is_empty() {
            self.homeserver = "https://matrix.org".to_string();
        }
        if self.theme.trim().is_empty() {
            self.theme = default_theme();
        }
        // A blank opener would make `Command::new("")` fail at the worst moment
        // (the reader asked to open something); fall back to the desktop default.
        if self.link_opener.trim().is_empty() {
            self.link_opener = default_link_opener();
        }
        if self.media_opener.trim().is_empty() {
            self.media_opener = default_media_opener();
        }
        // A typo in either reply key would silently fall back to the default,
        // which is indistinguishable from a reader who never set it. Normalising
        // the spelling here keeps the file honest about what is in force.
        self.reply_glyph = match self.reply_glyph.trim() {
            "box" | "ascii" | "nerd" => self.reply_glyph.trim().to_string(),
            _ => default_reply_glyph(),
        };
        self.reply_glyph_colour = match self.reply_glyph_colour.trim() {
            "sender" | "muted" => self.reply_glyph_colour.trim().to_string(),
            _ => default_reply_glyph_colour(),
        };
        self
    }
}

/// Saves the chosen theme, leaving every other key in the file alone.
///
/// The file is edited as a TOML table rather than by round-tripping [`Config`],
/// so a key this build does not know about -- or one written by hand -- is not
/// dropped just because the reader picked a theme. Comments are not preserved:
/// TOML parsing is lossy, and inventing a comment-preserving writer for one
/// setting is not worth the surface.
pub fn save_theme(choice: &str) -> Result<(), ConfigError> {
    save_theme_to(&config_path(), choice)
}

/// Writes `theme = "<choice>"` into `path`, creating it (and its directory) if
/// needed. Split from [`save_theme`] so a test can point it at a temp file.
pub fn save_theme_to(path: &Path, choice: &str) -> Result<(), ConfigError> {
    let mut table: toml::Table = if path.exists() {
        let source =
            std::fs::read_to_string(path).map_err(|source| ConfigError::io(path, source))?;
        source.parse().map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?
    } else {
        toml::Table::new()
    };
    table.insert("theme".to_string(), toml::Value::String(choice.to_string()));

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::io(path, source))?;
    }
    let encoded = toml::to_string_pretty(&table).map_err(|source| ConfigError::Encode {
        path: path.to_path_buf(),
        source,
    })?;
    std::fs::write(path, encoded).map_err(|source| ConfigError::io(path, source))?;
    Ok(())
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
    #[error("encoding {path}: {source}")]
    Encode {
        path: PathBuf,
        #[source]
        source: toml::ser::Error,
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
    use super::{Config, ReplyGlyph, locale_is_utf8};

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
            "device_name = \"aura-tui\"\npublish_status = false\nnotify_timeout_ms = 2500\nnotify_in_active_room = true\nusername = \"@ana:matrix.org\"\nlink_opener = \"firefox\"\nmedia_opener = \"mpv\"\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.device_name, "aura-tui");
        assert!(!config.publish_status);
        assert_eq!(config.notify_timeout_ms, 2500);
        assert!(config.notify_in_active_room);
        assert_eq!(config.username.as_deref(), Some("@ana:matrix.org"));
        assert_eq!(config.link_opener, "firefox");
        assert_eq!(config.media_opener, "mpv");
    }

    #[test]
    fn a_blank_opener_falls_back_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "link_opener = \"  \"\nmedia_opener = \"\"\n").unwrap();
        let config = Config::load_from(&path).unwrap();
        assert!(!config.link_opener.trim().is_empty());
        assert!(!config.media_opener.trim().is_empty());
    }

    #[test]
    fn a_blank_username_is_treated_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "username = \"   \"\n").unwrap();
        assert!(Config::load_from(&path).unwrap().username.is_none());
    }

    /// The `shell` key used to be parsed and never read; a file that still
    /// carries it is now a loud unknown-key error rather than a silent no-op.
    #[test]
    fn the_removed_shell_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "shell = \"/bin/bash\"\n").unwrap();
        assert!(Config::load_from(&path).is_err());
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

    #[test]
    fn theme_defaults_to_following_the_system() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_from(&dir.path().join("config.toml")).unwrap();
        assert_eq!(config.theme, "auto");
    }

    /// Animations are on unless the reader says otherwise: an absent key is a
    /// machine that wants the default spinner, and only an explicit `false`
    /// holds it still.
    #[test]
    fn animations_default_to_on_and_can_be_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent.toml");
        assert!(Config::load_from(&absent).unwrap().animations);

        let path = dir.path().join("config.toml");
        std::fs::write(&path, "animations = false\n").unwrap();
        assert!(!Config::load_from(&path).unwrap().animations);
    }
    #[test]
    fn a_blank_theme_is_repaired_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "theme = \"  \"\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().theme, "auto");
    }

    #[test]
    fn saving_the_theme_leaves_the_other_keys_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "device_name = \"aura-tui\"\nnotify_timeout_ms = 1000\n",
        )
        .unwrap();

        super::save_theme_to(&path, "terracotta").unwrap();

        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.theme, "terracotta");
        assert_eq!(config.device_name, "aura-tui");
        assert_eq!(config.notify_timeout_ms, 1000);
    }

    #[test]
    fn saving_the_theme_creates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.toml");
        super::save_theme_to(&path, "burnt-orange").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().theme, "burnt-orange");
    }

    /// The reply glyph is a spelling mistake away from being nothing: a config
    /// that says `box-drawing` would otherwise draw neither `╭─` nor `>` and
    /// quote lines would lose their opening, with nothing to say why.
    #[test]
    fn a_typo_in_either_reply_key_falls_back_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "reply_glyph = \"box-drawing\"\nreply_glyph_colour = \"colour\"\n",
        )
        .unwrap();
        let config = Config::load_from(&path).unwrap();
        assert_eq!(config.reply_glyph, "box");
        assert_eq!(config.reply_glyph_colour, "sender");

        // A correct spelling survives, trimmed and untouched.
        std::fs::write(&path, "reply_glyph = \" ascii \"\n").unwrap();
        assert_eq!(Config::load_from(&path).unwrap().reply_glyph, "ascii");
    }

    #[test]
    fn the_reply_glyphs_are_the_three_presets() {
        assert_eq!(super::ReplyGlyph::Box.glyph(), "╭─");
        assert_eq!(super::ReplyGlyph::Box.rail(), "│");
        assert_eq!(super::ReplyGlyph::Ascii.glyph(), ">");
        assert_eq!(super::ReplyGlyph::Ascii.rail(), ">");
        // The nerd preset is a nerd-font codepoint, not a character that would
        // render as tofu on a machine without one.
        assert_eq!(super::ReplyGlyph::Nerd.glyph(), "\u{f045a}");
        assert_eq!(super::ReplyGlyph::Nerd.glyph().chars().count(), 1);
    }

    #[test]
    fn an_unknown_reply_glyph_spelling_answers_the_box_preset() {
        // The preset, not the terminal's answer for it: this must not depend on
        // the locale the test happens to run under, which is why `preset` and
        // `for_locale` are separate steps.
        assert_eq!(ReplyGlyph::preset(""), ReplyGlyph::Box);
        assert_eq!(ReplyGlyph::preset("nonsense"), ReplyGlyph::Box);
        assert_eq!(ReplyGlyph::preset("ascii"), ReplyGlyph::Ascii);
        assert_eq!(ReplyGlyph::preset("nerd"), ReplyGlyph::Nerd);
    }

    /// The one rule that cannot be checked from a fixed value: the box glyph is
    /// only safe in a locale that says UTF-8, and `>` is what anything else
    /// gets. Pure function, so no environment is touched.
    #[test]
    fn a_posix_locale_gets_ascii_and_a_utf8_one_keeps_the_box() {
        let utf8 = locale_is_utf8(Some("en_US.UTF-8"));
        assert!(utf8, "en_US.UTF-8 is UTF-8");
        assert!(
            locale_is_utf8(Some("C.utf8")),
            "utf8 without the dash is UTF-8"
        );
        assert!(
            !locale_is_utf8(Some("C")),
            "the POSIX locale draws mojibake, so it is not UTF-8"
        );
        assert!(!locale_is_utf8(None), "nothing set at all is the C locale");
    }

    #[test]
    fn the_reply_glyph_colour_has_two_presets() {
        assert_eq!(
            super::ReplyGlyphColour::resolve(""),
            super::ReplyGlyphColour::Sender
        );
        assert_eq!(
            super::ReplyGlyphColour::resolve("muted"),
            super::ReplyGlyphColour::Muted
        );
        assert_eq!(
            super::ReplyGlyphColour::resolve("sender"),
            super::ReplyGlyphColour::Sender
        );
    }
}
