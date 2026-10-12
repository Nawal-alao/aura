//! Watches the active Omarchy theme for changes.
//!
//! # Why this is not a plain inotify on colors.toml
//!
//! `omarchy-theme-set` rebuilds the active theme in a staging directory and
//! swaps it in with:
//!
//! ```text
//! rm -rf current/theme
//! mv current/next-theme current/theme
//! ```
//!
//! Any watch registered inside `current/theme/` dies with the old directory, so
//! the colours file cannot be watched directly.
//!
//! `current/theme.name` is different: it lives in `current/`, whose inode is
//! stable, and it is rewritten in place via `O_TRUNC`. So we watch the stable
//! parent directory, filter events down to `theme.name`, and re-read the colours
//! file by path afterwards. See `~/.local/state/omarchy/current/` on a live
//! system to confirm the layout.
//!
//! A [`PollingWatcher`] is provided as a fallback for filesystems where inotify
//! is unreliable (some network mounts, container overlays).

use std::path::{Path, PathBuf};
use std::time::Duration;

use std::sync::mpsc::Receiver;

use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::palette::{Mode, Palette};
use crate::theme::Theme;

/// Omarchy's resolved-theme state directory.
fn state_dir() -> PathBuf {
    resolve_state_dir(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .unwrap_or_else(|| PathBuf::from("/nonexistent/omarchy/current"))
}

/// Resolves `omarchy/current` from the environment, if there is one.
///
/// Both branches must end up at the same place. `XDG_STATE_HOME` is *already*
/// the state directory, so it only needs `omarchy/current` appended; joining
/// `.local/state` onto it again would produce
/// `~/.local/state/.local/state/omarchy/current` and silently never find a
/// theme on any machine that sets the variable.
fn resolve_state_dir(
    xdg_state_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let base = match (xdg_state_home, home) {
        (Some(state), _) if !state.is_empty() => PathBuf::from(state),
        (_, Some(home)) if !home.is_empty() => PathBuf::from(home).join(".local/state"),
        // No environment at all: let the caller fall back to a harmless path.
        _ => return None,
    };
    Some(base.join("omarchy/current"))
}

/// Where the live theme lives, plus the slug file that signals a change.
#[derive(Debug, Clone)]
pub struct Paths {
    pub current: PathBuf,
    pub theme_name: PathBuf,
    pub colors: PathBuf,
}

impl Paths {
    pub fn omarchy() -> Self {
        let current = state_dir();
        Self {
            theme_name: current.join("theme.name"),
            colors: current.join("theme/colors.toml"),
            current,
        }
    }

    /// Builds paths under an arbitrary root, for tests.
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        let current = root.into();
        Self {
            theme_name: current.join("theme.name"),
            colors: current.join("theme/colors.toml"),
            current,
        }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Self::omarchy()
    }
}

/// The active theme slug, e.g. `hackerman`.
///
/// This is the machine form. `omarchy theme current` is human-facing and lossy
/// (`hbg3-theme` becomes `Hbg3 Theme`), so it cannot round-trip for comparison.
pub fn active_slug(paths: &Paths) -> Option<String> {
    let raw = std::fs::read_to_string(&paths.theme_name).ok()?;
    let slug = raw.trim().to_string();
    (!slug.is_empty() && slug != "Unknown").then_some(slug)
}

/// Loads and resolves the active theme.
///
/// Falls back to [`Theme::default`] when Omarchy is absent or the file is
/// unreadable, so a broken theme never blanks the UI.
pub fn load(paths: &Paths) -> Theme {
    load_with_slug(paths).map_or_else(Theme::default, |(theme, _)| theme)
}

/// Same as [`load`], also returning the slug that was loaded.
pub fn load_with_slug(paths: &Paths) -> Option<(Theme, String)> {
    let slug = active_slug(paths);
    let source = std::fs::read_to_string(&paths.colors).ok()?;
    let palette = Palette::parse(&source).ok()?;
    Some((Theme::from_palette(&palette), slug.unwrap_or_default()))
}

/// A resolved theme together with where it came from, for the status line.
#[derive(Debug, Clone)]
pub struct LoadedTheme {
    pub theme: Theme,
    pub slug: Option<String>,
    /// The resolved palette, for widgets that want raw keys.
    pub palette: Option<Palette>,
}

impl LoadedTheme {
    pub fn mode(&self) -> Mode {
        self.theme.mode
    }
}

/// Reloads with full detail. Used by `aura theme show`.
pub fn load_detailed(paths: &Paths) -> LoadedTheme {
    let slug = active_slug(paths);
    let palette = std::fs::read_to_string(&paths.colors)
        .ok()
        .and_then(|s| Palette::parse(&s).ok());
    match palette {
        Some(palette) => LoadedTheme {
            theme: Theme::from_palette(&palette),
            slug,
            palette: Some(palette),
        },
        None => LoadedTheme {
            theme: Theme::default(),
            slug,
            palette: None,
        },
    }
}

/// The config value that means "follow the active Omarchy theme".
pub const OMARCHY_CHOICE: &str = "omarchy";

/// The config value that means "decide for me": follow Omarchy when it is
/// present, otherwise use the default built-in.
pub const AUTO_CHOICE: &str = "auto";

/// One selectable theme, as the picker shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Value written to the config and passed to [`load_choice`].
    pub slug: String,
    /// Name shown in the list.
    pub name: String,
    /// One line of detail, drawn beside the name.
    pub detail: String,
}

/// Every theme the reader can choose from.
///
/// The built-ins always come first; the active Omarchy theme is offered only
/// when one is present, and it carries the real slug as its detail so the
/// picker can name the system theme instead of a generic "system".
pub fn choices(paths: &Paths) -> Vec<Choice> {
    let mut list: Vec<Choice> = crate::builtin::BUILTINS
        .iter()
        .map(|theme| Choice {
            slug: theme.slug.to_string(),
            name: theme.name.to_string(),
            detail: theme.description.to_string(),
        })
        .collect();

    if let Some(slug) = active_slug(paths) {
        list.push(Choice {
            slug: OMARCHY_CHOICE.to_string(),
            name: "Omarchy".to_string(),
            detail: format!("follow the system theme ({slug})"),
        });
    }

    list
}

/// Resolves the theme named by a config value.
///
/// `choice` is either a built-in slug, [`OMARCHY_CHOICE`] / [`AUTO_CHOICE`], or
/// anything else (treated as "follow Omarchy"). Following Omarchy falls back to
/// the default built-in when no Omarchy theme is installed, so a plain machine
/// still gets a finished look instead of the bare fallback palette.
pub fn load_choice(choice: &str, paths: &Paths) -> LoadedTheme {
    if let Some(theme) = crate::builtin::builtin(choice) {
        return LoadedTheme {
            theme: theme.theme(),
            slug: Some(theme.slug.to_string()),
            palette: Some(theme.palette()),
        };
    }

    let detailed = load_detailed(paths);
    if detailed.palette.is_some() {
        return detailed;
    }
    fallback_builtin()
}

/// The default built-in, used whenever neither the config nor the system names
/// a usable theme.
fn fallback_builtin() -> LoadedTheme {
    let theme = crate::builtin::builtin(crate::builtin::DEFAULT_SLUG)
        .expect("the default slug names a built-in");
    LoadedTheme {
        theme: theme.theme(),
        slug: Some(theme.slug.to_string()),
        palette: Some(theme.palette()),
    }
}

/// Streams theme changes.
///
/// Construction does not fail: if the Omarchy state directory is missing the
/// watcher still runs and simply never fires, so Aura stays usable on a
/// non-Omarchy machine instead of refusing to start.
///
/// The receiver is held alongside the watcher on purpose. `notify` sends events
/// over an `mpsc` channel owned by this struct; dropping either half silently
/// stops delivery for the rest of the session.
pub struct ThemeWatcher {
    paths: Paths,
    inner: Option<Watching>,
}

struct Watching {
    /// Held to keep the inotify backend thread alive.
    _watcher: RecommendedWatcher,
    receiver: Receiver<Result<Event, notify::Error>>,
}

impl ThemeWatcher {
    /// Starts watching. The current theme is *not* emitted; callers should load
    /// it once at startup.
    pub fn start(paths: Paths) -> Self {
        let inner = start_inotify(&paths);
        Self { paths, inner }
    }

    /// True when inotify is actually active, as opposed to degrading to
    /// no-op. Reported in `aura doctor`.
    pub fn is_watching(&self) -> bool {
        self.inner.is_some()
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Blocks until the theme changes, then returns the reloaded theme.
    ///
    /// `None` means the watcher shut down. If the reload races Omarchy's
    /// directory swap and the file is briefly missing, this retries a few times
    /// before giving up — see the `ENOENT` window between the `rm` and the `mv`.
    pub fn next_change(&mut self) -> Option<Theme> {
        let watching = self.inner.as_mut()?;
        loop {
            // Watch errors mean a watch could not be registered; treat them as
            // non-fatal and keep waiting rather than ending the session.
            // A disconnected channel means the watcher is gone; a watch error
            // means one path failed to register. Neither is fatal, so skip
            // rather than ending the session.
            let event = match watching.receiver.recv() {
                Ok(Ok(event)) => event,
                Ok(Err(error)) => {
                    tracing::debug!(%error, "theme watch error");
                    continue;
                }
                Err(_) => return None,
            };
            if !is_theme_name_event(&event, &self.paths) {
                continue;
            }
            if let Some(theme) = reload_with_retry(&self.paths) {
                return Some(theme);
            }
        }
    }

    /// Drains any pending change without blocking, returning the newest theme.
    ///
    /// Used by the event loop: `crossterm::poll` timing out means no key was
    /// pressed, which is the only opportunity to notice a theme switch — the
    /// shell does not send us an event for it.
    pub fn next_change_nonblocking(&mut self) -> Option<Theme> {
        let watching = self.inner.as_mut()?;
        let mut latest = None;
        while let Ok(result) = watching.receiver.try_recv() {
            let Ok(event) = result else { continue };
            if is_theme_name_event(&event, &self.paths)
                && let Some(theme) = reload_with_retry(&self.paths)
            {
                latest = Some(theme);
            }
        }
        latest
    }
}

/// Registers the inotify watch on the stable parent directory.
fn start_inotify(paths: &Paths) -> Option<Watching> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut watcher = RecommendedWatcher::new(
        sender,
        Config::default().with_poll_interval(Duration::from_secs(2)),
    )
    .ok()?;

    // Watching the non-recursive parent is the whole trick: this directory
    // survives theme swaps.
    watcher
        .watch(&paths.current, RecursiveMode::NonRecursive)
        .ok()?;

    Some(Watching {
        _watcher: watcher,
        receiver,
    })
}

fn is_theme_name_event(event: &Event, paths: &Paths) -> bool {
    if !matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        return false;
    }

    event.paths.iter().any(|path| {
        // Theme swaps also touch `background` and the staged `next-theme`
        // directory; only the slug file means "the active theme changed".
        path.file_name() == paths.theme_name.file_name()
    })
}

/// Re-reads the theme, tolerating the gap in Omarchy's directory swap.
fn reload_with_retry(paths: &Paths) -> Option<Theme> {
    const ATTEMPTS: usize = 5;
    const DELAY: Duration = Duration::from_millis(40);

    for attempt in 0..ATTEMPTS {
        match std::fs::read_to_string(&paths.colors) {
            Ok(source) => match Palette::parse(&source) {
                Ok(palette) => return Some(Theme::from_palette(&palette)),
                Err(error) => {
                    tracing::debug!(%error, attempt, "theme colours file did not parse");
                }
            },
            Err(error) => {
                tracing::trace!(%error, attempt, "theme colours file not readable yet");
            }
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(DELAY);
        }
    }

    tracing::warn!("giving up on theme reload, keeping the default palette");
    Some(Theme::default())
}

/// Fallback for environments where inotify is unavailable or unreliable.
///
/// Compares the slug and the colours file's mtime, so `omarchy-theme-refresh`
/// (which re-renders the same theme) is detected too.
pub struct PollingWatcher {
    paths: Paths,
    last_slug: Option<String>,
    last_modified: Option<std::time::SystemTime>,
    interval: Duration,
}

impl PollingWatcher {
    pub fn new(paths: Paths) -> Self {
        let last_modified = file_modified(&paths.colors);
        Self {
            last_slug: active_slug(&paths),
            last_modified,
            paths,
            interval: Duration::from_secs(1),
        }
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Sleeps for one interval, returning the new theme if anything moved.
    pub fn poll(&mut self) -> Option<Theme> {
        std::thread::sleep(self.interval);

        let slug = active_slug(&self.paths);
        let modified = file_modified(&self.paths.colors);
        if slug == self.last_slug && modified == self.last_modified {
            return None;
        }

        self.last_slug = slug;
        self.last_modified = modified;
        reload_with_retry(&self.paths)
    }
}

fn file_modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

#[cfg(test)]
mod tests {
    use super::{
        AUTO_CHOICE, Paths, PollingWatcher, ThemeWatcher, choices, load, load_choice,
        load_detailed, resolve_state_dir,
    };
    use crate::color::Rgb;
    use std::ffi::OsStr;
    use std::fs;

    #[test]
    fn choice_resolves_a_builtin_by_slug() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        let loaded = load_choice("burnt-orange", &paths);
        assert_eq!(loaded.slug.as_deref(), Some("burnt-orange"));
        // A dark built-in, resolved to a real background even with no Omarchy.
        assert!(loaded.theme.background.luminance() < 0.5);
        assert!(loaded.palette.is_some());
    }

    #[test]
    fn following_omarchy_falls_back_to_the_default_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        // No colors.toml at all: "auto" must still yield a finished theme
        // rather than an empty pane or the bare fallback.
        let loaded = load_choice(AUTO_CHOICE, &paths);
        assert_eq!(loaded.slug.as_deref(), Some(crate::builtin::DEFAULT_SLUG));
        assert!(loaded.palette.is_some());
    }

    #[test]
    fn omarchy_is_only_offered_when_a_theme_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        let without: Vec<String> = choices(&paths).into_iter().map(|c| c.slug).collect();
        assert_eq!(without.len(), crate::builtin::BUILTINS.len());
        assert!(!without.contains(&super::OMARCHY_CHOICE.to_string()));

        let (_dir, paths) = fixture("hackerman", DARK);
        let with: Vec<String> = choices(&paths).into_iter().map(|c| c.slug).collect();
        assert_eq!(with.len(), crate::builtin::BUILTINS.len() + 1);
        assert_eq!(with.last().map(String::as_str), Some(super::OMARCHY_CHOICE));
    }

    #[test]
    fn xdg_state_home_and_home_resolve_to_the_same_directory() {
        // Regression: `XDG_STATE_HOME` is already the state directory, so it
        // must only gain `omarchy/current`. Joining `.local/state` onto it as
        // well produced `~/.local/state/.local/state/omarchy/current`, and the
        // theme silently never loaded.
        let from_xdg = resolve_state_dir(
            Some(OsStr::new("/home/ana/.local/state")),
            Some(OsStr::new("/home/ana")),
        )
        .unwrap();
        let from_home = resolve_state_dir(None, Some(OsStr::new("/home/ana"))).unwrap();

        assert_eq!(from_xdg, from_home);
        assert_eq!(
            from_xdg,
            std::path::PathBuf::from("/home/ana/.local/state/omarchy/current")
        );
    }

    #[test]
    fn an_empty_xdg_state_home_falls_back_to_home() {
        // Shells sometimes export the variable empty; treat it as unset rather
        // than resolving to a relative `omarchy/current`.
        let resolved =
            resolve_state_dir(Some(OsStr::new("")), Some(OsStr::new("/home/ana"))).unwrap();
        assert_eq!(
            resolved,
            std::path::PathBuf::from("/home/ana/.local/state/omarchy/current")
        );
    }

    #[test]
    fn no_environment_at_all_resolves_to_nothing() {
        assert!(resolve_state_dir(None, None).is_none());
    }

    const DARK: &str = "mode = \"dark\"\naccent = \"#82FB9C\"\nbackground = \"#0B0C16\"\nforeground = \"#ddf7ff\"\n";
    const LIGHT: &str = "mode = \"light\"\naccent = \"#6e6e6e\"\nbackground = \"#ffffff\"\nforeground = \"#000000\"\n";

    /// Recreates the real layout: `current/theme/` as a plain directory plus a
    /// sibling `theme.name`.
    fn fixture(name: &str, colours: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        fs::create_dir_all(paths.current.join("theme")).unwrap();
        fs::write(&paths.colors, colours).unwrap();
        fs::write(&paths.theme_name, format!("{name}\n")).unwrap();
        (dir, paths)
    }

    #[test]
    fn loads_active_theme() {
        let (_dir, paths) = fixture("hackerman", DARK);
        let theme = load(&paths);
        assert_eq!(theme.background, Rgb::new(0x0b, 0x0c, 0x16));
        assert_eq!(theme.accent, Rgb::new(0x82, 0xfb, 0x9c));
    }

    #[test]
    fn reads_slug_with_trailing_newline_trimmed() {
        let (_dir, paths) = fixture("tokyo-night", DARK);
        let detailed = load_detailed(&paths);
        assert_eq!(detailed.slug.as_deref(), Some("tokyo-night"));
        assert!(detailed.palette.is_some());
    }

    #[test]
    fn falls_back_when_no_theme_exists() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        // Must not panic, must return a usable theme.
        let theme = load(&paths);
        assert_eq!(theme.accent, Rgb::new(0x82, 0xfb, 0x9c));
    }

    #[test]
    fn falls_back_when_colours_are_corrupt() {
        let (_dir, paths) = fixture("broken", "this is not = = toml\n");
        let theme = load(&paths);
        assert_eq!(theme.background, Rgb::new(0x0b, 0x0c, 0x16));
    }

    #[test]
    fn treats_empty_slug_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(dir.path());
        fs::create_dir_all(paths.current.join("theme")).unwrap();
        fs::write(&paths.colors, DARK).unwrap();
        fs::write(&paths.theme_name, "").unwrap();
        assert_eq!(load_detailed(&paths).slug, None);
    }

    #[test]
    fn inotify_reports_theme_change() {
        let (_dir, paths) = fixture("hackerman", DARK);
        let mut watcher = ThemeWatcher::start(paths.clone());
        if !watcher.is_watching() {
            eprintln!("inotify unavailable in this environment, skipping");
            return;
        }

        // Rewrite the slug, exactly as omarchy-theme-set does: same inode,
        // O_TRUNC, new contents.
        fs::write(&paths.theme_name, "catppuccin\n").unwrap();
        fs::write(&paths.colors, LIGHT).unwrap();

        let theme = watcher.next_change().expect("expected a change event");
        assert_eq!(theme.background, Rgb::new(255, 255, 255));
        assert!(theme.is_light());
    }

    #[test]
    fn polling_detects_theme_change() {
        let (_dir, paths) = fixture("hackerman", DARK);
        let mut watcher = PollingWatcher::new(paths.clone()).with_interval(
            // Keep the test fast; the interval is a production concern.
            std::time::Duration::from_millis(50),
        );

        std::thread::sleep(std::time::Duration::from_millis(60));
        fs::write(&paths.colors, LIGHT).unwrap();
        fs::write(&paths.theme_name, "white\n").unwrap();

        let theme = watcher.poll().expect("mtime and slug both moved");
        assert_eq!(theme.background, Rgb::new(255, 255, 255));
    }

    #[test]
    fn polling_is_quiet_when_nothing_changed() {
        let (_dir, paths) = fixture("hackerman", DARK);
        let mut watcher =
            PollingWatcher::new(paths).with_interval(std::time::Duration::from_millis(10));
        assert!(watcher.poll().is_none(), "no change, no event");
    }
}
