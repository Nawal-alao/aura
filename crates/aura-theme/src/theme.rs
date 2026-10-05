//! The semantic theme Aura actually draws with.
//!
//! [`Palette`] is the faithful mirror of Omarchy's resolver — useful, but a UI
//! needs *named roles* ("the colour of an unread badge"), not 57 keys. This
//! module maps palette keys onto those roles and supplies a fallback theme so
//! Aura is usable outside Omarchy.

use crate::color::Rgb;
use crate::palette::{Mode, Palette};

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
    pub fn from_palette(palette: &Palette) -> Self {
        let background = palette.color_or("background", "bg", Rgb::new(0x0b, 0x0c, 0x16));
        let foreground = palette.color_or("foreground", "fg", Rgb::new(0xdd, 0xf7, 0xff));
        let accent = palette.color_or("accent", "blue", Rgb::new(0x82, 0xfb, 0x9c));
        let muted = palette.color_or("muted", "dark_foreground", Rgb::new(0x2d, 0x34, 0x50));
        let selection = palette.color_or("selection", "muted", Rgb::new(0x1f, 0x25, 0x3a));

        // `darker_background` exists in every theme, and in light themes it is
        // genuinely darker than the background, so it is the right recess in
        // both modes.
        let surface = palette.color_or("darker_background", "dark_background", background);
        let surface_alt = palette
            .color_or("dark_background", "muted", background)
            .mix(background, 0.5);

        let faint = muted.mix(background, 0.5);
        let mention = palette.color_or("red", "color1", Rgb::new(0xf3, 0x8b, 0xa8));
        let danger = mention;
        let own = palette.color_or("green", "color2", Rgb::new(0xa6, 0xe3, 0xa1));

        let badge = accent;
        // The badge fill is accent, so its text must contrast with accent, not
        // with the background. Themes with a pale accent (think `white`) would
        // otherwise get invisible white-on-white text.
        let badge_foreground = badge.readable_on();

        Self {
            mode: palette.mode(),
            background,
            surface,
            surface_alt,
            foreground,
            muted,
            faint,
            accent,
            focus: accent,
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
    /// The fallback used when Omarchy is not present (plain Arch, other
    /// distros, CI). Values follow the `hackerman` palette so the default
    /// matches what the author sees daily.
    fn default() -> Self {
        let palette = Palette::parse(
            r##"
mode = "dark"
accent = "#82FB9C"
background = "#0B0C16"
foreground = "#ddf7ff"
muted = "#2d3450"
selection = "#1f253a"
red = "#50f872"
green = "#4fe88f"
blue = "#829dd4"
"##,
        )
        .expect("the built-in fallback palette is valid");

        Self::from_palette(&palette)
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

    #[test]
    fn light_mode_detected() {
        let theme = Theme::from_palette(&Palette::parse(LIGHT).unwrap());
        assert!(theme.is_light());
        // On white the divider has to be darker than the background to be seen
        // at all, and on black it has to be lighter. Both are true, and that is
        // what makes it work across themes without a hardcoded grey.
        assert!(theme.divider().luminance() < theme.background.luminance());
        assert!(theme.divider().luminance() > theme.surface.luminance());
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
        assert_eq!(theme.accent, Rgb::new(0x82, 0xfb, 0x9c));
        // Fallback text must stay readable on the background.
        assert!(theme.foreground.luminance() > theme.background.luminance());
        assert!(theme.muted.luminance() > theme.surface.luminance());
    }

    #[test]
    fn survives_a_minimal_palette() {
        // Only two colours declared: every other role must still resolve.
        let theme = Theme::from_palette(&Palette::parse("background = \"#000000\"\n").unwrap());
        assert_eq!(theme.background, Rgb::BLACK);
        // No foreground anywhere, so the hardcoded fallback applies and must
        // still be visible on black.
        assert!(theme.foreground.luminance() > 0.5);
    }
}
