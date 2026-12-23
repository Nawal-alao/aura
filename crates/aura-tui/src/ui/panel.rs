//! Shared chrome for the three body panels: the room list, the timeline and the
//! room info pane.
//!
//! Framed mode draws the familiar rounded border, and the border's colour is the
//! focus signal. Frameless mode drops the border: each panel is a recessed
//! surface inset by a column, with an optional title on a quiet header line.
//! Focus is carried by the lualine and any visible title. When the surface
//! cannot separate panels from the page, a thin foreground rule marks the edge.
//!
//! Overlays (help, the theme picker, choice lists) draw their own borders and do
//! not go through here; frameless is a property of the body, not of the window.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::style::Styles;
use crate::ui::App;

/// Draws a panel's chrome and returns the inner area its content is drawn in.
///
/// Framed panels draw their border and title only: no opaque interior fill, so
/// the terminal's transparency stays visible through the panel (including the
/// rooms list). Frameless mode paints its own recessed surface explicitly.
///
/// `title` is the bare title; the padding around it is added here so the two
/// modes agree on what a panel is called. Frameless panels may omit it when
/// another part of the chrome already names their content.
pub(crate) fn draw(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    title: Option<&str>,
    focused: bool,
) -> Rect {
    if app.frameless {
        frameless(frame, &app.styles, area, title, focused)
    } else {
        framed(frame, &app.styles, area, title, focused)
    }
}

fn framed(
    frame: &mut Frame,
    styles: &Styles,
    area: Rect,
    title: Option<&str>,
    focused: bool,
) -> Rect {
    let border = if focused {
        styles.focus_border
    } else {
        styles.normal_border
    };
    // Framed panels draw their border and title only: no opaque interior fill,
    // so the terminal's transparency stays visible through the panel (including
    // the rooms list).
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Plain)
        .border_style(border);
    let block = if let Some(title) = title {
        block.title(Span::styled(format!(" {title} "), styles.muted))
    } else {
        block
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn frameless(
    frame: &mut Frame,
    styles: &Styles,
    area: Rect,
    title: Option<&str>,
    focused: bool,
) -> Rect {
    // The panel is a recessed surface against the window background.
    frame.render_widget(Block::default().style(styles.surface), area);

    if area.width == 0 || area.height == 0 {
        return area;
    }

    // Focus lives in the lualine and any visible title. Adjacent panes keep a
    // thin separator when the fill cannot tell them apart.
    if area.x > 0 && styles.panels_need_separator() {
        let edge = Rect {
            x: area.x,
            y: area.y,
            width: 1,
            height: area.height,
        };
        frame.render_widget(
            Block::default()
                .borders(Borders::LEFT)
                .border_type(ratatui::widgets::BorderType::Plain)
                .border_style(styles.divider),
            edge,
        );
    }

    let header_height = if let Some(title) = title {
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
        1
    } else {
        0
    };

    // Keep the side margin and reclaim the header row when no title is needed.
    Rect {
        x: area.x + 1,
        y: area.y + header_height,
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(header_height),
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::App;
    use crate::ui::panel;
    use crate::ui::test_util::{app_with, app_with_theme, bg_at, buffer_text, fg_at, room};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    /// Draws one panel into its own backend and returns the terminal plus the
    /// inner area the panel reported.
    fn draw_panel(
        app: &App,
        title: Option<&str>,
        focused: bool,
        area: Rect,
    ) -> (Terminal<TestBackend>, Rect) {
        let mut terminal = Terminal::new(TestBackend::new(area.width, area.height)).unwrap();
        let mut inner = Rect::default();
        terminal
            .draw(|frame| {
                inner = panel::draw(frame, app, area, title, focused);
            })
            .unwrap();
        (terminal, inner)
    }

    #[test]
    fn a_framed_panel_draws_a_border_around_its_title() {
        let app = app_with(vec![]);
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, inner) = draw_panel(&app, Some("rooms"), true, area);
        let text = buffer_text(&terminal);
        assert!(
            text.contains("rooms"),
            "the title is on the border:\n{text}"
        );
        assert!(
            text.contains('\u{250c}'),
            "a square top-left corner:\n{text}"
        );
        // The inner area is inset by the border on every side.
        assert_eq!(inner, Rect::new(1, 1, area.width - 2, area.height - 2));
    }

    #[test]
    fn a_frameless_panel_drops_the_border_and_keeps_a_header() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, inner) = draw_panel(&app, Some("rooms"), false, area);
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
        let (terminal, _) = draw_panel(&app, Some("rooms"), false, area);
        // A cell inside the panel, away from the edges, wears the surface.
        assert_eq!(bg_at(&terminal, 10, 5), app.styles.surface.bg);
    }

    #[test]
    fn frameless_focus_is_only_an_accent_title() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);

        let (focused, _) = draw_panel(&app, Some("rooms"), true, area);
        // No focus bar: the left edge wears the surface...
        assert_eq!(bg_at(&focused, 0, 5), app.styles.surface.bg, "no focus bar");
        // ...and the header is drawn in the accent too.
        assert_eq!(fg_at(&focused, 1, 0), app.styles.accent.fg);

        let (unfocused, _) = draw_panel(&app, Some("rooms"), false, area);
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
        let (terminal, _) = draw_panel(&app, Some("rooms"), false, area);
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

        // A pane with content before it draws the rule down its full edge.
        let area = Rect::new(2, 0, 38, 10);
        let (terminal, _) = draw_panel(&app, Some("rooms"), false, area);
        for row in area.y..area.y + area.height {
            assert_eq!(
                terminal.backend().buffer()[(area.x, row)].symbol(),
                "│",
                "the separator is a thin line on row {row}"
            );
            assert_eq!(fg_at(&terminal, area.x, row), app.styles.divider.fg);
            assert_eq!(bg_at(&terminal, area.x, row), app.styles.surface.bg);
        }
    }

    #[test]
    fn a_frameless_panel_without_a_title_reclaims_the_header_row() {
        let mut app = app_with(vec![]);
        app.frameless = true;
        let area = Rect::new(0, 0, 40, 10);
        let (terminal, inner) = draw_panel(&app, None, false, area);

        assert!(
            !buffer_text(&terminal).contains("rooms"),
            "an untitled panel draws no heading"
        );
        assert_eq!(inner, Rect::new(1, 0, area.width - 2, area.height));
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
            for title in ["Aura", "Ana", "room info"] {
                assert!(
                    text.contains(title),
                    "frameless={frameless}: panel {title:?} missing:\n{text}"
                );
            }
            if frameless {
                assert!(
                    !text.contains('\u{250c}'),
                    "frameless body must have no borders:\n{text}"
                );
            } else {
                assert!(
                    text.contains('\u{250c}'),
                    "framed body draws its borders:\n{text}"
                );
            }
        }
    }
}
