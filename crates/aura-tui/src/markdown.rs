//! Markdown rendering to ratatui Spans.

use aura_theme::{Rgb, Theme};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Converts an aura_theme Rgb to ratatui Color.
fn rgb(value: Rgb) -> Color {
    Color::Rgb(value.r, value.g, value.b)
}

/// Converts markdown text to a vector of ratatui Lines (each Line = one visual line).
///
/// This handles:
/// - Bold (**text**), Italic (*text*), Bold+Italic (***text***)
/// - Inline code (`code`)
/// - Code blocks (```lang\ncode\n```), with the fence's language as a label
/// - Links ([text](url)) as `text [link:url]`; when the label *is* the url,
///   just `[link:url]`, never the url twice
/// - Images ([alt](url)) as `[img:alt:url]`
/// - Headers (# ## ###)
/// - Blockquotes (> text)
/// - Horizontal rules (---)
/// - Lists (- item, 1. item), with `•`/numbered markers and nested indent
/// - Strikethrough (~~text~~)
pub fn markdown_to_lines(markdown: &str, theme: &Theme) -> Vec<Line<'static>> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);

    let parser = Parser::new_ext(markdown, options);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_line: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = Vec::new();
    let mut in_code_block = false;
    let mut code_block_lang = String::new();
    let mut code_block_content = String::new();
    let mut in_blockquote = false;
    let mut list_depth = 0usize;
    // Per list level: the next number for an ordered list, `None` for a
    // bullet one.
    let mut list_number: Vec<Option<usize>> = Vec::new();
    // Where the link or image being parsed started in `current_line`, so its
    // text can be folded into one marker span when it ends instead of being
    // shown both as a label and as part of the target.
    let mut link_url: Option<String> = None;
    let mut link_start = 0usize;
    let mut image_url: Option<String> = None;
    let mut image_title = String::new();
    let mut image_start = 0usize;
    let code_style = Style::default()
        .fg(rgb(theme.foreground))
        .bg(rgb(theme.surface_alt));
    let link_style = Style::default()
        .fg(rgb(theme.accent))
        .add_modifier(Modifier::UNDERLINED);
    let heading_style = Style::default()
        .fg(rgb(theme.accent))
        .add_modifier(Modifier::BOLD);
    let blockquote_style = Style::default()
        .fg(rgb(theme.muted))
        .add_modifier(Modifier::ITALIC);
    let marker_style = Style::default().fg(rgb(theme.muted));

    let push_current_line = |lines: &mut Vec<Line<'static>>,
                             current_line: &mut Vec<Span<'static>>,
                             in_blockquote: bool,
                             blockquote_style: Style| {
        if !current_line.is_empty() {
            let mut final_spans = current_line.clone();
            if in_blockquote {
                // Add blockquote prefix
                final_spans.insert(0, Span::styled("│ ", blockquote_style));
            }
            lines.push(Line::from(final_spans));
            current_line.clear();
        } else if in_blockquote {
            // Empty line in blockquote still shows the bar
            lines.push(Line::from(vec![Span::styled("│ ", blockquote_style)]));
        }
    };

    let apply_style = |span: Span<'static>, stack: &[Style]| -> Span<'static> {
        let mut style = Style::default();
        for s in stack {
            style = style.patch(*s);
        }
        span.style(style)
    };

    for event in parser {
        match event {
            Event::Start(tag) => {
                match tag {
                    Tag::Paragraph => {}
                    Tag::Heading { level, .. } => {
                        let _heading_level = Some(level);
                        let heading_modifier = match level {
                            HeadingLevel::H1 => Modifier::BOLD | Modifier::UNDERLINED,
                            HeadingLevel::H2 => Modifier::BOLD,
                            HeadingLevel::H3 => Modifier::BOLD,
                            _ => Modifier::BOLD,
                        };
                        style_stack.push(heading_style.add_modifier(heading_modifier));
                    }
                    Tag::BlockQuote(_) => {
                        in_blockquote = true;
                        style_stack.push(blockquote_style);
                    }
                    Tag::CodeBlock(kind) => {
                        in_code_block = true;
                        code_block_content.clear();
                        code_block_lang = match kind {
                            pulldown_cmark::CodeBlockKind::Fenced(lang) => lang.to_string(),
                            pulldown_cmark::CodeBlockKind::Indented => String::new(),
                        };
                    }
                    Tag::List(start) => {
                        // A nested list opens on its own line: the outer
                        // item's text is still in the open line when the
                        // sublist starts, and sharing one line would glue the
                        // parent's text to the first child's marker.
                        push_current_line(
                            &mut lines,
                            &mut current_line,
                            in_blockquote,
                            blockquote_style,
                        );
                        list_depth += 1;
                        // `None` marks an unordered list; an ordered one
                        // carries the number its first item starts at.
                        list_number.push(start.map(|number| number as usize));
                    }
                    Tag::Item => {
                        // The marker opens the item's line: `•` for bullets,
                        // the running number for ordered lists, indented by
                        // one step per nesting level.
                        let indent = "  ".repeat(list_depth.saturating_sub(1));
                        let marker = match list_number.last().copied().flatten() {
                            Some(number) => format!("{indent}{number}. "),
                            None => format!("{indent}• "),
                        };
                        current_line.push(Span::styled(marker, marker_style));
                    }
                    Tag::Emphasis => {
                        style_stack.push(Style::default().add_modifier(Modifier::ITALIC));
                    }
                    Tag::Strong => {
                        style_stack.push(Style::default().add_modifier(Modifier::BOLD));
                    }
                    Tag::Strikethrough => {
                        style_stack.push(Style::default().add_modifier(Modifier::CROSSED_OUT));
                    }
                    Tag::Link { dest_url, .. } => {
                        link_start = current_line.len();
                        link_url = Some(dest_url.to_string());
                        style_stack.push(link_style);
                    }
                    Tag::Image {
                        dest_url, title, ..
                    } => {
                        image_start = current_line.len();
                        image_url = Some(dest_url.to_string());
                        image_title = title.to_string();
                    }
                    Tag::Table(_) => {}
                    Tag::TableHead => {}
                    Tag::TableRow => {}
                    Tag::TableCell => {}
                    Tag::FootnoteDefinition(_) => {}
                    Tag::DefinitionList => {}
                    Tag::DefinitionListTitle => {}
                    Tag::DefinitionListDefinition => {}
                    _ => {}
                }
            }
            Event::End(tag_end) => {
                match tag_end {
                    TagEnd::Paragraph => {
                        push_current_line(
                            &mut lines,
                            &mut current_line,
                            in_blockquote,
                            blockquote_style,
                        );
                    }
                    TagEnd::Heading(_) => {
                        push_current_line(
                            &mut lines,
                            &mut current_line,
                            in_blockquote,
                            blockquote_style,
                        );
                        style_stack.pop();
                    }
                    TagEnd::BlockQuote(_) => {
                        in_blockquote = false;
                        style_stack.pop();
                    }
                    TagEnd::CodeBlock => {
                        in_code_block = false;
                        // The fence's language, when the sender bothered to
                        // name one: it is the only hint a reader has for what
                        // the blob below is supposed to be.
                        if !code_block_lang.is_empty() {
                            lines.push(Line::from(vec![Span::styled(
                                format!("  {code_block_lang}"),
                                Style::default()
                                    .fg(rgb(theme.muted))
                                    .add_modifier(Modifier::BOLD),
                            )]));
                        }
                        // Render code block lines - clone to owned strings for 'static lifetime
                        for code_line in code_block_content.lines() {
                            let owned_line = code_line.to_string();
                            lines.push(Line::from(vec![
                                Span::styled("  ", code_style),
                                Span::styled(owned_line, code_style),
                            ]));
                        }
                        // Empty line after code block
                        lines.push(Line::from(""));
                        code_block_content.clear();
                        code_block_lang.clear();
                    }
                    TagEnd::List(_) => {
                        list_depth -= 1;
                        list_number.pop();
                    }
                    TagEnd::Item => {
                        push_current_line(
                            &mut lines,
                            &mut current_line,
                            in_blockquote,
                            blockquote_style,
                        );
                        // The next sibling gets the next number.
                        if let Some(Some(number)) = list_number.last_mut() {
                            *number += 1;
                        }
                    }
                    TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                        style_stack.pop();
                    }
                    TagEnd::Link => {
                        style_stack.pop();
                        if let Some(url) = link_url.take() {
                            // The label, styled as it was rendered, spans from
                            // where the link started to here.
                            let spans: Vec<Span<'static>> =
                                current_line.drain(link_start..).collect();
                            let label: String =
                                spans.iter().map(|span| span.content.as_ref()).collect();
                            if label == url {
                                // An autolink: the label *is* the target, so
                                // show it once, in the conventional form.
                                current_line
                                    .push(Span::styled(format!("[link:{url}]"), link_style));
                            } else {
                                current_line.extend(spans);
                                if !label.is_empty() {
                                    current_line.push(Span::raw(" "));
                                }
                                current_line
                                    .push(Span::styled(format!("[link:{url}]"), link_style));
                            }
                        }
                    }
                    TagEnd::Image => {
                        if let Some(url) = image_url.take() {
                            let spans: Vec<Span<'static>> =
                                current_line.drain(image_start..).collect();
                            let alt: String =
                                spans.iter().map(|span| span.content.as_ref()).collect();
                            let alt = if alt.is_empty() {
                                image_title.as_str()
                            } else {
                                alt.as_str()
                            };
                            let marker = if alt.is_empty() {
                                format!("[img:{url}]")
                            } else {
                                format!("[img:{alt}:{url}]")
                            };
                            current_line.push(Span::styled(marker, link_style));
                        }
                    }
                    TagEnd::Table => {}
                    TagEnd::TableHead => {}
                    TagEnd::TableRow => {}
                    TagEnd::TableCell => {}
                    TagEnd::FootnoteDefinition => {}
                    TagEnd::DefinitionList => {}
                    TagEnd::DefinitionListTitle => {}
                    TagEnd::DefinitionListDefinition => {}
                    _ => {}
                }
            }
            Event::Text(text) => {
                let content = text.to_string();
                if in_code_block {
                    code_block_content.push_str(&content);
                } else {
                    let span = Span::raw(content);
                    let styled_span = apply_style(span, &style_stack);
                    current_line.push(styled_span);
                }
            }
            Event::Code(text) => {
                let span = Span::styled(text.to_string(), code_style);
                current_line.push(span);
            }
            Event::Html(_html) => {
                // Ignore raw HTML
            }
            Event::SoftBreak => {
                // Soft break = space in paragraph
                if !in_code_block {
                    current_line.push(Span::raw(" "));
                }
            }
            Event::HardBreak => {
                push_current_line(
                    &mut lines,
                    &mut current_line,
                    in_blockquote,
                    blockquote_style,
                );
            }
            Event::Rule => {
                push_current_line(
                    &mut lines,
                    &mut current_line,
                    in_blockquote,
                    blockquote_style,
                );
                lines.push(Line::from(vec![Span::styled(
                    "─".repeat(80),
                    Style::default().fg(rgb(theme.muted)),
                )]));
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                current_line.push(Span::styled(marker, Style::default().fg(rgb(theme.accent))));
            }
            _ => {}
        }
    }

    // Flush any remaining line
    push_current_line(
        &mut lines,
        &mut current_line,
        in_blockquote,
        blockquote_style,
    );

    // If no lines were produced (empty or only whitespace), return empty line
    if lines.is_empty() {
        lines.push(Line::from(""));
    }

    lines
}

/// Simple version that returns a single Line (for previews, room list, etc.)
#[allow(dead_code)]
pub fn markdown_to_spans(markdown: &str, theme: &Theme) -> Vec<Span<'static>> {
    let lines = markdown_to_lines(markdown, theme);
    // Flatten to single line with spaces between
    let mut spans = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        for span in &line.spans {
            spans.push(span.clone());
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_theme::Theme;
    use ratatui::style::Modifier;

    fn test_theme() -> Theme {
        Theme::default()
    }

    /// Every line's text, concatenated per line, for exact-format asserts.
    fn line_texts(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    fn only_line(markdown: &str) -> String {
        let theme = test_theme();
        let lines = line_texts(&markdown_to_lines(markdown, &theme));
        assert_eq!(lines.len(), 1, "expected one line, got {lines:?}");
        lines.into_iter().next().expect("one line")
    }

    #[test]
    fn test_bold() {
        let theme = test_theme();
        let spans = markdown_to_spans("**bold**", &theme);
        assert!(
            spans.iter().any(|s| s.style.add_modifier == Modifier::BOLD
                || s.style.sub_modifier == Modifier::BOLD)
        );
    }

    #[test]
    fn test_italic() {
        let theme = test_theme();
        let spans = markdown_to_spans("*italic*", &theme);
        assert!(
            spans
                .iter()
                .any(|s| s.style.add_modifier == Modifier::ITALIC
                    || s.style.sub_modifier == Modifier::ITALIC)
        );
    }

    #[test]
    fn test_inline_code() {
        let theme = test_theme();
        let spans = markdown_to_spans("`code`", &theme);
        // Code should have background color
        assert!(!spans.is_empty());
    }

    #[test]
    fn test_code_block() {
        let theme = test_theme();
        let lines = markdown_to_lines("```rust\nfn main() {}\n```", &theme);
        // Should have multiple lines for code block
        assert!(lines.len() >= 2);
    }

    #[test]
    fn test_link() {
        let theme = test_theme();
        let spans = markdown_to_spans("[link](https://example.com)", &theme);
        assert!(spans.iter().any(|s| s.content.contains("link:")));
    }

    #[test]
    fn test_blockquote() {
        let theme = test_theme();
        let lines = markdown_to_lines("> quoted text", &theme);
        assert!(
            lines
                .iter()
                .any(|l| l.spans.iter().any(|s| s.content.starts_with("│")))
        );
    }

    #[test]
    fn both_kinds_of_list_render_their_marker() {
        let theme = test_theme();
        assert_eq!(
            line_texts(&markdown_to_lines("- apple\n- banana", &theme)),
            vec!["• apple", "• banana"],
            "bullets where the source wrote dashes"
        );
        assert_eq!(
            line_texts(&markdown_to_lines("1. un\n2. deux", &theme)),
            vec!["1. un", "2. deux"],
            "running numbers where the source numbered"
        );
        assert_eq!(
            line_texts(&markdown_to_lines("3. trois\n4. quatre", &theme)),
            vec!["3. trois", "4. quatre"],
            "an ordered list starts at the number the sender chose"
        );
    }

    #[test]
    fn a_nested_list_indents_under_its_parent() {
        let theme = test_theme();
        assert_eq!(
            line_texts(&markdown_to_lines("- outer\n  - inner", &theme)),
            vec!["• outer", "  • inner"]
        );
    }

    #[test]
    fn a_labeled_link_keeps_the_label_and_names_the_target_once() {
        let theme = test_theme();
        let lines = line_texts(&markdown_to_lines("[Docs](https://docs.rs)", &theme));
        let text = lines.join("\n");
        assert!(text.contains("Docs"), "{text}");
        assert!(
            text.contains("[link:https://docs.rs]"),
            "the target is named, got: {text}"
        );
    }

    #[test]
    fn an_autolink_is_shown_exactly_once() {
        // The label and the target are the same bytes; appending the marker
        // to the label would print the url twice on one line.
        assert_eq!(
            only_line("<https://example.com/a>"),
            "[link:https://example.com/a]"
        );
        assert_eq!(
            only_line("[https://example.com/a](https://example.com/a)"),
            "[link:https://example.com/a]"
        );
    }

    #[test]
    fn an_image_folds_alt_and_target_into_one_marker() {
        assert_eq!(
            only_line("![a cat](mxc://server/id)"),
            "[img:a cat:mxc://server/id]"
        );
        assert_eq!(
            only_line("![](mxc://server/id)"),
            "[img:mxc://server/id]",
            "no alt: the url alone still says what arrived"
        );
    }

    #[test]
    fn a_code_block_carries_the_fence_language() {
        let theme = test_theme();
        let lines = line_texts(&markdown_to_lines("```rust\nfn main() {}\n```", &theme));
        assert_eq!(
            lines.first().map(String::as_str),
            Some("  rust"),
            "the fence's language sits above the code, at its indent"
        );
        assert!(
            lines.iter().any(|line| line.contains("fn main()")),
            "the code itself is still there: {lines:?}"
        );

        let lines = line_texts(&markdown_to_lines("```\nplain\n```", &theme));
        assert_eq!(
            lines.first().map(String::as_str),
            Some("  plain"),
            "an unnamed fence gets no label, just the code"
        );
    }
}
