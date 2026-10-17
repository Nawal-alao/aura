//! The semantic theme Aura actually draws with.
//!
//! [`Palette`] is the faithful mirror of Omarchy's resolver — useful, but a UI
//! needs *named roles* ("the colour of an unread badge"), not 57 keys. This
//! module maps palette keys onto those roles and supplies a fallback theme so
//! Aura is usable outside Omarchy.

use crate::color::Rgb;
use crate::palette::{Mode, Palette};

/// Minimum WCAG contrast for secondary text, against the background. Between
/// the 3.0 (large text) and 4.5 (body text) AA thresholds: enough to read a
/// sender name or a timestamp at a glance, still visibly quieter than body copy.
const MUTED_CONTRAST: f32 = 3.5;

/// Minimum WCAG contrast for tertiary text (placeholders, hints, empty states).
/// Lower than [`MUTED_CONTRAST`] because it is meant to recede, but high enough
/// that "no rooms" or a clock never disappears into the background.
const FAINT_CONTRAST: f32 = 2.2;

/// Minimum WCAG contrast for active border (focus ring) against the background.
/// WCAG AA requires 3:1 for UI components. We use 3.5 to match the muted floor
/// and ensure borders are always clearly visible.
const BORDER_CONTRAST: f32 = 3.5;

/// Every colour role the UI references, resolved once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub mode: Mode,

    /// Window background. Aura runs fullscreen in the terminal, so this is the
    /// colour behind every panel.
    pub background: Rgb,
    /// Recessed surfaces: the room list gutter, header strips, popup shadows.
    pub surface: Rgb,
    /// Deeper recess for the composer and selected rows.
    pub surface_alt: Rgb,

    pub foreground: Rgb,
    /// Secondary text: timestamps, sender metadata, hints.
    pub muted: Rgb,
    /// Tertiary text: placeholders, disabled.
    pub faint: Rgb,

    pub accent: Rgb,
    /// Focus ring, active pane border, cursor.
    pub focus: Rgb,
    /// Text selection and search-match background.
    pub selection: Rgb,
    /// Search match foreground.
    pub selection_foreground: Rgb,

    /// Unread count badge fill.
    pub badge: Rgb,
    /// Text on top of `badge`.
    pub badge_foreground: Rgb,
    /// A direct mention (@you) — needs to out-shout a plain unread count.
    pub mention: Rgb,
    /// Errors and destructive actions.
    pub danger: Rgb,
    /// Sent-message own indicator.
    pub own: Rgb,

    /// Keys 1-9 in the room list, mode indicator, active highlight.
    pub magenta: Rgb,
    pub cyan: Rgb,
    pub green: Rgb,
    pub yellow: Rgb,
    pub blue: Rgb,
    pub red: Rgb,
}

impl Theme {
    /// Builds roles from a resolved palette.
    ///
    /// The theme's own published background is used as-is; the recessed
    /// surfaces are derived from it so a panel always reads as a step off the
    /// page rather than a flat mid grey the text cannot sit on.
    pub fn from_palette(palette: &Palette) -> Self {
        let background = palette.color_or("background", "bg", Rgb::new(0x0b, 0x0c, 0x16));
        let foreground = palette.color_or("foreground", "fg", Rgb::new(0xdd, 0xf7, 0xff));
        let accent = palette.color_or("accent", "blue", Rgb::new(0x82, 0xfb, 0x9c));
        // Secondary text is the one thing every theme gets wrong in the same
        // way: a "muted" tone tuned for a bar is often indistinguishable from
        // the background in a full-screen terminal. Force a floor on the
        // contrast so sender names, timestamps and quiet rooms stay legible no
        // matter which theme is active.
        let muted = palette
            .color_or("muted", "dark_foreground", Rgb::new(0x2d, 0x34, 0x50))
            .ensure_contrast(background, foreground, MUTED_CONTRAST);
        let selection = palette.color_or("selection", "muted", Rgb::new(0x1f, 0x25, 0x3a));

        // A recessed surface, one step off the background. A theme may name it
        // outright; otherwise a dark theme uses `darker_background`, which
        // Omarchy derives by mixing toward black. In a light theme the same
        // half-way mix collapses the warm background to a flat mid grey that
        // text cannot sit on, so the default recess is a much smaller step:
        // enough to separate a panel from the page, never enough to fight the
        // text drawn over it.
        let surface = palette.lookup("surface").unwrap_or_else(|| {
            if palette.mode().is_light() {
                background.mix(Rgb::BLACK, 0.08)
            } else {
                palette.color_or("darker_background", "dark_background", background)
            }
        });
        // surface_alt is a deeper recess for the composer and selected rows.
        let surface_alt = palette
            .color_or("dark_background", "muted", background)
            .mix(background, 0.5);

        // Faint sits between muted and the background, but with its own floor:
        // it is the quietest text the UI draws, never a blank.
        let faint =
            muted
                .mix(background, 0.5)
                .ensure_contrast(background, foreground, FAINT_CONTRAST);
        let mention = palette.color_or("red", "color1", Rgb::new(0xf3, 0x8b, 0xa8));
        let danger = mention;
        let own = palette.color_or("green", "color2", Rgb::new(0xa6, 0xe3, 0xa1));

        let badge = accent;
        // The badge fill is accent, so its text must contrast with accent, not
        // with the background. Themes with a pale accent (think `white`) would
        // otherwise get invisible white-on-white text.
        let badge_foreground = badge.readable_on();

        let focus = accent.ensure_contrast(background, foreground, BORDER_CONTRAST);

        Self {
            mode: palette.mode(),
            background,
            surface,
            surface_alt,
            foreground,
            muted,
            faint,
            accent,
            focus,
            selection,
            selection_foreground: palette.color_or(
                "selection_foreground",
                "bright_foreground",
                Rgb::WHITE,
            ),
            badge,
            badge_foreground,
            mention,
            danger,
            own,
            magenta: palette.color_or("magenta", "color5", Rgb::new(0xf5, 0xc2, 0xe7)),
            cyan: palette.color_or("cyan", "color6", Rgb::new(0x94, 0xe2, 0xd5)),
            green: own,
            yellow: palette.color_or("yellow", "color3", Rgb::new(0xf9, 0xe2, 0xaf)),
            blue: accent,
            red: mention,
        }
    }

    /// True when the terminal background is light, which changes how the
    /// furniture (borders, dividers) should be weighted.
    pub fn is_light(&self) -> bool {
        self.mode.is_light()
    }

    /// A colour that reads as a subtle divider against the background, without
    /// being loud enough to compete with content.
    pub fn divider(&self) -> Rgb {
        self.muted
            .mix(self.background, if self.is_light() { 0.35 } else { 0.55 })
    }
}

impl Default for Theme {
    /// The fallback used when nothing else names a theme (no config, no Omarchy
    /// on the machine, corrupt files). It is Catppuccin Mocha, the same theme
    /// the picker offers as [`crate::builtin::DEFAULT_SLUG`], so the code path
    /// that never consults the built-ins still lands on a palette that was
    /// chosen on purpose rather than an author's private one.
    fn default() -> Self {
        crate::builtin::builtin(crate::builtin::DEFAULT_SLUG)
            .expect("the default slug names a built-in")
            .theme()
    }
}

#[cfg(test)]
mod tests {
    use super::Theme;
    use crate::color::Rgb;
    use crate::palette::Palette;

    const LIGHT: &str = r##"
mode = "light"
background = "#ffffff"
foreground = "#000000"
accent = "#6e6e6e"
muted = "#808080"
selection = "#c0c0c0"
red = "#2a2a2a"
green = "#3a3a3a"
blue = "#1a1a1a"
"##;

    #[test]
    fn maps_dark_palette_roles() {
        let theme = Theme::from_palette(&Palette::parse(crate::palette::HACKERMAN).unwrap());
        assert!(!theme.is_light());
        assert_eq!(theme.background, Rgb::new(0x0b, 0x0c, 0x16));
        assert_eq!(theme.foreground, Rgb::new(0xdd, 0xf7, 0xff));
        assert_eq!(theme.accent, Rgb::new(0x82, 0xfb, 0x9c));
    }

    #[test]
    fn badge_text_contrasts_with_accent_not_background() {
        // A pale accent needs dark badge text, even in a dark theme.
        let pale = Theme::from_palette(
            &Palette::parse(
                "mode = \"dark\"\naccent = \"#f0f0a0\"\nbackground = \"#101010\"\nforeground = \"#eeeeee\"\n",
            )
            .unwrap(),
            );
        assert_eq!(pale.badge, Rgb::new(0xf0, 0xf0, 0xa0));
        assert_eq!(
            pale.badge_foreground,
            Rgb::BLACK,
            "pale accent must get dark badge text"
        );
    }

    #[test]
    fn surface_is_darker_than_background_in_both_modes() {
        let dark = Theme::from_palette(&Palette::parse(crate::palette::HACKERMAN).unwrap());
        assert!(dark.surface.luminance() < dark.background.luminance());

        let light = Theme::from_palette(&Palette::parse(LIGHT).unwrap());
        assert!(light.surface.luminance() < light.background.luminance());
    }

    /// The regression this guards: a light theme whose `darker_background` is
    /// the background mixed half-way to black, which turned the room list and
    /// the popups into a flat mid grey that the foreground could no longer be
    /// read on.
    #[test]
    fn surface_keeps_the_foreground_readable_in_both_modes() {
        for source in [crate::palette::HACKERMAN, LIGHT] {
            let theme = Theme::from_palette(&Palette::parse(source).unwrap());
            let contrast = theme.foreground.contrast_ratio(theme.surface);
            assert!(
                contrast >= super::MUTED_CONTRAST,
                "foreground only reached {contrast:.2}:1 on the surface of {source:.20}…"
            );
        }
    }

    #[test]
    fn light_mode_detected() {
        let theme = Theme::from_palette(&Palette::parse(LIGHT).unwrap());
        assert!(theme.is_light());
        // On white the divider has to be darker than the background to be seen
        // at all, and on black it has to be lighter. In a light theme the
        // recess (surface) sits just below the page and the divider below that,
        // so the chrome reads as increasingly recessed instead of colliding.
        assert!(theme.divider().luminance() < theme.background.luminance());
        assert!(theme.divider().luminance() < theme.surface.luminance());
    }

    #[test]
    fn divider_stays_visible_in_both_modes() {
        let dark = Theme::default();
        assert!(dark.divider().luminance() > dark.background.luminance());
        // Subtle, but never invisible: a divider at the background's own
        // luminance is the same as drawing nothing.
        assert!(dark.divider().luminance() > dark.background.luminance() * 1.05);
    }

    #[test]
    fn default_fallback_is_self_consistent() {
        let theme = Theme::default();
        assert!(!theme.is_light());
        assert_eq!(theme.accent, Rgb::new(0x89, 0xb4, 0xfa));
        // Fallback text must stay readable on the background.
        assert!(theme.foreground.luminance() > theme.background.luminance());
        assert!(theme.muted.luminance() > theme.surface.luminance());
    }

    #[test]
    fn survives_a_minimal_palette() {
        // Only two colours declared: every other role must still resolve.
        let theme = Theme::from_palette(&Palette::parse("background = \"#000000\"\n").unwrap());
        assert_eq!(theme.background, Rgb::BLACK);
        // The default fallback text must stay readable on the background.
        assert!(theme.foreground.luminance() > theme.background.luminance());
    }

    /// The regression this guards: themes whose `muted`/`dark_foreground` is
    /// nearly the same colour as their background, which used to render sender
    /// names and timestamps as blank.
    #[test]
    fn secondary_text_keeps_a_contrast_floor_across_themes() {
        // A theme that declares an almost-invisible muted on purpose.
        let hostile = "mode = \"dark\"\nbackground = \"#0b0c16\"\nforeground = \"#ddf7ff\"\nmuted = \"#0e0f18\"\n";
        for source in [crate::palette::HACKERMAN, LIGHT, hostile] {
            let theme = Theme::from_palette(&Palette::parse(source).unwrap());
            let muted = theme.muted.contrast_ratio(theme.background);
            let faint = theme.faint.contrast_ratio(theme.background);
            assert!(
                muted >= super::MUTED_CONTRAST - 0.01,
                "muted {source:.20}… only reached {muted:.2}:1"
            );
            assert!(
                faint >= super::FAINT_CONTRAST - 0.01,
                "faint {source:.20}… only reached {faint:.2}",
            );
            // Faint stays quieter than muted, so the two tiers stay distinct.
            assert!(
                faint <= muted + 0.01,
                "faint {faint:.2} out-shouts muted {muted:.2}"
            );
        }
    }
}
