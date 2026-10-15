//! Themes compiled into the binary.
//!
//! Aura can follow the active Omarchy theme, but it also has to look finished on
//! a machine without Omarchy (plain Arch, another distro, CI). The themes here
//! are that floor. They are not invented palettes: each one is a well-known
//! colour scheme, copied from its published values, so the picker offers looks a
//! reader may already know instead of variations on one author's taste. All of
//! them are permissively licensed and none is bundled beyond these hex codes.
//!
//! They are written in `colors.toml` form and resolved through the very same
//! cascade as a live Omarchy theme, so every derived shade -- surfaces, ANSI
//! aliases, the muted floor -- is produced exactly the way the bar produces it.
//!
//! Where Omarchy ships the same scheme, the palette below is that file copied
//! verbatim: `catppuccin-mocha` is Omarchy's `catppuccin`, `tokyo-night` its
//! `tokyo-night`, `gruvbox-dark` its `gruvbox`, `nord` its `nord` and
//! `catppuccin-latte` its `catppuccin-latte` and `hackerman` its `hackerman`.
//! A reader who likes how Aura follows Omarchy therefore gets the identical
//! look from the built-in.

use crate::palette::Palette;
use crate::theme::Theme;

/// One theme compiled into the binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Builtin {
    /// Stable identifier written to the config and used on the command line.
    pub slug: &'static str,
    /// Human-readable name shown in the picker.
    pub name: &'static str,
    /// One line describing the look, drawn beside the name.
    pub description: &'static str,
    /// The palette, in `colors.toml` form, resolved like any other theme.
    source: &'static str,
}

impl Builtin {
    /// Resolves the theme from its own published palette.
    pub fn theme(&self) -> Theme {
        Theme::from_palette(&self.palette())
    }

    /// The resolved palette, for callers that want raw keys.
    pub fn palette(&self) -> Palette {
        Palette::parse(self.source).expect("a built-in theme must parse")
    }
}

/// Catppuccin Mocha: the soft, low-contrast dark theme used as Aura's default.
/// Copied verbatim from Omarchy's `catppuccin` theme.
const CATPPUCCIN_MOCHA: Builtin = Builtin {
    slug: "catppuccin-mocha",
    name: "Catppuccin Mocha",
    description: "soft dark, pastel accents",
    source: r##"
mode = "dark"

accent = "#89b4fa"
selection = "#45475a"
muted = "#585b70"

background = "#1e1e2e"
dark_background = "#161622"
darker_background = "#101019"
lighter_background = "#313244"

foreground = "#cdd6f4"
dark_foreground = "#6c7086"
light_foreground = "#bac2de"
bright_foreground = "#cdd6f4"

red = "#f38ba8"
yellow = "#f9e2af"
orange = "#f6b6ab"
green = "#a6e3a1"
cyan = "#94e2d5"
blue = "#89b4fa"
magenta = "#f5c2e7"
brown = "#7b5b55"

bright_red = "#f38ba8"
bright_yellow = "#f9e2af"
bright_green = "#a6e3a1"
bright_cyan = "#94e2d5"
bright_blue = "#89b4fa"
bright_magenta = "#f5c2e7"
"##,
};

/// Tokyo Night: deep blue-grey ink with a bright azure accent.
/// Copied verbatim from Omarchy's `tokyo-night` theme.
const TOKYO_NIGHT: Builtin = Builtin {
    slug: "tokyo-night",
    name: "Tokyo Night",
    description: "deep blue, azure accent",
    source: r##"
mode = "dark"

accent = "#7aa2f7"
selection = "#292e42"
muted = "#414868"

background = "#1a1b26"
dark_background = "#13141c"
darker_background = "#0e0e14"
lighter_background = "#24283b"

foreground = "#a9b1d6"
dark_foreground = "#565f89"
light_foreground = "#b4bee6"
bright_foreground = "#c0caf5"

red = "#f7768e"
yellow = "#e0af68"
orange = "#eb927b"
green = "#9ece6a"
cyan = "#449dab"
blue = "#7aa2f7"
magenta = "#ad8ee6"
brown = "#75493d"

bright_red = "#ff7a93"
bright_yellow = "#ff9e64"
bright_green = "#b9f27c"
bright_cyan = "#0db9d7"
bright_blue = "#7da6ff"
bright_magenta = "#bb9af7"
"##,
};

/// Gruvbox Dark: warm retro charcoal with a burnt-orange accent.
/// Copied verbatim from Omarchy's `gruvbox` theme.
const GRUVBOX_DARK: Builtin = Builtin {
    slug: "gruvbox-dark",
    name: "Gruvbox Dark",
    description: "warm retro, orange accent",
    source: r##"
mode = "dark"

accent = "#7daea3"
selection = "#504945"
muted = "#665c54"

background = "#282828"
dark_background = "#1e1e1e"
darker_background = "#161616"
lighter_background = "#3c3836"

foreground = "#d4be98"
dark_foreground = "#7c6f64"
light_foreground = "#bdae93"
bright_foreground = "#d4be98"

red = "#ea6962"
yellow = "#d8a657"
orange = "#e1875c"
green = "#a9b665"
cyan = "#89b482"
blue = "#7daea3"
magenta = "#d3869b"
brown = "#70432e"

bright_red = "#ea6962"
bright_yellow = "#d8a657"
bright_green = "#a9b665"
bright_cyan = "#89b482"
bright_blue = "#7daea3"
bright_magenta = "#d3869b"
"##,
};

/// Nord: cool arctic blue-grey, muted frost accent.
/// Copied verbatim from Omarchy's `nord` theme.
const NORD: Builtin = Builtin {
    slug: "nord",
    name: "Nord",
    description: "cool arctic blues",
    source: r##"
mode = "dark"

accent = "#81a1c1"
selection = "#434c5e"
muted = "#4c566a"

background = "#2e3440"
dark_background = "#222730"
darker_background = "#191c23"
lighter_background = "#3b4252"

foreground = "#d8dee9"
dark_foreground = "#667080"
light_foreground = "#adb5c4"
bright_foreground = "#d8dee9"

red = "#bf616a"
yellow = "#ebcb8b"
orange = "#d5967a"
green = "#a3be8c"
cyan = "#88c0d0"
blue = "#81a1c1"
magenta = "#b48ead"
brown = "#6a4b3d"

bright_red = "#bf616a"
bright_yellow = "#ebcb8b"
bright_green = "#a3be8c"
bright_cyan = "#8fbcbb"
bright_blue = "#81a1c1"
bright_magenta = "#b48ead"
"##,
};

/// Hackerman: near-black ink with a fluorescent green accent.
/// Copied verbatim from Omarchy's `hackerman` theme.
const HACKERMAN: Builtin = Builtin {
    slug: "hackerman",
    name: "Hackerman",
    description: "near-black, neon green accent",
    source: r##"
mode = "dark"

accent = "#82FB9C"
selection = "#1f253a"
muted = "#2d3450"

background = "#0B0C16"
dark_background = "#080910"
darker_background = "#06060c"
lighter_background = "#151828"

foreground = "#ddf7ff"
dark_foreground = "#6a6e95"
light_foreground = "#b5c5db"
bright_foreground = "#ddf7ff"

red = "#50f872"
yellow = "#50f7d4"
orange = "#50f7a3"
green = "#4fe88f"
cyan = "#7cf8f7"
blue = "#829dd4"
magenta = "#86a7df"
brown = "#287b51"

bright_red = "#85ff9d"
bright_yellow = "#a4ffec"
bright_green = "#9cf7c2"
bright_cyan = "#d1fffe"
bright_blue = "#c4d2ed"
bright_magenta = "#cddbf4"
"##,
};

/// Catppuccin Latte: the light counterpart to Mocha, same pastel accents on a
/// cool near-white page. Copied verbatim from Omarchy's `catppuccin-latte`.
const CATPPUCCIN_LATTE: Builtin = Builtin {
    slug: "catppuccin-latte",
    name: "Catppuccin Latte",
    description: "soft light, pastel accents",
    source: r##"
mode = "light"

accent = "#1e66f5"
selection = "#ccd0da"
muted = "#acb0be"

background = "#eff1f5"
dark_background = "#e3e4e8"
darker_background = "#d7d8dc"
lighter_background = "#dce0e8"

foreground = "#4c4f69"
dark_foreground = "#9ca0b0"
light_foreground = "#5c5f77"
bright_foreground = "#4c4f69"

red = "#d20f39"
yellow = "#df8e1d"
orange = "#d84e2b"
green = "#40a02b"
cyan = "#179299"
blue = "#1e66f5"
magenta = "#ea76cb"
brown = "#6c2715"

bright_red = "#d20f39"
bright_yellow = "#df8e1d"
bright_green = "#40a02b"
bright_cyan = "#179299"
bright_blue = "#1e66f5"
bright_magenta = "#ea76cb"
"##,
};

/// Every theme compiled into the binary, in picker order: the dark schemes
/// first, then the light one.
pub const BUILTINS: &[Builtin] = &[
    CATPPUCCIN_MOCHA,
    TOKYO_NIGHT,
    GRUVBOX_DARK,
    NORD,
    HACKERMAN,
    CATPPUCCIN_LATTE,
];

/// The theme Aura falls back to when Omarchy is absent and the config asks to
/// follow the system theme.
pub const DEFAULT_SLUG: &str = CATPPUCCIN_MOCHA.slug;

/// Looks up a built-in by slug.
pub fn builtin(slug: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|theme| theme.slug == slug)
}

/// True when `slug` names a theme compiled into the binary.
pub fn is_builtin(slug: &str) -> bool {
    builtin(slug).is_some()
}

#[cfg(test)]
mod tests {
    use super::{BUILTINS, DEFAULT_SLUG, builtin, is_builtin};
    use crate::palette::Mode;

    #[test]
    fn every_builtin_resolves_and_covers_both_modes() {
        // Parsing is part of `theme()`, so a malformed source fails here rather
        // than at first paint.
        let modes: Vec<Mode> = BUILTINS.iter().map(|t| t.theme().mode).collect();
        assert!(modes.contains(&Mode::Dark), "a dark theme must ship");
        assert!(modes.contains(&Mode::Light), "a light theme must ship");
    }

    #[test]
    fn builtins_have_unique_slugs_and_are_discoverable() {
        let mut slugs: Vec<&str> = BUILTINS.iter().map(|t| t.slug).collect();
        let count = slugs.len();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), count, "slugs must be unique");
        for theme in BUILTINS {
            assert!(is_builtin(theme.slug));
            assert_eq!(builtin(theme.slug).map(|t| t.slug), Some(theme.slug));
            assert!(!theme.name.is_empty());
            assert!(!theme.description.is_empty());
        }
    }

    #[test]
    fn the_default_fallback_is_a_builtin() {
        assert!(is_builtin(DEFAULT_SLUG));
    }

    #[test]
    fn every_builtin_declares_the_full_shared_palette() {
        // The picker promises the same set of roles on every theme. This guards
        // against a source that quietly relies on a resolver fallback for a
        // role another theme spells out.
        for theme in BUILTINS {
            let palette = theme.palette();
            for key in [
                "background",
                "darker_background",
                "foreground",
                "muted",
                "accent",
                "red",
                "green",
                "yellow",
                "blue",
                "magenta",
                "cyan",
            ] {
                assert!(
                    palette.lookup(key).is_some(),
                    "{} is missing {key}",
                    theme.slug
                );
            }
        }
    }

    #[test]
    fn a_builtin_is_legible_on_its_own_background() {
        for theme in BUILTINS {
            let resolved = theme.theme();
            // Body text must clear the muted floor on the background, in both
            // directions; the contrast constants live in `theme.rs`.
            assert!(
                resolved.foreground.contrast_ratio(resolved.background) >= 4.5,
                "{} body text is not readable",
                theme.slug
            );
            // Secondary text has its own, lower floor, applied by the resolver.
            assert!(
                resolved.muted.contrast_ratio(resolved.background) >= 3.0,
                "{} muted text is not readable",
                theme.slug
            );
        }
    }
}
