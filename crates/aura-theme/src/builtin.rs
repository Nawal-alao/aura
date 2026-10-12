//! Themes that ship with Aura itself.
//!
//! Aura is deeply integrated with Omarchy, but it must be usable on any
//! machine. On a non-Omarchy system there is no `colors.toml` to read, and the
//! old behaviour was to fall back to a single hard-coded palette. Instead, Aura
//! now carries two finished themes of its own -- a dark one and a light one,
//! both built around burnt orange and terracotta -- so the app has a deliberate
//! look on a plain install rather than a "default that happens to render".
//!
//! They are written in the same `colors.toml` dialect Omarchy uses and resolved
//! through the same [`Palette`] cascade as a live Omarchy theme, so every derived
//! shade (surfaces, dividers, bright variants) is produced by one code path and
//! the two sources cannot drift apart.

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
    /// Resolves the theme. The source is a compile-time constant that the tests
    /// below parse, so a failure here is a programming error rather than
    /// something a user can trigger.
    pub fn theme(&self) -> Theme {
        let palette = Palette::parse(self.source).expect("a built-in theme must parse");
        Theme::from_palette(&palette)
    }

    /// The resolved palette, for callers that want raw keys.
    pub fn palette(&self) -> Palette {
        Palette::parse(self.source).expect("a built-in theme must parse")
    }
}

/// The dark theme: warm charcoal, burnt-orange accent, muted terracotta text.
const BURNT_ORANGE: Builtin = Builtin {
    slug: "burnt-orange",
    name: "Burnt Orange",
    description: "dark terracotta",
    source: r##"
mode = "dark"

background = "#1A1310"
foreground = "#F4E4D4"

accent = "#E1763A"
muted = "#8A6A56"
selection = "#3A281F"

red = "#E0614F"
green = "#A7B565"
yellow = "#E3A75A"
blue = "#6FA3A0"
magenta = "#C87F9B"
cyan = "#7FB8B1"
"##,
};

/// The light theme: cream paper, deep terracotta accent, warm brown text.
const TERRACOTTA: Builtin = Builtin {
    slug: "terracotta",
    name: "Terracotta",
    description: "light cream",
    source: r##"
mode = "light"

background = "#FBF3EA"
foreground = "#3A281F"

accent = "#B5522A"
muted = "#8A6A56"
selection = "#EBD9CB"

red = "#B5453A"
green = "#6E7A3C"
yellow = "#A9762A"
blue = "#3E6B68"
magenta = "#9A5A78"
cyan = "#3F7B76"
"##,
};

/// Deep ink and a mint accent. The palette is the four colours it was built
/// from: `#212121` ink, `#323232` for recessed panels, `#0D7377` for the
/// selection band, `#14FFEC` for everything that has to be seen.
const MINT: Builtin = Builtin {
    slug: "mint",
    name: "Mint",
    description: "dark mint teal",
    source: r##"
mode = "dark"

background = "#212121"
foreground = "#E6FAF5"

accent = "#14FFEC"
muted = "#7C9A94"
selection = "#0D7377"

darker_background = "#171717"
dark_background = "#323232"

red = "#FF7A66"
green = "#8FE38F"
yellow = "#EBD75F"
blue = "#5FB4F0"
magenta = "#DD8BF0"
cyan = "#14FFEC"
"##,
};

/// Dark blood-red, built from `#3D0000` ink, `#950101` mid and `#FF0000`
/// accent. Its accent is the saturated `#FF0000`, so it is a look rather than
/// a working tool: every accent-coloured element -- focus rings, key hints,
/// the unread badge -- reads at the same intensity, which is the point.
const CRIMSON: Builtin = Builtin {
    slug: "crimson",
    name: "Crimson",
    description: "dark blood red",
    source: r##"
mode = "dark"

background = "#3D0000"
foreground = "#F7E3E3"

accent = "#FF0000"
muted = "#B07878"
selection = "#950101"

darker_background = "#2A0000"
dark_background = "#520A0A"

red = "#FF0000"
green = "#9BC76B"
yellow = "#E8C85A"
blue = "#6FA8D8"
magenta = "#DD8BD0"
cyan = "#6FD8D0"
"##,
};

/// Every theme compiled into the binary, in picker order.
pub const BUILTINS: &[Builtin] = &[BURNT_ORANGE, TERRACOTTA, MINT, CRIMSON];

/// The theme Aura falls back to when Omarchy is absent and the config asks to
/// follow the system theme.
pub const DEFAULT_SLUG: &str = BURNT_ORANGE.slug;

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
        }
    }
}
