//! Word-wrapping that keeps every span's style.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Word-wraps every line to `width` display columns, preserving each span's
/// style. `width == 0` means "do not wrap" and is returned untouched.
///
/// The timeline's prose and a code block's panel both need a line broken to a
/// width without the colours it was drawn with coming apart, so one
/// implementation answers both rather than two drifting into disagreeing
/// about where a line ends.
pub(crate) fn wrap_lines(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return lines;
    }
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let line_width: usize = line
            .spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        if line_width <= width {
            out.push(line);
            continue;
        }
        for row in wrap_chars(&styled_chars(&line), width) {
            out.push(spans_to_line(row));
        }
    }
    out
}

/// Flattens a line into styled characters, so wrapping can split mid-span
/// without losing the style of either half.
pub(crate) fn styled_chars(line: &Line<'static>) -> Vec<(char, Style)> {
    let mut chars = Vec::new();
    for span in &line.spans {
        for ch in span.content.chars() {
            chars.push((ch, span.style));
        }
    }
    chars
}

/// Greedy word wrap over styled characters: breaks at the last space that fits,
/// and falls back to a hard break inside a word too long for one row. Whitespace
/// at a break is dropped rather than carried to the next row.
pub(crate) fn wrap_chars(chars: &[(char, Style)], width: usize) -> Vec<Vec<(char, Style)>> {
    let mut rows: Vec<Vec<(char, Style)>> = Vec::new();
    let mut row: Vec<(char, Style)> = Vec::new();
    let mut row_width = 0usize;
    let mut last_space: Option<usize> = None;

    for &(ch, style) in chars {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if row_width + char_width > width && !row.is_empty() {
            if let Some(at) = last_space {
                // Carry the partial word after the space onto the next row.
                let tail = row.split_off(at + 1);
                row.pop();
                rows.push(std::mem::take(&mut row));
                row_width = tail
                    .iter()
                    .map(|(c, _)| UnicodeWidthChar::width(*c).unwrap_or(0))
                    .sum();
                row = tail;
            } else {
                rows.push(std::mem::take(&mut row));
                row_width = 0;
            }
            last_space = None;
        }
        row_width += char_width;
        row.push((ch, style));
        if ch == ' ' {
            last_space = Some(row.len() - 1);
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    rows
}

/// Rebuilds a line from styled characters, merging neighbours that share a
/// style so wrapping does not shatter a run of text into one span per character.
pub(crate) fn spans_to_line(chars: Vec<(char, Style)>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (ch, style) in chars {
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(ch),
            _ => spans.push(Span::styled(ch.to_string(), style)),
        }
    }
    Line::from(spans)
}
