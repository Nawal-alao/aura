//! Converts the resolved Omarchy palette into ratatui styles.
//!
//! Lives in the TUI crate rather than `aura-theme` on purpose: it keeps the
//! theme dependency pointing one way, so the palette resolver stays testable
//! without a terminal and without pulling ratatui into the daemon.

use aura_theme::{Mode, Rgb, Theme};
use ratatui::style::{Color, Modifier, Style};

/// Converts a palette colour to a ratatui colour.
///
/// Truecolor rather than indexed: Omarchy themes carry full 24-bit values, and
/// quantising to 256 colours would visibly drift from the bar. This requires the
/// terminal to advertise truecolor, which every Omarchy terminal does.
fn rgb(value: Rgb) -> Color {
    Color::Rgb(value.r, value.g, value.b)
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

    pub selection: Style,
    pub selection_focused: Style,
    pub badge: Style,
    pub badge_text: Style,
    pub mention: Style,
    pub danger: Style,
    pub own: Style,

    pub mode_insert: Style,
    pub mode_normal: Style,
    pub mode_command: Style,

    /// Pane focus indicator, e.g. a left border bar.
    pub focus_bar: Style,
    pub help_key: Style,
    pub help_text: Style,
    pub search_match: Style,
}

impl Styles {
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
            danger: Style::default().fg(rgb(theme.danger)),
            own: Style::default().fg(rgb(theme.own)),

            mode_insert,
            mode_normal,
            mode_command,

            focus_bar: Style::default()
                .bg(rgb(theme.focus))
                .add_modifier(Modifier::BOLD),
            help_key: Style::default()
                .fg(rgb(theme.accent))
                .add_modifier(Modifier::BOLD),
            help_text: Style::default().fg(rgb(theme.muted)),
            search_match: Style::default()
                .bg(rgb(theme.selection))
                .fg(rgb(theme.selection_foreground))
                .add_modifier(Modifier::BOLD),
        }
    }

    /// Background style for the given mode indicator.
    #[allow(dead_code)] // drawn by the status bar once it is built out
    pub fn mode(&self, mode: crate::keymap::Mode) -> Style {
        match mode {
            crate::keymap::Mode::Normal => self.mode_normal,
            crate::keymap::Mode::Insert => self.mode_insert,
            crate::keymap::Mode::Command => self.mode_command,
            crate::keymap::Mode::Login => self.mode_insert,
        }
    }
}

/// Whether a theme is light, for anything that needs to invert a default.
#[allow(dead_code)] // used once the light-mode variants land
pub fn is_light(theme: &Theme) -> bool {
    theme.mode == Mode::Light
}

#[cfg(test)]
mod tests {
    use super::Styles;
    use aura_theme::Theme;
    use ratatui::style::{Color, Modifier};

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
        assert_eq!(styles.focus_bar.bg, styles.focus_border.fg);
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
}
