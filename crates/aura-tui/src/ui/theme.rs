//! The theme picker overlay.
//!
//! Aura ships its own themes and can also follow the active Omarchy one. The
//! picker is the one place the reader chooses between them: `:theme` opens it,
//! `j`/`k` (or the arrows) walk the list, `Enter` (or a digit) applies a choice
//! and `Esc` closes it. Applying a choice is the daemon-free half of the app --
//! it only repaints -- so the effect that comes out of here is handled locally by
//! the event loop rather than sent over the socket.

use aura_theme::Choice;
use ratatui::Frame;
use ratatui::layout::{Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::keymap::Key;
use crate::ui::App;

/// The list of choices under the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePicker {
    entries: Vec<Choice>,
    selected: usize,
    /// The choice currently in effect, marked in the list.
    current: String,
}

impl ThemePicker {
    /// Opens the list, starting on the choice that is in effect (or the first
    /// one when the current choice is somehow not in the list).
    pub fn new(entries: Vec<Choice>, current: &str) -> Self {
        let selected = entries
            .iter()
            .position(|choice| choice.slug == current)
            .unwrap_or(0);
        Self {
            entries,
            selected,
            current: current.to_string(),
        }
    }

    pub fn entries(&self) -> &[Choice] {
        &self.entries
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected_slug(&self) -> Option<&str> {
        self.entries
            .get(self.selected)
            .map(|choice| choice.slug.as_str())
    }

    pub fn is_current(&self, index: usize) -> bool {
        self.entries
            .get(index)
            .is_some_and(|choice| choice.slug == self.current)
    }

    /// Moves down, wrapping at the end.
    pub fn next(&mut self) {
        if !self.entries.is_empty() {
            self.selected = (self.selected + 1) % self.entries.len();
        }
    }

    /// Moves up, wrapping at the start.
    pub fn prev(&mut self) {
        if !self.entries.is_empty() {
            self.selected = if self.selected == 0 {
                self.entries.len() - 1
            } else {
                self.selected - 1
            };
        }
    }

    /// Jumps to a row, ignoring an out-of-range index.
    pub fn select(&mut self, index: usize) {
        if index < self.entries.len() {
            self.selected = index;
        }
    }
}

/// Applies one keypress to an open picker. Returns whether it was consumed.
///
/// Keys the picker does not own are left for the ordinary keymap: the caller
/// closes the overlay first, so a reader who reached for the wrong key still
/// acts on it rather than being trapped by a list.
pub fn handle_key(app: &mut App, key: &Key) -> bool {
    if app.theme_picker.is_none() {
        return false;
    }
    match key {
        Key::Char('j') => app.theme_picker_next(),
        Key::Char('k') => app.theme_picker_prev(),
        Key::Named(name) if name == "down" => app.theme_picker_next(),
        Key::Named(name) if name == "up" => app.theme_picker_prev(),
        Key::Named(name) if name == "enter" => app.confirm_theme(),
        Key::Named(name) if name == "esc" => {
            app.close_theme_picker();
            true
        }
        Key::Char(digit @ '1'..='9') => {
            let index = digit.to_digit(10).unwrap_or(1) as usize - 1;
            app.theme_picker_select(index);
            app.confirm_theme();
            true
        }
        _ => false,
    }
}

/// Draws the picker, centred over `area`.
pub fn draw_theme_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(picker) = app.theme_picker.as_ref() else {
        return;
    };
    let styles = &app.styles;
    let entries = picker.entries();

    // Wide enough for a name and its detail; tall enough for every row plus the
    // one-line border on each side.
    let width = 52.min(area.width);
    let height = (entries.len() as u16 + 3).min(area.height);
    let popup = Rect {
        x: area.width.saturating_sub(width) / 2,
        y: area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(" theme ", styles.accent))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(styles.focus_border)
        .style(styles.surface);
    frame.render_widget(block, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });

    let mut lines: Vec<Line> = Vec::with_capacity(entries.len());
    for (index, choice) in entries.iter().enumerate() {
        let marker = if picker.is_current(index) { "●" } else { " " };
        let name_style = if index == picker.selected_index() {
            styles.selection
        } else {
            styles.foreground
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{marker} {}", choice.name), name_style),
            Span::styled(format!("  {}", choice.detail), styles.muted),
        ]));
    }
    lines.push(Line::from(Span::styled(
        "Enter: apply   Esc: cancel",
        styles.help_text,
    )));

    frame.render_widget(Paragraph::new(lines).style(styles.surface), inner);
}

#[cfg(test)]
mod tests {
    use super::ThemePicker;
    use aura_theme::Choice;

    fn choice(slug: &str) -> Choice {
        Choice {
            slug: slug.to_string(),
            name: slug.to_string(),
            detail: String::new(),
        }
    }

    #[test]
    fn opens_on_the_current_choice() {
        let picker = ThemePicker::new(
            vec![
                choice("burnt-orange"),
                choice("terracotta"),
                choice("omarchy"),
            ],
            "terracotta",
        );
        assert_eq!(picker.selected_index(), 1);
        assert_eq!(picker.selected_slug(), Some("terracotta"));
        assert!(picker.is_current(1));
    }

    #[test]
    fn an_unknown_current_choice_starts_at_the_top() {
        let picker = ThemePicker::new(vec![choice("a"), choice("b")], "gone");
        assert_eq!(picker.selected_index(), 0);
        assert!(!picker.is_current(0));
    }

    #[test]
    fn navigation_wraps_both_ways() {
        let mut picker = ThemePicker::new(vec![choice("a"), choice("b"), choice("c")], "a");
        picker.prev();
        assert_eq!(picker.selected_slug(), Some("c"));
        picker.next();
        assert_eq!(picker.selected_slug(), Some("a"));

        picker.select(99);
        assert_eq!(picker.selected_index(), 0, "out-of-range select is ignored");
        picker.select(2);
        assert_eq!(picker.selected_slug(), Some("c"));
    }
}
