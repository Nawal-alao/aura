//! Converts the resolved Omarchy palette into ratatui styles.
//!
//! Lives in the TUI crate rather than `aura-theme` on purpose: it keeps the
//! theme dependency pointing one way, so the palette resolver stays testable
//! without a terminal and without pulling ratatui into the daemon.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use aura_core::config::ReplyGlyphColour;
use aura_theme::{Mode, Rgb, Theme};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

/// How many distinct sender colours are handed out.
///
/// Ten, because it is a wheel: the hues are placed by hand around the colour
/// circle and adding one more would put it beside a neighbour.
const SENDER_COLORS: usize = 10;

/// Minimum contrast a sender colour must keep against the background. A theme's
/// accent or ANSI colours are tuned for a bar or a prompt, not for a column of
/// names on the terminal background, so the ones that fall below this are nudged
/// toward the foreground before they are used.
const SENDER_CONTRAST: f32 = 3.0;

/// How far a reply's glyph and rail are pulled back toward the background, from
/// 0 (as loud as the author's name) to 1 (invisible against the background).
///
/// A third of the way is where the glyphs read as furniture rather than as
/// content: enough to see the shape of a quote, never enough to compete with
/// the name they are introducing.
const GLYPH_BACKGROUND_MIX: f32 = 0.35;

/// Minimum contrast a reply glyph keeps against the background.
///
/// Lower than a sender name's, on purpose -- the glyph is a signpost, not text
/// -- but with a floor, because "35% background" on a low-contrast dark theme
/// (or a pale light one) is a marker nobody can find, and the mix is then
/// lifted along its own axis until it clears this.
const GLYPH_CONTRAST: f32 = 2.2;

/// Minimum contrast for a reply's quoted line. Same floor as a sender name:
/// the quote is meant to read as a different *kind* of line, not a dimmer one.
const REPLY_CONTRAST: f32 = 3.0;

/// How far the quoted text of a reply sits between the theme's dimmest colour
/// and its foreground, from 0 (as dim as a timestamp) to 1 (as bright as the
/// message body). Two thirds keeps it clearly darker than the answer while
/// still reading as prose rather than decoration.
const QUOTE_MIX: f32 = 0.66;

/// Below this contrast the recessed surface is indistinguishable from the
/// window background, so a frameless layout cannot tell its panels apart by
/// fill alone and draws a quiet vertical rule between them instead. Chosen from
/// the built-in dark themes, whose surfaces sit only slightly off the page.
const PANEL_SEPARATOR_CONTRAST: f32 = 1.15;

/// Contrast floor a link's label must clear.
///
/// Higher than a sender name's: a link is read, not skimmed, and an accent
/// picked for a border is routinely too dim to carry a sentence.
const LINK_CONTRAST: f32 = 4.5;

/// How far the domain beside a link is pulled toward the theme's dim grey, from
/// 0 (as loud as the label) to 1 (as quiet as a timestamp). Most of the way,
/// so it reads as a footnote to the link rather than as a second link.
const DOMAIN_MIX: f32 = 0.6;

/// Contrast floor for the domain beside a link.
///
/// Lower than the label's, because it is the *supporting* half of the warning:
/// the reader needs it to be there and readable, not to draw the eye.
const DOMAIN_CONTRAST: f32 = 3.5;

/// How far the loading skeleton's lit end sits from its surface, toward the text
/// colour.
///
/// The resting bars sit on the theme's surface; the shimmer lifts them toward
/// the text colour. Large enough that the twenty-level ramp reaches visibly
/// distinct shades on a dark theme (too small a step collapses the gradient to a
/// couple of values), but still furniture rather than content: the placeholder
/// must never outshine the messages that replace it.
const SKELETON_MIX: f32 = 0.30;

/// How far the welcome banner's shimmer lifts the accent toward the text colour.
///
/// The banner is the one loud thing during a first sync, so its sweep is a
/// brightening of the accent rather than a move away from it.
const BANNER_MIX: f32 = 0.45;

/// Contrast floor the quoted text must clear.
///
/// The quote is secondary *content*, not chrome: a theme whose dim and bright
/// extremes are close together would leave it at the contrast of a clock face,
/// which the reader is asked to skim. The floor is what makes "secondary" mean
/// "quieter", not "harder".
const QUOTE_CONTRAST: f32 = 4.5;

/// How far everything behind a modal popup is pulled toward the window
/// background, from 0 (untouched) to 1 (the background itself).
///
/// Past halfway: the backdrop reads as furniture behind the popup rather than
/// as a second thing to read, without vanishing so completely that the reader
/// loses the shape of the window.
pub(crate) const SCRIM_MIX: f32 = 0.55;

/// Converts a palette colour to a ratatui colour.
///
/// Truecolor rather than indexed: Omarchy themes carry full 24-bit values, and
/// quantising to 256 colours would visibly drift from the bar. This requires the
/// terminal to advertise truecolor, which every Omarchy terminal does.
fn rgb(value: Rgb) -> Color {
    Color::Rgb(value.r, value.g, value.b)
}

/// Pulls a resolved palette colour toward the scrim background.
///
/// `None` when the colour is not one this client resolved -- the terminal
/// default, or an indexed ANSI entry -- so the caller falls back to the
/// terminal's own dim attribute.
fn scrim(color: Color, background: Rgb) -> Option<Color> {
    match color {
        Color::Rgb(r, g, b) => Some(rgb(Rgb::new(r, g, b).mix(background, SCRIM_MIX))),
        _ => None,
    }
}

/// Pre-computed styles, so the draw loop never recomputes a blend.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // the full style set lands with the real UI panels
pub struct Styles {
    pub background: Style,
    pub surface: Style,
    pub surface_alt: Style,
    pub foreground: Style,
    pub muted: Style,
    pub faint: Style,

    pub accent: Style,
    pub focus_border: Style,
    pub normal_border: Style,
    pub divider: Style,
    /// The accent bar a focused frameless pane draws down its left edge.
    pub focus_bar: Style,
    /// The quiet vertical rule between frameless panes, drawn only when the
    /// recessed surface does not separate them from the page on its own.
    pub rule: Style,

    pub selection: Style,
    pub selection_focused: Style,
    pub badge: Style,
    pub badge_text: Style,
    pub mention: Style,
    pub danger: Style,
    pub own: Style,

    /// The `↳` that opens a reply's quote line. A hue of its own, so an answer
    /// reads as an answer at a glance rather than as one more body line.
    pub reply: Style,
    /// The quoted text of a reply, dimmer than a body and brighter than the
    /// clock.
    pub quote: Style,
    /// A link's label.
    pub link: Style,
    /// The destination's domain, drawn beside the label.
    pub link_domain: Style,

    pub mode_insert: Style,
    pub mode_normal: Style,
    pub mode_command: Style,

    /// Pane focus indicator, e.g. a left border bar.
    pub help_key: Style,
    pub help_text: Style,
    pub search_match: Style,

    /// One colour per sender, picked by a stable hash of the display name so a
    /// given person keeps the same colour from one line to the next and from one
    /// run to the next.
    pub sender_colors: [Style; SENDER_COLORS],

    /// The theme this was built from. Kept whole rather than copied into fields
    /// because the reply glyphs are a colour *operation* -- the quoted author's
    /// own hue, mixed back toward whatever background it sits on -- and a
    /// resolved `Style` cannot be mixed after the fact. Every colour the palette
    /// hands out is derived on demand, so it stays the current theme's.
    theme: Theme,
}

impl Styles {
    /// The three lualine sections for a mode: the coloured block, the
    /// secondary block and the filler.
    pub(crate) fn lualine(&self, mode: crate::keymap::Mode) -> (Style, Style, Style) {
        use crate::keymap::Mode;
        let color = match mode {
            Mode::Insert => self.theme.own,
            Mode::Command => self.theme.yellow,
            _ => self.theme.accent,
        };
        let a = Style::default()
            .bg(rgb(color))
            .fg(rgb(self.theme.background))
            .add_modifier(Modifier::BOLD);
        let b = Style::default().bg(rgb(self.theme.surface_alt)).fg(rgb(color));
        let c = Style::default()
            .bg(rgb(self.theme.surface))
            .fg(rgb(self.theme.muted));
        (a, b, c)
    }

    pub fn new(theme: &Theme) -> Self {
        let background = Style::default()
            .bg(rgb(theme.background))
            .fg(rgb(theme.foreground));
        let surface = Style::default()
            .bg(rgb(theme.surface))
            .fg(rgb(theme.foreground));
        let surface_alt = Style::default()
            .bg(rgb(theme.surface_alt))
            .fg(rgb(theme.foreground));

        // Focus reads as a coloured border; an unfocused pane keeps the theme's
        // own muted tone so the active one is obvious without a heavy line.
        let focus_border = Style::default().fg(rgb(theme.focus));
        let normal_border = Style::default().fg(rgb(theme.divider()));

        // The selected row needs to differ from the *focused* row: focus goes in
        // the border and weight, selection goes in the background. Without the
        // split, moving focus within a pane looks like nothing happened.
        let selection = Style::default()
            .bg(rgb(theme.selection))
            .fg(rgb(theme.foreground));
        let selection_focused = Style::default()
            .bg(rgb(theme.selection))
            .fg(rgb(theme.foreground))
            .add_modifier(Modifier::BOLD);

        // A reply keeps its own hue (cyan, distinct from the accent that draws
        // borders and the hashed sender colours) so the quoted line is visibly a
        // reply even before you read it.
        let reply = Style::default().fg(rgb(theme.cyan.ensure_contrast(
            theme.background,
            theme.foreground,
            REPLY_CONTRAST,
        )));

        // The quoted text sits between the clock's dim grey and the body's own
        // foreground: readable at a glance, never competing with the answer. It
        // is mixed out of the theme's two extremes rather than written down, so
        // it belongs to whichever theme is active, and then lifted to a
        // contrasting floor -- a low-contrast theme would otherwise leave the
        // quote as unreadable as the timestamps it is meant to outrank.
        let quote = theme
            .faint
            .mix(theme.foreground, QUOTE_MIX)
            .ensure_contrast(theme.background, theme.foreground, QUOTE_CONTRAST);

        // A link is drawn in the theme's accent, underlined, and lifted to a
        // contrast floor: an accent tuned for a two-cell border is often too
        // dim to read a sentence in. The destination's *domain* sits beside it
        // in a tone pulled toward the dim grey, so the address a reader is
        // warned about is legible without competing with the label.
        let link = theme
            .accent
            .ensure_contrast(theme.background, theme.foreground, LINK_CONTRAST);
        let link_domain = theme.accent.mix(theme.faint, DOMAIN_MIX).ensure_contrast(
            theme.background,
            theme.foreground,
            DOMAIN_CONTRAST,
        );

        let mode_insert = Style::default()
            .fg(rgb(theme.accent))
            .add_modifier(Modifier::BOLD);
        let mode_normal = Style::default().fg(rgb(theme.muted));
        let mode_command = Style::default()
            .fg(rgb(theme.yellow))
            .add_modifier(Modifier::BOLD);

        Self {
            background,
            surface,
            surface_alt,
            foreground: Style::default().fg(rgb(theme.foreground)),
            muted: Style::default().fg(rgb(theme.muted)),
            faint: Style::default().fg(rgb(theme.faint)),

            accent: Style::default().fg(rgb(theme.accent)),
            focus_border,
            normal_border,
            divider: Style::default().fg(rgb(theme.divider())),
            focus_bar: Style::default().bg(rgb(theme.accent)),
            rule: Style::default().bg(rgb(theme.divider())),

            selection,
            selection_focused,
            badge: Style::default()
                .bg(rgb(theme.badge))
                .fg(rgb(theme.badge_foreground))
                .add_modifier(Modifier::BOLD),
            badge_text: Style::default().fg(rgb(theme.badge_foreground)),
            mention: Style::default()
                .fg(rgb(theme.mention))
                .add_modifier(Modifier::BOLD),
            quote: Style::default().fg(rgb(quote)),
            link: Style::default()
                .fg(rgb(link))
                .add_modifier(Modifier::UNDERLINED),
            link_domain: Style::default().fg(rgb(link_domain)),
            danger: Style::default().fg(rgb(theme.danger)),
            own: Style::default().fg(rgb(theme.own)),
            reply,

            mode_insert,
            mode_normal,
            mode_command,

            help_key: Style::default()
                .fg(rgb(theme.accent))
                .add_modifier(Modifier::BOLD),
            help_text: Style::default().fg(rgb(theme.muted)),
            search_match: Style::default()
                .bg(rgb(theme.selection))
                .fg(rgb(theme.selection_foreground))
                .add_modifier(Modifier::BOLD),

            sender_colors: sender_colors(theme),
            theme: *theme,
        }
    }

    /// Dims everything behind a modal popup.
    ///
    /// Called once, after the body is drawn and before the popup: every cell in
    /// `area` is pulled toward the window background, so the popup is the one
    /// surface left at full strength. The popup's own `Clear` then resets its
    /// rectangle and repaints it, so the popup is never dimmed by this.
    ///
    /// A colour this client resolved itself (truecolor, from the palette) is
    /// mixed numerically toward the background. The foreground of anything else
    /// -- the terminal default, an indexed ANSI entry -- carries no value we
    /// could mix, so it is pulled back with the terminal's dim attribute, the
    /// closest honest equivalent. An unmixed background is already the page and
    /// is left alone.
    pub fn dim_backdrop(&self, buffer: &mut Buffer, area: Rect) {
        let background = self.theme.background;
        for row in area.y..area.bottom() {
            for column in area.x..area.right() {
                let cell = &mut buffer[(column, row)];
                cell.fg = match scrim(cell.fg, background) {
                    Some(color) => color,
                    None => {
                        cell.modifier |= Modifier::DIM;
                        cell.fg
                    }
                };
                cell.bg = scrim(cell.bg, background).unwrap_or(cell.bg);
            }
        }
    }

    /// The style the `╭─` and the rail of a quoted message are drawn in.
    ///
    /// The quoted author's own colour -- the one their name is already drawn in,
    /// or the theme's own colour when the message is mine -- mixed back toward
    /// the background so the symbols stay quieter than the name beside them. A
    /// full-intensity glyph wins its row, and a reference the reader cannot look
    /// past is not a reference.
    ///
    /// The mix is then lifted to a contrast floor of its own: on a low-contrast
    /// theme, or on a light one, "35% background" is close enough to the
    /// background to vanish, and a reply marker nobody can see is worse than a
    /// loud one.
    ///
    /// `Sender` (the default) is the per-person route. `Muted` takes the theme's
    /// grey instead, for readers who want the glyphs to recede behind every
    /// author.
    pub fn reply_glyph(&self, author: Option<Color>, choice: ReplyGlyphColour) -> Style {
        let background = self.theme.background;
        let base = match choice {
            ReplyGlyphColour::Muted => self.theme.muted,
            ReplyGlyphColour::Sender => match author {
                Some(Color::Rgb(r, g, b)) => Rgb::new(r, g, b),
                // An unresolved author -- a quote the daemon could not decrypt,
                // or a line drawn outside a palette -- reads as the theme's grey.
                _ => self.theme.muted,
            },
        };
        let quieted = base.mix(background, GLYPH_BACKGROUND_MIX);
        Style::default().fg(rgb(lift(quieted, &self.theme, GLYPH_CONTRAST)))
    }

    /// The colour a sender's name is drawn in.
    ///
    /// A stable hash, not a counter: the same name must land on the same colour
    /// whether it arrives first or thousandth, and whether this run follows the
    /// last. `DefaultHasher::new` is deterministic (no random seed), so the
    /// mapping survives a restart.
    pub fn sender(&self, name: &str) -> Style {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        let index = (hasher.finish() as usize) % SENDER_COLORS;
        self.sender_colors[index]
    }

    /// Whether the recessed surface separates from the window background on its
    /// own. When it does not, a frameless layout draws a quiet rule between
    /// panels; when it does, the fill does the work and no rule is needed.
    pub fn panels_need_separator(&self) -> bool {
        self.theme.surface.contrast_ratio(self.theme.background) < PANEL_SEPARATOR_CONTRAST
    }

    /// The two colours the loading skeleton's bars run between.
    ///
    /// The base is the theme's surface -- what the recessed body sits on -- and
    /// the lit end is a step toward the text colour, so the shimmer reads as
    /// "content is coming" on a dark theme and as a soft tint on a light one.
    /// Returned as raw RGB so the shimmer can interpolate between them smoothly;
    /// a pair of fixed styles would step and flicker.
    pub fn skeleton_bounds(&self) -> (Rgb, Rgb) {
        let base = self.theme.surface;
        (base, base.mix(self.theme.foreground, SKELETON_MIX))
    }

    /// The two colours the welcome banner's letters run between.
    ///
    /// The base is the theme's accent and the lit end a step toward the text
    /// colour, so the same sweep crosses the banner without changing its hue.
    pub fn banner_bounds(&self) -> (Rgb, Rgb) {
        let base = self.theme.accent;
        (base, base.mix(self.theme.foreground, BANNER_MIX))
    }

    /// Background style for the given mode indicator.
    #[allow(dead_code)] // drawn by the status bar once it is built out
    pub fn mode(&self, mode: crate::keymap::Mode) -> Style {
        match mode {
            crate::keymap::Mode::Normal => self.mode_normal,
            crate::keymap::Mode::Insert => self.mode_insert,
            crate::keymap::Mode::Command => self.mode_command,
            crate::keymap::Mode::Search => self.mode_command,
            crate::keymap::Mode::Login | crate::keymap::Mode::Create => self.mode_insert,
        }
    }
}

/// Whether a theme is light, for anything that needs to invert a default.
#[allow(dead_code)] // used once the light-mode variants land
pub fn is_light(theme: &Theme) -> bool {
    theme.mode == Mode::Light
}

/// The palette of sender colours, each guaranteed readable on the
/// background.
///
/// A fixed wheel, deliberately not the theme's own hues: a palette is two or
/// three related colours, so handing its hues out per person collapses. On the
/// crimson theme `accent`, `red` and `danger` are all `#FF0000`; on a dark
/// teal theme the accent and the cyan are the same mint. Two people in one
/// conversation then read as one, which is the opposite of the point.
///
/// These ten are chosen for separation around the wheel and belong to no
/// palette at all. Each one is then lifted on its own axis until it is visible
/// on whatever background the active theme puts behind it, so they stay
/// readable in a dark theme and in a light one.
const SENDER_HUES: [Rgb; SENDER_COLORS] = [
    Rgb::new(0xF0, 0x5A, 0x4F), // coral
    Rgb::new(0xF0, 0x8A, 0x3C), // orange
    Rgb::new(0xE8, 0xC3, 0x3C), // amber
    Rgb::new(0xA8, 0xCE, 0x45), // lime
    Rgb::new(0x5F, 0xCB, 0x7A), // green
    Rgb::new(0x35, 0xC9, 0xB4), // teal
    Rgb::new(0x3F, 0xB6, 0xE8), // azure
    Rgb::new(0x7B, 0x8C, 0xF0), // periwinkle
    Rgb::new(0xB9, 0x7B, 0xE8), // violet
    Rgb::new(0xF0, 0x7F, 0xB8), // pink
];

fn sender_colors(theme: &Theme) -> [Style; SENDER_COLORS] {
    std::array::from_fn(|index| {
        let color = lift(SENDER_HUES[index], theme, SENDER_CONTRAST);
        Style::default().fg(rgb(color))
    })
}

/// Pulls `color` until it clears `minimum` on the background, along its own
/// lightness rather than toward the theme's foreground.
///
/// [`Rgb::ensure_contrast`] mixes toward the foreground, and that is the wrong
/// axis for a hue: on the cream theme every lifted hue drifts toward brown and
/// the wheel stops being a wheel. Toward white on a dark background and toward
/// black on a light one keeps the hue, which is what makes the colour say who
/// the person is.
fn lift(color: Rgb, theme: &Theme, minimum: f32) -> Rgb {
    if color.contrast_ratio(theme.background) >= minimum {
        return color;
    }
    let target = if theme.is_light() {
        Rgb::BLACK
    } else {
        Rgb::WHITE
    };
    let mut candidate = color;
    for step in 1..=16 {
        candidate = color.mix(target, step as f32 / 16.0);
        if candidate.contrast_ratio(theme.background) >= minimum {
            break;
        }
    }
    candidate
}

/// A small convenience for the lualine: take `self`'s background and
/// `other`'s foreground, keeping `self`'s modifiers.
pub(crate) trait StyleExt {
    fn patch(self, other: Style) -> Style;
}

impl StyleExt for Style {
    fn patch(self, other: Style) -> Style {
        let bg = other.bg.or(self.bg).unwrap_or(Color::Reset);
        let fg = other.fg.or(self.fg).unwrap_or(Color::Reset);
        Style::default().bg(bg).fg(fg)
    }
}

#[cfg(test)]
mod tests {
    use super::Styles;
    use aura_theme::{Rgb, Theme};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Modifier, Style};

    fn styles(theme: &Theme) -> Styles {
        Styles::new(theme)
    }

    #[test]
    fn background_matches_the_palette_exactly() {
        let theme = Theme::default();
        let styles = styles(&theme);
        assert_eq!(
            styles.background.bg,
            Some(Color::Rgb(
                theme.background.r,
                theme.background.g,
                theme.background.b
            ))
        );
    }

    #[test]
    fn focus_and_unfocused_borders_differ() {
        let styles = styles(&Theme::default());
        assert_ne!(styles.focus_border.fg, styles.normal_border.fg);
        // Focus is carried by the border alone, so the focused and unfocused
        // panes can never disagree about which one is live.
        let theme = Theme::default();
        assert_eq!(
            styles.focus_border.fg,
            Some(super::rgb(theme.focus)),
            "the focused border is drawn in the theme's focus colour"
        );
    }

    #[test]
    fn selection_differs_from_selection_focused_only_in_weight() {
        let styles = styles(&Theme::default());
        assert_eq!(styles.selection.bg, styles.selection_focused.bg);
        assert_ne!(
            styles.selection.add_modifier,
            styles.selection_focused.add_modifier
        );
        assert!(
            styles
                .selection_focused
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn insert_mode_is_the_loudest_indicator() {
        let styles = styles(&Theme::default());
        // The mode indicator is the one place weight matters, so insert must
        // stand out from normal and command.
        assert!(styles.mode_insert.add_modifier.contains(Modifier::BOLD));
        assert!(!styles.mode_normal.add_modifier.contains(Modifier::BOLD));
        assert_ne!(styles.mode_insert.fg, styles.mode_normal.fg);
    }

    #[test]
    fn mode_dispatch_matches_the_enum() {
        let styles = styles(&Theme::default());
        assert_eq!(
            styles.mode(crate::keymap::Mode::Insert).fg,
            styles.mode_insert.fg
        );
        assert_eq!(
            styles.mode(crate::keymap::Mode::Normal).fg,
            styles.mode_normal.fg
        );
        assert_eq!(
            styles.mode(crate::keymap::Mode::Command).fg,
            styles.mode_command.fg
        );
    }

    /// The modal scrim pulls a resolved colour toward the theme background by
    /// exactly [`super::SCRIM_MIX`], and a colour this client did not resolve
    /// (the terminal default) falls back to the dim attribute because it cannot
    /// be mixed.
    #[test]
    fn the_scrim_pulls_the_backdrop_toward_the_background() {
        let theme = Theme::default();
        let styles = styles(&theme);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer[(0, 0)].set_fg(super::rgb(theme.foreground));
        buffer[(0, 0)].set_bg(super::rgb(theme.surface));
        buffer[(1, 0)].set_fg(Color::Reset);

        styles.dim_backdrop(&mut buffer, Rect::new(0, 0, 2, 1));

        assert_eq!(
            buffer[(0, 0)].fg,
            super::rgb(theme.foreground.mix(theme.background, super::SCRIM_MIX)),
            "a palette colour is mixed toward the background"
        );
        assert_eq!(
            buffer[(0, 0)].bg,
            super::rgb(theme.surface.mix(theme.background, super::SCRIM_MIX)),
            "the surface behind the popup is mixed too"
        );
        assert!(
            !buffer[(0, 0)].modifier.contains(Modifier::DIM),
            "a mixed colour is not also dimmed, or it would double back"
        );
        assert!(
            buffer[(1, 0)].modifier.contains(Modifier::DIM),
            "an unmixable colour takes the dim attribute instead"
        );
    }

    #[test]
    fn the_reply_colour_is_readable_and_set_apart_from_quiet_text() {
        let theme = Theme::default();
        let styles = styles(&theme);
        // Readable on the background...
        let Some(Color::Rgb(r, g, b)) = styles.reply.fg else {
            panic!("reply has no colour")
        };
        assert!(Rgb::new(r, g, b).contrast_ratio(theme.background) >= super::REPLY_CONTRAST - 0.01);
        // ...and clearly not just another shade of the quiet text it replaces.
        assert_ne!(styles.reply.fg, styles.muted.fg);
        assert_ne!(styles.reply.fg, styles.faint.fg);
    }

    #[test]
    fn a_sender_keeps_the_same_colour_across_calls_and_runs() {
        let styles = styles(&Theme::default());
        // Stable: the same name must resolve to the same colour every time, or
        // every redraw (and every restart) would recolour the conversation.
        for name in ["@ana:matrix.org", "@bob:matrix.org", "@carol:matrix.org"] {
            assert_eq!(
                format!("{:?}", styles.sender(name).fg),
                format!("{:?}", styles.sender(name).fg),
                "{name} changed colour between lookups"
            );
        }
        // Spread over several names, at least two colours must appear, or the
        // whole feature is decorative. Asserting on a pair would be flaky: with
        // eight buckets two names collide routinely.
        let distinct: std::collections::HashSet<String> = [
            "@ana:matrix.org",
            "@bob:matrix.org",
            "@carol:matrix.org",
            "@dave:matrix.org",
            "@erin:matrix.org",
            "@frank:matrix.org",
        ]
        .iter()
        .map(|name| format!("{:?}", styles.sender(name).fg))
        .collect();
        assert!(distinct.len() >= 2, "sender colours collapsed to one");
    }

    #[test]
    fn every_sender_colour_clears_the_contrast_floor() {
        let theme = Theme::default();
        let styles = styles(&theme);
        for name in [
            "@ana:matrix.org",
            "@bob:matrix.org",
            "@carol:matrix.org",
            "@dave:matrix.org",
            "@erin:matrix.org",
        ] {
            let Color::Rgb(r, g, b) = styles.sender(name).fg.unwrap() else {
                panic!("a sender colour is not RGB");
            };
            let ratio = aura_theme::Rgb::new(r, g, b).contrast_ratio(theme.background);
            assert!(
                ratio >= super::SENDER_CONTRAST - 0.01,
                "{name} only reached {ratio:.2}:1 against the background"
            );
        }
    }

    /// A sender colour is a person, not a decoration. Every one of them has to
    /// survive on whatever background the active theme puts behind it, and no
    /// two may collapse into the same colour -- which is exactly what happened
    /// when they were drawn from the theme's own palette: on the crimson theme
    /// `accent`, `red` and `danger` are all `#FF0000`, so two people read as
    /// one.
    #[test]
    fn every_sender_colour_is_distinct_and_readable_on_every_theme() {
        for builtin in aura_theme::BUILTINS {
            let theme = builtin.theme();
            let styles = styles(&theme);
            let slug = builtin.slug;

            let mut seen: Vec<(u8, u8, u8)> = Vec::new();
            for slot in &styles.sender_colors {
                let Some(Color::Rgb(r, g, b)) = slot.fg else {
                    panic!("{slug}: a sender colour is not RGB");
                };
                let contrast = Rgb::new(r, g, b).contrast_ratio(theme.background);
                assert!(
                    contrast >= super::SENDER_CONTRAST - 0.01,
                    "{slug}: a sender colour only reached {contrast:.2}:1 on the background"
                );
                assert!(
                    !seen.contains(&(r, g, b)),
                    "{slug}: two sender colours collapsed onto #{r:02x}{g:02x}{b:02x}"
                );
                seen.push((r, g, b));
            }
        }
    }

    /// The wheel is not the theme's palette, and this is the shape that proves
    /// it: on a monochrome theme the sender colours are still spread around the
    /// colour circle rather than all sharing its dominant channel.
    #[test]
    fn a_monochrome_theme_still_gets_a_colourful_wheel() {
        let monochrome = aura_theme::Palette::parse(
            r##"
mode = "dark"
background = "#2A0D0D"
foreground = "#F7E3E3"
accent = "#FF0000"
red = "#FF0000"
green = "#FF0000"
yellow = "#FF0000"
blue = "#FF0000"
magenta = "#FF0000"
cyan = "#FF0000"
"##,
        )
        .expect("the monochrome fixture parses");
        let theme = Theme::from_palette(&monochrome);
        let styles = styles(&theme);

        let in_the_red_family = styles
            .sender_colors
            .iter()
            .filter(|slot| match slot.fg {
                Some(Color::Rgb(r, g, b)) => r > g.saturating_add(40) && r > b.saturating_add(40),
                _ => false,
            })
            .count();

        assert!(
            in_the_red_family < super::SENDER_COLORS / 2,
            "a red theme handed out {in_the_red_family} reds of {} -- the wheel              collapsed into the palette",
            super::SENDER_COLORS
        );
    }

    /// The glyphs of a quoted message take the quoted author's colour, pulled
    /// back toward the background so the name beside them stays the loudest
    /// thing on the line.
    #[test]
    fn a_reply_glyph_is_the_author_colour_quieted_toward_the_background() {
        let theme = Theme::default();
        let styles = styles(&theme);
        let author = Color::Rgb(theme.accent.r, theme.accent.g, theme.accent.b);

        let quieted = theme
            .accent
            .mix(theme.background, super::GLYPH_BACKGROUND_MIX);
        let glyph = styles.reply_glyph(Some(author), super::ReplyGlyphColour::Sender);
        assert_eq!(
            glyph.fg,
            Some(Color::Rgb(quieted.r, quieted.g, quieted.b)),
            "the glyph is the author's colour, quieted"
        );
        assert_ne!(glyph.fg, Some(author), "and never as loud as the name");

        // `muted` takes the theme's grey instead, whoever wrote the quote --
        // quieted and floored the same way, so it stays as quiet as the
        // sender route.
        let muted = styles.reply_glyph(Some(author), super::ReplyGlyphColour::Muted);
        let expected_muted = super::lift(
            theme
                .muted
                .mix(theme.background, super::GLYPH_BACKGROUND_MIX),
            &theme,
            super::GLYPH_CONTRAST,
        );
        assert_eq!(
            muted.fg,
            Some(super::rgb(expected_muted)),
            "the muted grey, quieted"
        );
        assert_ne!(
            muted.fg, glyph.fg,
            "and a different colour from the author's"
        );
    }

    /// "35% background" is invisible on a low-contrast theme, and on a light
    /// one, so the quieted colour is lifted along its own axis until it clears a
    /// floor of its own. Derived from the active theme throughout: nothing about
    /// the result is written down.
    #[test]
    fn a_reply_glyph_clears_its_own_floor_on_every_theme() {
        for builtin in aura_theme::BUILTINS {
            let theme = builtin.theme();
            let styles = styles(&theme);
            let slug = builtin.slug;
            // The worst author there is: a colour sitting almost on top of the
            // background, which used to vanish without a trace.
            let buried = Color::Rgb(
                theme.background.r.saturating_add(2),
                theme.background.g.saturating_add(2),
                theme.background.b.saturating_add(2),
            );

            for choice in [
                super::ReplyGlyphColour::Sender,
                super::ReplyGlyphColour::Muted,
            ] {
                let Some(Color::Rgb(r, g, b)) = styles.reply_glyph(Some(buried), choice).fg else {
                    panic!("{slug}: a glyph colour is not RGB");
                };
                let contrast = Rgb::new(r, g, b).contrast_ratio(theme.background);
                assert!(
                    contrast >= super::GLYPH_CONTRAST - 0.01,
                    "{slug}: a reply glyph only reached {contrast:.2}:1 -- invisible"
                );
            }
        }
    }

    /// Frameless panels put the conversation and the room list on the recessed
    /// surface, so the text has to stay legible against that fill -- not just
    /// against the window background it used to sit on. Covered on both a light
    /// theme and the dark ones, since the two regimes fail in opposite ways.
    #[test]
    fn panel_text_stays_legible_on_a_light_and_two_dark_themes() {
        let mut light = 0;
        let mut dark = 0;
        for builtin in aura_theme::BUILTINS {
            let theme = builtin.theme();
            let slug = builtin.slug;

            let foreground = theme.foreground.contrast_ratio(theme.surface);
            assert!(
                foreground >= 4.5,
                "{slug}: body text only reached {foreground:.2}:1 on the panel surface"
            );
            let muted = theme.muted.contrast_ratio(theme.surface);
            assert!(
                muted >= 3.0,
                "{slug}: secondary text only reached {muted:.2}:1 on the panel surface"
            );

            match theme.mode {
                aura_theme::Mode::Light => light += 1,
                aura_theme::Mode::Dark => dark += 1,
            }
        }
        assert!(light >= 1, "the suite needs at least one light theme");
        assert!(dark >= 2, "the suite needs at least two dark themes");
    }
}
