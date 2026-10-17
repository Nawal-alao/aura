//! Shared chrome for the three body panels: the room list, the timeline and the
//! room info pane.
//!
//! Framed mode draws the familiar rounded border, and the border's colour is the
//! focus signal. Frameless mode drops the border: each panel is a recessed
//! surface inset by a column, with its title on a quiet header line. Focus is
//! then carried by an accent bar down the left edge and an accent title. When
//! the surface is too close to the page to separate the panels on its own, the
//! left edge carries a quiet rule instead.
//!
//! Overlays (help, the theme picker, choice lists) draw their own borders and do
//! not go through here; frameless is a property of the body, not of the window.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::style::Styles;
use crate::ui::App;

/// What a framed panel fills its interior with.
#[derive(Clone, Copy)]
pub(crate) enum Fill {
    /// The window background; the timeline reads as the page itself.
    Background,
    /// A recessed surface; the room list and the room info pane sit on it.
    Surface,
}

/// Draws a panel's chrome and returns the inner area its content is drawn in.
///
/// `title` is the bare title; the padding around it is added here so the two
/// modes agree on what a panel is called.
pub(crate) fn draw(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    title: &str,
    focused: bool,
    fill: Fill,
) -> Rect {
    if app.frameless {
        frameless(frame, &app.styles, area, title, focused)
    } else {
        framed(frame, &app.styles, area, title, focused, fill)
    }
}

fn framed(
    frame: &mut Frame,
    styles: &Styles,
    area: Rect,
    title: &str,
    focused: bool,
    fill: Fill,
) -> Rect {
    let border = if focused {
        styles.focus_border
    } else {
        styles.normal_border
    };
    let style = match fill {
        Fill::Background => styles.background,
        Fill::Surface => styles.surface,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(border)
        .title(Span::styled(format!(" {title} "), styles.muted))
        .style(style);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn frameless(frame: &mut Frame, styles: &Styles, area: Rect, title: &str, focused: bool) -> Rect {
    // The panel is a recessed surface against the window background.
    frame.render_widget(Block::default().style(styles.surface), area);

    if area.width == 0 || area.height == 0 {
        return area;
    }

    // The left edge is the focus signal: an accent bar on the live pane, or a
    // quiet rule when the fill alone cannot separate the panels.
    let bar = Rect {
        x: area.x,
        y: area.y,
        width: 1,
        height: area.height,
    };
    if focused {
        frame.render_widget(Block::default().style(styles.focus_bar), bar);
    } else if styles.panels_need_separator() {
        frame.render_widget(Block::default().style(styles.rule), bar);
    }

    // A quiet header line, in the accent colour when the pane is live.
    let header_style = if focused { styles.accent } else { styles.muted };
    let header = Rect {
        x: area.x + 1,
        y: area.y,
        width: area.width.saturating_sub(1),
        height: 1,
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            title.trim().to_string(),
            header_style,
        )))
        .style(styles.surface),
        header,
    );

    // One column of margin on each side, and the header row off the top.
    Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(1),
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::App;
    use crate::ui::panel::{self, Fill};
    use crate::ui::test_util::{app_with, app_with_theme, bg_at, buffer_text, fg_at, room};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    /// Draws one panel into its own backend and returns the terminal plus the
    /// inner area the panel reported.
    fn draw_panel(
        app: &App,
        title: &str,
        focused: bool,
        fill: Fill,
        area: Rect,
    ) -> (Terminal<TestBackend>, Rect) {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut inner = Rect::default();
        terminal
            .draw(|frame| {
                inner = panel::draw(frame, app, area, title, focused, fill);
            })
            .unwrap();
        (terminal, inner)
    }

    #[test]
    fn a_framed_panel_draws_a_border_around_its_title() {
        let app = app_with(vec![]);
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, inner) = draw_panel(&app, "rooms", true, Fill::Surface, area);
        let text = buffer_text(&terminal);
        assert!(
            text.contains("rooms"),
            "the title is on the border:\n{text}"
        );
        assert!(
            text.contains('\u{256d}'),
            "a rounded top-left corner:\n{text}"
        );
        // The inner area is inset by the border on every side.
        assert_eq!(inner, Rect::new(1, 1, area.width - 2, area.height - 2));
    }

    #[test]
    fn a_frameless_panel_drops_the_border_and_keeps_a_header() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, inner) = draw_panel(&app, "rooms", false, Fill::Surface, area);
        let text = buffer_text(&terminal);

        assert!(
            text.contains("rooms"),
            "the header carries the title:\n{text}"
        );
        for corner in ['\u{256d}', '\u{256e}', '\u{2570}', '\u{256f}'] {
            assert!(
                !text.contains(corner),
                "frameless must draw no border corner ({corner:?}):\n{text}"
            );
        }
        // One column of side margin and the header row off the top.
        assert_eq!(inner, Rect::new(1, 1, area.width - 2, area.height - 1));
    }

    #[test]
    fn frameless_fills_the_panel_with_the_recessed_surface() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, _) = draw_panel(&app, "rooms", false, Fill::Surface, area);
        // A cell inside the panel, away from the edges, wears the surface.
        assert_eq!(bg_at(&terminal, 10, 5), app.styles.surface.bg);
    }

    #[test]
    fn frameless_focus_is_an_accent_bar_and_an_accent_title() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);

        let (focused, _) = draw_panel(&app, "rooms", true, Fill::Surface, area);
        // The left edge is a solid accent bar...
        assert_eq!(bg_at(&focused, 0, 5), app.styles.focus_bar.bg);
        // ...and the header is drawn in the accent too.
        assert_eq!(fg_at(&focused, 1, 0), app.styles.accent.fg);

        let (unfocused, _) = draw_panel(&app, "rooms", false, Fill::Surface, area);
        // Without focus the left edge is not the accent bar, and the title is
        // the quiet grey.
        assert_ne!(bg_at(&unfocused, 0, 5), app.styles.focus_bar.bg);
        assert_eq!(fg_at(&unfocused, 1, 0), app.styles.muted.fg);
    }

    #[test]
    fn frameless_rides_on_the_surface_when_it_already_separates() {
        // The default theme raises its surface well clear of the page, so the
        // fill alone reads as a panel and no rule is needed.
        let mut app = app_with(vec![]);
        app.frameless = true;
        assert!(!app.styles.panels_need_separator());
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, _) = draw_panel(&app, "rooms", false, Fill::Surface, area);
        assert_eq!(
            bg_at(&terminal, 0, 5),
            app.styles.surface.bg,
            "an unfocused panel wears the surface straight down its edge"
        );
    }

    #[test]
    fn frameless_falls_back_to_a_rule_when_the_surface_matches_the_page() {
        // A palette that names no recess leaves the surface equal to the
        // background, so the quiet vertical rule is what tells the panels
        // apart.
        let mut theme = aura_theme::Theme::default();
        theme.surface = theme.background;
        let mut app = app_with_theme(theme, vec![]);
        app.frameless = true;
        assert!(
            app.styles.panels_need_separator(),
            "equal surface and background cannot separate on their own"
        );

        let area = Rect::new(0, 0, 40, 10);
        let (terminal, _) = draw_panel(&app, "rooms", false, Fill::Surface, area);
        assert_eq!(
            bg_at(&terminal, 0, 5),
            app.styles.rule.bg,
            "an unfocused panel draws the quiet rule when the fill is not enough"
        );
    }

    /// The three body panels, in both modes: frameless keeps every panel's title
    /// and drops the borders, framed keeps the borders.
    #[test]
    fn the_three_panels_render_in_both_modes() {
        fn render(frameless: bool) -> String {
            let mut app = app_with(vec![room("!a:matrix.org", "Ana", 0, 0)]);
            app.show_room_info = true;
            app.frameless = frameless;
            let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
            terminal
                .draw(|frame| crate::ui::draw(frame, &mut app))
                .unwrap();
            buffer_text(&terminal)
        }

        for frameless in [false, true] {
            let text = render(frameless);
            for title in ["rooms", "Ana", "room info"] {
                assert!(
                    text.contains(title),
                    "frameless={frameless}: panel {title:?} missing:\n{text}"
                );
            }
            if frameless {
                assert!(
                    !text.contains('\u{256d}'),
                    "frameless body must have no borders:\n{text}"
                );
            } else {
                assert!(
                    text.contains('\u{256d}'),
                    "framed body draws its borders:\n{text}"
                );
            }
        }
    }
}
