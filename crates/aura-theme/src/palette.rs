//! Loads and resolves an Omarchy `colors.toml` into a full palette.
//!
//! Resolution mirrors `resolve_theme_colors` in `/usr/bin/omarchy-theme-color`
//! so that Aura derives exactly the same colours as the Omarchy bar. We
//! reimplement it rather than shelling out for every key because the TUI needs
//! a handful of colours on every redraw, and `omarchy-theme-color` forks a
//! process per query.
//!
//! `[resolve_all]` fills in every key the resolver can synthesise, so a theme
//! that only declares `color0..color15` (all older themes) still yields a
//! complete palette.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::color::Rgb;

#[derive(Debug, Deserialize)]
struct ColorsToml {
    #[serde(flatten)]
    entries: BTreeMap<String, toml::Value>,
}

/// A fully resolved palette: every semantic and ANSI key is present.
#[derive(Debug, Clone)]
pub struct Palette {
    entries: BTreeMap<String, String>,
    mode: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dark,
    Light,
}

impl Mode {
    pub fn is_light(self) -> bool {
        self == Self::Light
    }
    pub fn is_dark(self) -> bool {
        self == Self::Dark
    }
}

impl Palette {
    /// Parses a `colors.toml` and resolves the full palette.
    pub fn parse(source: &str) -> Result<Self, PaletteError> {
        let parsed: ColorsToml = toml::from_str(source).map_err(PaletteError::Toml)?;

        let mut raw = BTreeMap::new();
        for (key, value) in parsed.entries {
            match value {
                toml::Value::String(value) => {
                    raw.insert(key, value);
                }
                // The spec says every value is a quoted string, but a bare
                // `mode = dark` still parses. Keep it rather than fail.
                toml::Value::Integer(value) => {
                    raw.insert(key, value.to_string());
                }
                _ => {}
            }
        }

        if raw.is_empty() {
            return Err(PaletteError::Empty);
        }

        Ok(Self::resolve(raw))
    }

    fn resolve(mut colors: BTreeMap<String, String>) -> Self {
        // Canonical direction: short name is the source of truth, the long
        // `*_background` / `*_foreground` spellings are aliases pointing at it.
        for (short, long) in [
            ("background", "bg"),
            ("dark_background", "dark_bg"),
            ("darker_background", "darker_bg"),
            ("lighter_background", "lighter_bg"),
            ("foreground", "fg"),
            ("dark_foreground", "dark_fg"),
            ("light_foreground", "light_fg"),
            ("bright_foreground", "bright_fg"),
        ] {
            if let Some(value) = colors.get(short).cloned() {
                colors.insert(long.to_string(), value);
            }
        }

        // ANSI -> semantic, for themes predating the semantic palette.
        for (semantic, ansi) in [
            ("background", "color0"),
            ("foreground", "color7"),
            ("red", "color1"),
            ("green", "color2"),
            ("yellow", "color3"),
            ("blue", "color4"),
            ("magenta", "color5"),
            ("cyan", "color6"),
            ("bright_red", "color9"),
            ("bright_green", "color10"),
            ("bright_yellow", "color11"),
            ("bright_blue", "color12"),
            ("bright_magenta", "color13"),
            ("bright_cyan", "color14"),
            ("muted", "color8"),
            ("dark_foreground", "color8"),
            ("bright_foreground", "color15"),
        ] {
            if !has_color(&colors, semantic) {
                copy_color(&mut colors, ansi, semantic);
            }
        }

        // Semantic -> ANSI, so templates asking for `color0` get the resolved
        // background rather than a stale duplicate.
        for (ansi, semantic) in [
            ("color0", "background"),
            ("color1", "red"),
            ("color2", "green"),
            ("color3", "yellow"),
            ("color4", "blue"),
            ("color5", "magenta"),
            ("color6", "cyan"),
            ("color7", "foreground"),
            ("color8", "muted"),
            ("color9", "bright_red"),
            ("color10", "bright_green"),
            ("color11", "bright_yellow"),
            ("color12", "bright_blue"),
            ("color13", "bright_magenta"),
            ("color14", "bright_cyan"),
            ("color15", "bright_foreground"),
        ] {
            if !has_color(&colors, ansi) {
                copy_color(&mut colors, semantic, ansi);
            }
        }

        alias(&mut colors, "purple", "magenta");
        alias(&mut colors, "bright_purple", "bright_magenta");

        // Remaining derived shades. Each mirrors the omarchy resolver, including
        // the percentages, so Aura's greys line up with the bar's.
        derive(&mut colors, "cursor", "bright_foreground");
        derive(&mut colors, "light_foreground", "foreground");
        derive(&mut colors, "lighter_background", "background");
        derive(&mut colors, "selection", "muted");
        derive(&mut colors, "selection_background", "selection");
        derive(&mut colors, "selection_foreground", "bright_foreground");
        derive(&mut colors, "orange", "yellow");

        mix_into(&mut colors, "brown", "orange", Rgb::BLACK, 0.5);
        mix_into(
            &mut colors,
            "dark_background",
            "background",
            Rgb::BLACK,
            0.25,
        );
        mix_into(
            &mut colors,
            "darker_background",
            "background",
            Rgb::BLACK,
            0.5,
        );

        for key in ["red", "yellow", "green", "cyan", "blue", "magenta"] {
            let bright = format!("bright_{key}");
            if !has_color(&colors, &bright)
                && let Some(base) = colors.get(key).and_then(|v| Rgb::parse(v))
            {
                colors.insert(bright, base.mix(Rgb::WHITE, 0.20).to_string());
            }
        }

        let mode = match colors.get("mode").map(String::as_str) {
            Some("light") => Mode::Light,
            Some("dark") => Mode::Dark,
            _ => match colors.get("theme_type").map(String::as_str) {
                Some("light") => Mode::Light,
                _ => infer_mode(&colors),
            },
        };

        colors.insert("mode".to_string(), mode_name(mode).to_string());
        colors.insert("theme_type".to_string(), mode_name(mode).to_string());

        Self {
            entries: colors,
            mode,
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Colour lookup with an explicit fallback key, then a literal fallback.
    pub fn lookup(&self, key: &str) -> Option<Rgb> {
        self.entries.get(key).and_then(|v| Rgb::parse(v))
    }

    /// Colour lookup falling back to `key` -> `alternate` -> `hardcoded`.
    pub fn color_or(&self, key: &str, alternate: &str, hardcoded: Rgb) -> Rgb {
        self.lookup(key)
            .or_else(|| self.lookup(alternate))
            .unwrap_or(hardcoded)
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn entries(&self) -> &BTreeMap<String, String> {
        &self.entries
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Dark => "dark",
        Mode::Light => "light",
    }
}

fn has_color(colors: &BTreeMap<String, String>, key: &str) -> bool {
    colors.get(key).is_some_and(|v| Rgb::parse(v).is_some())
}

fn copy_color(colors: &mut BTreeMap<String, String>, from: &str, to: &str) {
    if let Some(value) = colors.get(from).cloned() {
        colors.insert(to.to_string(), value);
    }
}

fn alias(colors: &mut BTreeMap<String, String>, alias: &str, target: &str) {
    if !has_color(colors, alias) {
        copy_color(colors, target, alias);
    }
}

fn derive(colors: &mut BTreeMap<String, String>, key: &str, from: &str) {
    if !has_color(colors, key) {
        copy_color(colors, from, key);
    }
}

fn mix_into(
    colors: &mut BTreeMap<String, String>,
    key: &str,
    from: &str,
    toward: Rgb,
    amount: f32,
) {
    if has_color(colors, key) {
        return;
    }
    if let Some(base) = colors.get(from).and_then(|v| Rgb::parse(v)) {
        colors.insert(key.to_string(), base.mix(toward, amount).to_string());
    }
}

/// Omarchy resolves light/dark from an explicit key, then from background
/// luminance. Themes in the wild do carry `mode`, but user themes sometimes
/// omit it, and guessing from luminance is what the resolver does last.
fn infer_mode(colors: &BTreeMap<String, String>) -> Mode {
    match colors
        .get("background")
        .and_then(|v| Rgb::parse(v))
        .map(|bg| bg.luminance())
    {
        Some(luminance) if luminance > 0.5 => Mode::Light,
        _ => Mode::Dark,
    }
}

#[derive(Debug)]
pub enum PaletteError {
    Toml(toml::de::Error),
    Empty,
}

impl std::fmt::Display for PaletteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Toml(error) => write!(f, "invalid colors.toml: {error}"),
            Self::Empty => write!(f, "colors.toml defines no colours"),
        }
    }
}

impl std::error::Error for PaletteError {}

/// A representative dark theme, shared with the tests in `theme.rs`.
#[cfg(test)]
pub(crate) const HACKERMAN: &str = r##"
mode = "dark"
accent = "#82FB9C"
selection = "#1f253a"
muted = "#2d3450"
background = "#0B0C16"
foreground = "#ddf7ff"
red = "#50f872"
green = "#4fe88f"
blue = "#829dd4"
"##;

#[cfg(test)]
mod tests {
    use super::{HACKERMAN, Mode, Palette};
    use crate::color::Rgb;

    #[test]
    fn parses_semantic_palette() {
        let palette = Palette::parse(HACKERMAN).unwrap();
        assert_eq!(palette.get("accent"), Some("#82FB9C"));
        assert_eq!(palette.lookup("background"), Some(Rgb::new(11, 12, 22)));
        assert_eq!(palette.mode(), Mode::Dark);
    }

    #[test]
    fn fills_ansi_slots_from_semantic_names() {
        let palette = Palette::parse(HACKERMAN).unwrap();
        // color0 is background, color2 is green, color4 is blue.
        assert_eq!(palette.lookup("color0"), palette.lookup("background"));
        assert_eq!(palette.lookup("color2"), palette.lookup("green"));
        assert_eq!(palette.lookup("color4"), palette.lookup("blue"));
    }

    #[test]
    fn derives_dark_shades_when_absent() {
        let palette = Palette::parse(HACKERMAN).unwrap();
        let background = Rgb::new(11, 12, 22);
        assert_eq!(
            palette.lookup("dark_background"),
            Some(background.mix(Rgb::BLACK, 0.25))
        );
        assert_eq!(
            palette.lookup("darker_background"),
            Some(background.mix(Rgb::BLACK, 0.5))
        );
    }

    #[test]
    fn derives_bright_variants_toward_white() {
        let palette = Palette::parse(HACKERMAN).unwrap();
        let green = Rgb::new(0x4f, 0xe8, 0x8f);
        assert_eq!(
            palette.lookup("bright_green"),
            Some(green.mix(Rgb::WHITE, 0.20))
        );
    }

    #[test]
    fn respects_explicit_values_over_derived_ones() {
        // `muted` and `selection` are declared, so they must survive untouched.
        let palette = Palette::parse(HACKERMAN).unwrap();
        assert_eq!(palette.get("muted"), Some("#2d3450"));
        assert_eq!(palette.get("selection"), Some("#1f253a"));
        assert_eq!(palette.get("selection_background"), Some("#1f253a"));
    }

    #[test]
    fn bridges_legacy_ansi_only_themes() {
        // An old theme: only color0..color15, no semantic names at all.
        let legacy = r##"
color0 = "#1e1e2e"
color1 = "#f38ba8"
color2 = "#a6e3a1"
color7 = "#cdd6f4"
color8 = "#585b70"
color15 = "#ffffff"
"##;
        let palette = Palette::parse(legacy).unwrap();
        assert_eq!(palette.lookup("background"), Some(Rgb::new(30, 30, 46)));
        assert_eq!(palette.lookup("foreground"), Some(Rgb::new(205, 214, 244)));
        assert_eq!(palette.lookup("red"), Some(Rgb::new(0xf3, 0x8b, 0xa8)));
        assert_eq!(palette.lookup("green"), Some(Rgb::new(0xa6, 0xe3, 0xa1)));
        assert_eq!(palette.lookup("muted"), Some(Rgb::new(88, 91, 112)));
        // Never declared, still synthesised.
        assert_eq!(palette.lookup("accent"), palette.lookup("blue"));
    }

    #[test]
    fn reads_light_mode() {
        let light = r##"
mode = "light"
background = "#ffffff"
foreground = "#000000"
"##;
        let palette = Palette::parse(light).unwrap();
        assert_eq!(palette.mode(), Mode::Light);
        assert!(palette.mode().is_light());
        // A light theme's "dark_background" is a grey, not a darkening.
        assert_eq!(
            palette.lookup("dark_background"),
            Some(Rgb::new(255, 255, 255).mix(Rgb::BLACK, 0.25))
        );
    }

    #[test]
    fn infers_mode_from_luminance_when_absent() {
        let bright = Palette::parse("background = \"#ffffff\"\n").unwrap();
        assert_eq!(bright.mode(), Mode::Light);

        let dark = Palette::parse("background = \"#0b0c16\"\n").unwrap();
        assert_eq!(dark.mode(), Mode::Dark);
    }

    #[test]
    fn ignores_non_colour_values() {
        // The real hackerman theme carries this gradient key.
        let palette = Palette::parse(
            "background = \"#000000\"\nhyprland_active_border = \"rgba(26a269ee) rgba(2ec27eee) 45deg\"\n",
        )
        .unwrap();
        assert_eq!(palette.lookup("hyprland_active_border"), None);
        assert!(palette.get("hyprland_active_border").is_some());
    }

    #[test]
    fn color_or_walks_the_fallback_chain() {
        let palette = Palette::parse(HACKERMAN).unwrap();
        assert_eq!(palette.color_or("accent", "blue", Rgb::BLACK).r, 0x82);
        // Falls through to the alternate key.
        assert_eq!(palette.color_or("nope", "green", Rgb::BLACK).g, 0xe8);
        // Falls through to the hardcoded value.
        assert_eq!(
            palette.color_or("nope", "also_nope", Rgb::new(1, 2, 3)),
            Rgb::new(1, 2, 3)
        );
    }

    #[test]
    fn rejects_empty_and_malformed_input() {
        assert!(Palette::parse("").is_err());
        assert!(Palette::parse("# just a comment\n").is_err());
        assert!(Palette::parse("key = [1, 2\n").is_err());
    }

    #[test]
    fn rejects_unquoted_values() {
        // Omarchy themes always quote, and TOML rejects bare `dark` outright.
        // Worth pinning: a lenient parser here would silently accept a theme
        // the rest of Omarchy refuses to load.
        assert!(Palette::parse("mode = dark\nbackground = \"#101010\"\n").is_err());
    }

    #[test]
    fn skips_non_string_values_and_falls_back() {
        // Arrays and inline tables are not colours. Rather than failing the
        // whole theme over one bad key, they are ignored and the normal
        // fallback chain applies -- a broken `accent` should not black out the
        // UI. `mode` is the exception: it is matched textually, not as a colour.
        let palette = Palette::parse(
            "accent = [\"#ffffff\"]\nbackground = \"#000000\"\naccent2 = { r = 1 }\n",
        )
        .unwrap();
        assert_eq!(palette.lookup("accent"), palette.lookup("blue"));
        assert_eq!(palette.lookup("background"), Some(Rgb::new(0, 0, 0)));
    }
}
