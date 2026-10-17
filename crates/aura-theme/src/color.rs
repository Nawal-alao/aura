//! Colour primitives.
//!
//! Deliberately dependency-free so this crate stays usable outside the TUI, and
//! so the palette resolver can be unit-tested without a terminal.

use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const BLACK: Self = Self::new(0, 0, 0);
    pub const WHITE: Self = Self::new(255, 255, 255);

    /// Parses the colour formats that appear in an Omarchy `colors.toml`.
    ///
    /// Accepts `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb(r,g,b)`, `rgba(r,g,b,a)`
    /// and `0xAARRGGBB`. Anything else yields `None`, which callers treat as
    /// "this key is not a colour" -- notably gradient values such as
    /// `hyprland_active_border`.
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }

        let body = match value.strip_prefix('#') {
            Some(hex) => hex,
            None => match value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
            {
                Some(hex) => hex,
                None => return parse_functional(value),
            },
        };

        match body.len() {
            3 => {
                let digit = |index: usize| u8::from_str_radix(&body[index..index + 1], 16).ok();
                let scale = |c: u8| c * 17;
                Some(Self::new(
                    scale(digit(0)?),
                    scale(digit(1)?),
                    scale(digit(2)?),
                ))
            }
            6 => Some(Self::new(
                u8::from_str_radix(&body[0..2], 16).ok()?,
                u8::from_str_radix(&body[2..4], 16).ok()?,
                u8::from_str_radix(&body[4..6], 16).ok()?,
            )),
            8 => {
                // 0x-prefixed values from older themes are 0xAARRGGBB; a
                // '#'-prefixed 8-digit value is 0xRRGGBBAA. Dropping alpha
                // either way keeps the palette usable.
                let offset = if value.starts_with('#') { 0 } else { 2 };
                Some(Self::new(
                    u8::from_str_radix(&body[offset..offset + 2], 16).ok()?,
                    u8::from_str_radix(&body[offset + 2..offset + 4], 16).ok()?,
                    u8::from_str_radix(&body[offset + 4..offset + 6], 16).ok()?,
                ))
            }
            _ => None,
        }
    }

    /// Blends `self` towards `other`.
    ///
    /// Mirrors `mix_color` in `omarchy-theme-set-templates` so a derived colour
    /// in Aura is byte-identical to the same derivation in every other Omarchy
    /// themed app. Rounding matters here: it is why `int(x + 0.5)` shows up.
    pub fn mix(self, other: Self, amount: f32) -> Self {
        let amount = amount.clamp(0.0, 1.0);
        let blend = |start: u8, end: u8| {
            let start = f32::from(start);
            let end = f32::from(end);
            (start * (1.0 - amount) + end * amount + 0.5).clamp(0.0, 255.0) as u8
        };
        Self::new(
            blend(self.r, other.r),
            blend(self.g, other.g),
            blend(self.b, other.b),
        )
    }

    /// Relative luminance per WCAG, used to pick readable foregrounds.
    pub fn luminance(self) -> f32 {
        let channel = |c: u8| {
            let c = f32::from(c) / 255.0;
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(self.r) + 0.7152 * channel(self.g) + 0.0722 * channel(self.b)
    }

    /// Black or white, whichever stays legible on `self`.
    pub fn readable_on(self) -> Self {
        if self.luminance() > 0.45 {
            Self::new(0, 0, 0)
        } else {
            Self::new(255, 255, 255)
        }
    }

    /// WCAG contrast ratio between two colours: 1.0 for identical, up to 21.0.
    pub fn contrast_ratio(self, other: Self) -> f32 {
        let (a, b) = (self.luminance(), other.luminance());
        let (high, low) = if a >= b { (a, b) } else { (b, a) };
        (high + 0.05) / (low + 0.05)
    }

    /// Pushes `self` toward `reference` until it contrasts with `background` by
    /// at least `minimum`.
    ///
    /// Themes routinely pick a "muted" tone that sits almost on top of their own
    /// background, which renders as invisible secondary text. This keeps the
    /// theme's hue whenever it already passes and only walks it toward
    /// `reference` (usually the readable foreground) for the minimum needed, so
    /// a dim tone stays dim but stops being a blank.
    pub fn ensure_contrast(self, background: Self, reference: Self, minimum: f32) -> Self {
        if self.contrast_ratio(background) >= minimum {
            return self;
        }
        for step in 1..=10 {
            let candidate = self.mix(reference, step as f32 / 10.0);
            if candidate.contrast_ratio(background) >= minimum {
                return candidate;
            }
        }
        // `reference` is the readable foreground, so this only lands here for a
        // foreground that is itself invisible on the background.
        reference
    }
}

fn parse_functional(value: &str) -> Option<Rgb> {
    let lowered = value.trim().to_ascii_lowercase();
    let rest = lowered
        .strip_prefix("rgba")
        .or_else(|| lowered.strip_prefix("rgb"))?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;

    let mut parts = inner.split(',').map(str::trim);
    let red = parts.next()?.parse::<i64>().ok()?;
    let green = parts.next()?.parse::<i64>().ok()?;
    let blue = parts.next()?.parse::<i64>().ok()?;

    let clamp = |v: i64| v.clamp(0, 255) as u8;
    Some(Rgb::new(clamp(red), clamp(green), clamp(blue)))
}

impl fmt::Debug for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::Rgb;

    #[test]
    fn parses_hex_forms() {
        assert_eq!(Rgb::parse("#82FB9C"), Some(Rgb::new(0x82, 0xFB, 0x9C)));
        assert_eq!(Rgb::parse("#fff"), Some(Rgb::new(255, 255, 255)));
        assert_eq!(Rgb::parse("  #0B0C16  "), Some(Rgb::new(11, 12, 22)));
    }

    #[test]
    fn parses_functional_and_0x_forms() {
        assert_eq!(Rgb::parse("rgb(1,2,3)"), Some(Rgb::new(1, 2, 3)));
        assert_eq!(
            Rgb::parse("RGBA(30, 30, 46, 0.5)"),
            Some(Rgb::new(30, 30, 46))
        );
        // 0xAARRGGBB: alpha 0x11 is the high byte and is discarded.
        assert_eq!(Rgb::parse("0x11ddf7ff"), Some(Rgb::new(0xdd, 0xf7, 0xff)));
    }

    #[test]
    fn rejects_non_colours() {
        assert_eq!(Rgb::parse("dark"), None);
        assert_eq!(Rgb::parse(""), None);
        assert_eq!(Rgb::parse("rgba(26a269ee) rgba(2ec27eee) 45deg"), None);
    }

    #[test]
    fn mix_matches_omarchy_awk_rounding() {
        // background #1e1e2e darkened 25% toward black.
        let bg = Rgb::new(0x1e, 0x1e, 0x2e);
        let darker = bg.mix(Rgb::BLACK, 0.25);
        // int(30*0.75 + 0*0.25 + 0.5) == 23
        assert_eq!(darker, Rgb::new(23, 23, 35));

        let bright = bg.mix(Rgb::WHITE, 0.20);
        // int(30*0.8 + 255*0.2 + 0.5) == 75
        assert_eq!(bright.r, 75);
    }

    #[test]
    fn mix_clamps_out_of_range_amounts() {
        let base = Rgb::new(10, 20, 30);
        assert_eq!(base.mix(Rgb::WHITE, -1.0), base);
        assert_eq!(base.mix(Rgb::WHITE, 2.0), Rgb::WHITE);
    }

    #[test]
    fn readable_foreground_flips_with_luminance() {
        assert_eq!(Rgb::new(255, 255, 255).readable_on(), Rgb::BLACK);
        assert_eq!(Rgb::new(0, 0, 0).readable_on(), Rgb::new(255, 255, 255));
    }

    #[test]
    fn contrast_ratio_spans_identical_to_black_on_white() {
        assert!((Rgb::WHITE.contrast_ratio(Rgb::WHITE) - 1.0).abs() < 0.001);
        // The canonical maximum: black on white is 21:1.
        assert!((Rgb::BLACK.contrast_ratio(Rgb::WHITE) - 21.0).abs() < 0.1);
        // Symmetric.
        assert!(
            (Rgb::WHITE.contrast_ratio(Rgb::BLACK) - Rgb::BLACK.contrast_ratio(Rgb::WHITE)).abs()
                < 0.001
        );
    }

    #[test]
    fn ensure_contrast_leaves_a_readable_colour_untouched() {
        let on_black = Rgb::new(0xdd, 0xf7, 0xff);
        assert_eq!(
            on_black.ensure_contrast(Rgb::BLACK, Rgb::WHITE, 3.0),
            on_black
        );
    }

    #[test]
    fn ensure_contrast_lifts_an_invisible_colour_to_the_floor() {
        // A dim grey almost on top of the background: invisible before, legible
        // after, and still dimmer than a full-blown foreground.
        let background = Rgb::new(0x0b, 0x0c, 0x16);
        let invisible = Rgb::new(0x14, 0x16, 0x24);
        let lifted = invisible.ensure_contrast(background, Rgb::new(0xdd, 0xf7, 0xff), 3.0);
        assert!(lifted.contrast_ratio(background) >= 3.0);
        assert!(lifted.luminance() > invisible.luminance());
        assert!(lifted.luminance() < Rgb::new(0xdd, 0xf7, 0xff).luminance());
    }
}
