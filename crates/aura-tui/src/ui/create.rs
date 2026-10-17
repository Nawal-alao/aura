//! The create dialog: a small form for a new room or space.
//!
//! A room is more than a name, so `:create` opens this rather than making one
//! from the command line: the reader names it, says whether it is public, files
//! it under a space, invites people. It is a modal popup over the timeline --
//! Tab walks the fields, Enter on the toggle flips it or on the space field
//! opens the picker, Enter elsewhere submits, Esc backs out. The same surface
//! draws the parent picker: a list of the account's own spaces, plus a "no
//! space" row, so nesting is a choice and un-nesting is a choice too.

use ratatui::Frame;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::style::Styles;
use crate::ui::App;
use crate::ui::model::{CreateFocus, CreateForm, ParentPicker};

/// Columns the field label occupies, before its value. Wide enough for the
/// longest label ("Visible") plus a gap.
const LABEL_WIDTH: usize = 8;

/// The dialog's height: six field rows, a blank, a reserved error row and a
/// legend, plus the two border rows. Reserved error row rather than a growing
/// popup, so a refusal does not make the box jump.
const CREATE_HEIGHT: u16 = 11;

pub(super) fn draw_create(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = app.create.as_ref() else {
        return;
    };
    let styles = &app.styles;

    let width = super::popup_width(area);
    let height = CREATE_HEIGHT.min(super::popup_max_height(area));
    let popup = super::centered_rect(area, width, height);

    frame.render_widget(Clear, popup);
    let title = if form.picker.is_some() {
        " choose a space "
    } else {
        form.title()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(styles.focus_border)
        .title(Span::styled(title, styles.accent))
        .style(styles.surface);
    frame.render_widget(block, popup);

    let inner = popup.inner(Margin {
        vertical: 1,
        horizontal: 2,
    });
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    if let Some(picker) = form.picker.as_ref() {
        draw_picker(frame, picker, inner, styles);
        return;
    }

    draw_fields(frame, form, inner, styles);
}

/// The form's rows: each field on its own line, then the error, then the legend.
fn draw_fields(frame: &mut Frame, form: &CreateForm, inner: Rect, styles: &Styles) {
    // The error takes the row under the fields; the legend is the last row. Both
    // are carved off the bottom so the fields keep the top even on a short
    // terminal.
    let legend_row = Rect {
        x: inner.x,
        y: inner.bottom().saturating_sub(1),
        width: inner.width,
        height: 1,
    };
    let error_row = Rect {
        x: inner.x,
        y: inner.bottom().saturating_sub(2),
        width: inner.width,
        height: 1,
    };

    let focus = form.focus;
    let rows = [
        (
            CreateFocus::Name,
            "",
            form.name.as_str(),
            Some(form.name_cursor),
            true,
        ),
        (
            CreateFocus::Topic,
            "",
            form.topic.as_str(),
            Some(form.topic_cursor),
            true,
        ),
        (CreateFocus::Visibility, "", "", None, false),
        (
            CreateFocus::Alias,
            "#",
            form.alias.as_str(),
            Some(form.alias_cursor),
            form.public,
        ),
        (CreateFocus::Parent, "", "", None, true),
        (
            CreateFocus::Invite,
            "",
            form.invite.as_str(),
            Some(form.invite_cursor),
            true,
        ),
    ];

    for (index, (field, prefix, value, cursor, enabled)) in rows.iter().enumerate() {
        let y = inner.y + index as u16;
        if y >= error_row.y {
            break;
        }
        let rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        let focused = *field == focus;
        match field {
            CreateFocus::Visibility => {
                let text = if form.public {
                    "[x] public (listed)"
                } else {
                    "[ ] private (invite only)"
                };
                text_row(
                    frame,
                    styles,
                    rect,
                    field.label(),
                    "",
                    text,
                    focused,
                    None,
                    true,
                );
            }
            CreateFocus::Parent => {
                let text = form
                    .parent
                    .as_ref()
                    .map_or("(no space)", |(_, name)| name.as_str());
                text_row(
                    frame,
                    styles,
                    rect,
                    field.label(),
                    "",
                    text,
                    focused,
                    None,
                    true,
                );
            }
            _ => {
                let cursor = cursor.filter(|_| focused);
                text_row(
                    frame,
                    styles,
                    rect,
                    field.label(),
                    prefix,
                    value,
                    focused,
                    cursor,
                    *enabled,
                );
            }
        }
    }

    // The error line, when there is one: what stopped the last submit, in the
    // dialog rather than on the bottom bar, because it is the form that is
    // wrong.
    frame.render_widget(Paragraph::new("").style(styles.surface), error_row);
    if let Some(error) = &form.error {
        let line = Line::from(Span::styled(error.clone(), styles.danger));
        frame.render_widget(Paragraph::new(line).style(styles.surface), error_row);
    }

    let hint = match focus {
        CreateFocus::Visibility => "Enter: toggle",
        CreateFocus::Parent => "Enter: choose",
        _ => "Enter: create",
    };
    let legend = Line::from(vec![
        Span::styled(hint, styles.help_text),
        Span::styled("   Tab", styles.help_key),
        Span::styled(": next   ", styles.help_text),
        Span::styled("Esc", styles.help_key),
        Span::styled(": cancel", styles.help_text),
    ]);
    frame.render_widget(Paragraph::new(legend).style(styles.surface), legend_row);
}

/// One `label   value` row, with the caret placed at the end of the value when
/// the field is focused and it is a text field.
#[allow(clippy::too_many_arguments)]
fn text_row(
    frame: &mut Frame,
    styles: &Styles,
    rect: Rect,
    label: &str,
    prefix: &str,
    value: &str,
    focused: bool,
    cursor: Option<usize>,
    enabled: bool,
) {
    let label_style = if focused { styles.accent } else { styles.muted };
    let value_style = if !enabled {
        styles.muted
    } else if focused {
        styles.surface_alt
    } else {
        styles.foreground
    };
    let pad = LABEL_WIDTH.saturating_sub(label.width());
    let line = Line::from(vec![
        Span::styled(format!("{label}{}", " ".repeat(pad)), label_style),
        Span::styled(format!("{prefix}{value}"), value_style),
    ]);
    frame.render_widget(Paragraph::new(line).style(styles.surface), rect);

    if let Some(cursor) = cursor {
        let before = value.get(..cursor).unwrap_or(value);
        let x = rect.x
            + LABEL_WIDTH as u16
            + UnicodeWidthStr::width(prefix) as u16
            + UnicodeWidthStr::width(before) as u16;
        frame.set_cursor_position(Position {
            x: x.min(rect.right().saturating_sub(1)),
            y: rect.y,
        });
    }
}

/// The parent picker: the same popup, its body a list of spaces.
fn draw_picker(frame: &mut Frame, picker: &ParentPicker, inner: Rect, styles: &Styles) {
    let legend_row = Rect {
        x: inner.x,
        y: inner.bottom().saturating_sub(1),
        width: inner.width,
        height: 1,
    };
    let body_height = inner.height.saturating_sub(1) as usize;

    let offset = if body_height == 0 || picker.selected < body_height {
        0
    } else {
        picker.selected + 1 - body_height
    };
    let lines: Vec<Line<'static>> = picker
        .options
        .iter()
        .enumerate()
        .skip(offset)
        .take(body_height.max(1))
        .map(|(index, (_, name))| {
            let style = if index == picker.selected {
                styles.selection
            } else {
                styles.foreground
            };
            Line::from(Span::styled(name.clone(), style))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).style(styles.surface), inner);

    let legend = Line::from(vec![
        Span::styled("j/k", styles.help_key),
        Span::styled(": move   ", styles.help_text),
        Span::styled("Enter", styles.help_key),
        Span::styled(": choose   ", styles.help_text),
        Span::styled("Esc", styles.help_key),
        Span::styled(": back", styles.help_text),
    ]);
    frame.render_widget(Paragraph::new(legend).style(styles.surface), legend_row);
}
