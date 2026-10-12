//! Reads the active Omarchy theme and exposes a resolved, watchable palette.
//!
//! The theme has to match Omarchy exactly: Aura is a first-class themed app,
//! not "dark mode that happens to be installed on Omarchy". That means
//! reimplementing the same resolution cascade `omarchy-theme-color` applies, so
//! a theme declaring only `color0..color15` still produces the shades Aura
//! needs and every derived colour is byte-identical to what the Omarchy bar
//! draws.
//!
//! Layout on a live system:
//!
//! ```text
//! ~/.local/state/omarchy/current/theme.name      slug, stable inode
//! ~/.local/state/omarchy/current/theme/colors.toml
//! ```
//!
//! # Example
//!
//! ```no_run
//! use aura_theme::{ThemeWatcher, Paths, load};
//!
//! let paths = Paths::omarchy();
//! let theme = load(&paths);              // start with the active theme
//! println!("accent = {}", theme.accent);
//!
//! let mut watcher = ThemeWatcher::start(paths);
//! while let Some(updated) = watcher.next_change() {
//!     println!("theme switched");
//! }
//! ```

pub mod builtin;
pub mod color;
pub mod palette;
pub mod theme;
pub mod watcher;

pub use builtin::{BUILTINS, Builtin, DEFAULT_SLUG, builtin, is_builtin};
pub use color::Rgb;
pub use palette::{Mode, Palette, PaletteError};
pub use theme::Theme;
pub use watcher::{
    AUTO_CHOICE, Choice, LoadedTheme, OMARCHY_CHOICE, Paths, PollingWatcher, ThemeWatcher,
    active_slug, choices, load, load_choice, load_detailed, load_with_slug,
};
