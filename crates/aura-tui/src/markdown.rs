//! Markdown rendering to ratatui Spans.

use aura_theme::{Rgb, Theme};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Converts an aura_theme Rgb to ratatui Color.
fn rgb(value: Rgb) -> Color {
    Color::Rgb(value.r, value.g, value.b)
}

/// How far the domain beside a link is pulled toward the theme's dim grey.
const DOMAIN_MIX: f32 = 0.6;

/// Contrast floor for the domain beside a link: readable, and quieter than the
/// label it annotates.
const DOMAIN_CONTRAST: f32 = 3.5;

/// How many cells a bare address is shown at before it is abbreviated.
const MAX_BARE_URL_CELLS: usize = 60;

/// Converts markdown text to a vector of ratatui Lines (each Line = one visual line).
///
/// This handles:
/// - Bold (**text**), Italic (*text*), Bold+Italic (***text***)
/// - Inline code (`code`)
/// - Code blocks (```lang\ncode\n```), with the fence's language as a label
/// - Links ([text](url)) as the label, underlined, with the destination's
///   domain beside it when the label does not already say it -- never the
///   address twice, and never a literal `[link:...]`
/// - Images ([alt](url)) as `[img:alt:url]`
/// - Headers (# ## ###)
/// - Blockquotes (> text)
/// - Horizontal rules (---)
/// - Lists (- item, 1. item), with `•`/numbered markers and nested indent
/// - Strikethrough (~~text~~)
pub fn markdown_to_lines(markdown: &str, theme: &Theme) -> Vec<Line<'static>> {
    let mut discarded = Vec::new();
    markdown_to_lines_with_links(markdown, theme, &LinkDisplay::default(), &mut discarded)
}

/// How a link's destination is spelled out beside its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkDisplay {
    /// Show the destination's domain after a label that does not name it.
    pub domain_hint: bool,
}

impl Default for LinkDisplay {
    fn default() -> Self {
        Self { domain_hint: true }
    }
}

/// The same render, with the links it drew handed back.
///
/// A renderer that only draws the label has thrown away the address, and the
/// reader then has no way to open or copy what they just read -- so the links
/// come back alongside the lines, in the order they appear. `links` is the
/// caller's accumulator, exactly as `ids` is the registry that keeps a link's
/// marker stable across a redraw.
pub fn markdown_to_lines_with_links(
    markdown: &str,
    theme: &Theme,
    display: &LinkDisplay,
    links: &mut Vec<crate::links::Link>,
) -> Vec<Line<'static>> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);

    // The whole body is cleaned before anything is parsed, not just the pieces
    // a later pass happens to look at: a sender who can choose a message can
    // choose its bytes, and one of them can be a sequence that rewrites the
    // reader's terminal or hides one word inside another. Cleaning first means
    // every line, every label and every address that follows is already safe,
    // and the markdown structure that survives is the structure the sender
    // actually meant to send.
    let markdown = crate::links::sanitize(markdown);
    let markdown = markdown.as_str();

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
    // The domain beside a link is drawn quieter than the label: the reader
    // needs it, and it must not compete with the words they are reading.
    let link_domain_style = Style::default().fg(rgb(
        theme
            .accent
            .mix(theme.faint, DOMAIN_MIX)
            .ensure_contrast(theme.background, theme.foreground, DOMAIN_CONTRAST),
    ));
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
                            // where the link started to here. It becomes the
                            // link's own text: underlined, in the link colour,
                            // and never accompanied by a literal `[link:...]`.
                            let spans: Vec<Span<'static>> =
                                current_line.drain(link_start..).collect();
                            // The label is untrusted text like any other: a
                            // sender who can choose a label can choose the bytes
                            // behind it, and one of them could be an escape
                            // sequence that rewrites the reader's terminal.
                            // Cleaning it here rather than at the keypress means
                            // the drawn text is what a `gx` would open.
                            let spans: Vec<Span<'static>> = spans
                                .into_iter()
                                .map(|span| {
                                    Span::styled(
                                        crate::links::sanitize(span.content.as_ref()),
                                        span.style,
                                    )
                                })
                                .collect();
                            let label: String =
                                spans.iter().map(|span| span.content.as_ref()).collect();

                            // What the reader sees, and what the terminal would
                            // open, are kept apart from here on.
                            links.push(crate::links::Link {
                                url: url.clone(),
                                label: label.clone(),
                            });

                            // A bare address shown in full is the one case where
                            // the label *is* the address: it is shortened for the
                            // shelf but never rewritten, and never shown twice.
                            let autolink = label == url;
                            let shown = if autolink {
                                crate::links::shorten(&url, MAX_BARE_URL_CELLS)
                            } else {
                                label
                            };
                            for span in spans {
                                if autolink {
                                    // The label's own styling is dropped: the
                                    // address reads as one token.
                                    current_line.push(Span::styled(shown.clone(), link_style));
                                } else {
                                    let mut styled = span;
                                    styled.style = styled.style.patch(link_style);
                                    current_line.push(styled);
                                }
                            }

                            // The warning half of the link: the domain the
                            // address actually goes to, whenever the label has
                            // not already said so. A reader who cannot see where
                            // a link goes cannot decline it.
                            if display.domain_hint && !autolink {
                                let domain = crate::links::domain_of(&url);
                                // Compared case-insensitively: a sender who
                                // wrote `Docs.RS` has named the host as plainly
                                // as one who wrote `docs.rs`.
                                if !domain.is_empty()
                                    && !shown
                                        .to_lowercase()
                                        .contains(&domain.to_lowercase())
                                {
                                    current_line.push(Span::styled(
                                        format!(" ({domain})"),
                                        link_domain_style,
                                    ));
                                }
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
                    // A bare address in prose is still a link: it gets the same
                    // underline and colour as a labelled one, and is handed back
                    // for `gx`/`gy` like any other. Splitting the text on the
                    // addresses it contains is what makes that possible without
                    // a second pass that would have to know where the URLs are.
                    for piece in crate::links::split_on_urls(&content) {
                        match piece {
                            crate::links::Piece::Text(text) => {
                                let span = Span::raw(text.to_string());
                                let styled_span = apply_style(span, &style_stack);
                                current_line.push(styled_span);
                            }
                            crate::links::Piece::Url(url) => {
                                links.push(crate::links::Link {
                                    url: url.clone(),
                                    label: crate::links::shorten(
                                        &url,
                                        MAX_BARE_URL_CELLS,
                                    ),
                                });
                                // The span's own styling is kept, so a URL
                                // inside a heading or a code span reads as one.
                                // The prose around the URL keeps its own
                                // styling; the address gets the link's on top
                                // of it, so one inside a heading still reads
                                // as a heading.
                                let styled = apply_style(Span::raw(url), &style_stack);
                                current_line.push(Span::styled(
                                    styled.content,
                                    styled.style.patch(link_style),
                                ));
                            }
                        }
                    }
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

/// The first line of `markdown`, as plain text with every formatting marker
/// dropped.
///
/// Used for the one-line preview a reply shows of its target: the sender wrote
/// `**Juice**`, but a quote that printed the asterisks back would read as a bug
/// rather than as emphasis. Only the first source line is kept -- a quote is a
/// hint at what is being answered, not the message itself -- so a soft break
/// (the newline inside a paragraph) ends the scan.
pub fn plain_first_line(markdown: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    let parser = Parser::new_ext(markdown, options);

    let mut text = String::new();
    for event in parser {
        match event {
            Event::Text(content) | Event::Code(content) => text.push_str(&content),
            Event::SoftBreak | Event::HardBreak => break,
            _ => {}
        }
    }
    text.trim().to_string()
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

    /// A label is what the reader sees; the address behind it is not printed.
    /// Only the domain is added, and only when the label has not already said
    /// where the link goes.
    #[test]
    fn a_label_link_shows_the_label_and_names_the_domain() {
        let (lines, links) = render("[Docs](https://docs.rs)");
        assert_eq!(link_labels(&links), vec!["Docs"]);
        assert_eq!(
            line_texts(&lines),
            vec!["Docs (docs.rs)"],
            "the label, then where it goes in parentheses"
        );
    }

    /// A label that already names its destination adds nothing: `Docs.rs` has
    /// said all there is to say about where a link to docs.rs goes.
    #[test]
    fn a_label_that_names_its_domain_adds_no_hint() {
        let (lines, links) = render("[Docs.rs](https://docs.rs)");
        assert_eq!(line_texts(&lines), vec!["Docs.rs"], "no second hint");
        assert_eq!(link_labels(&links), vec!["Docs.rs"]);
    }

    /// The domain hint is a choice: a reader on a narrow, familiar list can
    /// switch it off and get the label alone.
    #[test]
    fn the_domain_hint_can_be_switched_off() {
        let (lines, _) = render_with(
            "[Docs](https://docs.rs)",
            LinkDisplay { domain_hint: false },
        );
        assert_eq!(line_texts(&lines), vec!["Docs"]);
    }

    /// An autolink is the address, shown once -- and shortened for the shelf
    /// without the address itself being rewritten.
    #[test]
    fn an_autolink_is_shown_exactly_once() {
        let (lines, links) = render("<https://example.com/a>");
        assert_eq!(line_texts(&lines), vec!["https://example.com/a"]);
        assert_eq!(
            links.first().map(|link| link.url.as_str()),
            Some("https://example.com/a"),
            "the address is kept whole for opening, only the label is short"
        );
    }

    /// A bare address is abbreviated for display, and the whole address is
    /// still what a click would open.
    #[test]
    fn a_long_address_is_abbreviated_on_screen_and_whole_in_memory() {
        let long = format!("https://example.org/{}", "a".repeat(200));
        let (lines, links) = render(&format!("<{long}>"));
        let shown = line_texts(&lines).join("\n");
        assert!(
            shown.len() < long.len(),
            "the line is shortened, got {shown}"
        );
        assert!(shown.contains('\u{2026}'), "and says so: {shown}");
        assert_eq!(links[0].url, long, "the address is untouched");
    }

    /// Rendering a link must not put a literal `[link:...]` on the screen, and
    /// the renderer must hand the links back so a key can act on them.
    #[test]
    fn no_link_marker_is_printed() {
        let (lines, links) = render("see [Docs](https://docs.rs) and https://example.com");
        assert!(!line_texts(&lines).join("\n").contains("link:"));
        assert_eq!(
            link_labels(&links),
            vec!["Docs", "https://example.com"],
            "both the labelled and the bare link are handed back"
        );
    }

    /// Renders and hands both the lines and the links back.
    fn render(markdown: &str) -> (Vec<Line<'static>>, Vec<crate::links::Link>) {
        render_with(markdown, LinkDisplay::default())
    }

    fn render_with(
        markdown: &str,
        display: LinkDisplay,
    ) -> (Vec<Line<'static>>, Vec<crate::links::Link>) {
        let theme = test_theme();
        let mut links = Vec::new();
        let lines = markdown_to_lines_with_links(markdown, &theme, &display, &mut links);
        (lines, links)
    }

    /// The label of each link, which is what a picker should show a reader.
    fn link_labels(links: &[crate::links::Link]) -> Vec<String> {
        links.iter().map(|link| link.label.clone()).collect()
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
    fn a_labeled_link_never_prints_a_link_marker() {
        let theme = test_theme();
        let lines = line_texts(&markdown_to_lines("[Docs](https://docs.rs)", &theme));
        let text = lines.join("\n");
        assert!(text.contains("Docs"), "{text}");
        assert!(
            !text.contains("[link:"),
            "the literal marker is gone, got: {text}"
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
    fn a_reply_preview_drops_the_markup_but_keeps_the_words() {
        // A reply quoting `**Juice**` must not print the asterisks back: the
        // original renders bold, and a quote that shows raw markers reads as a
        // rendering failure.
        assert_eq!(plain_first_line("**Juice**"), "Juice");
        assert_eq!(plain_first_line("*italique* et `code`"), "italique et code");
        assert_eq!(
            plain_first_line("[Docs](https://docs.rs)"),
            "Docs",
            "a link label is kept, its target is not part of the words"
        );
        assert_eq!(
            plain_first_line("première ligne\nseconde ligne"),
            "première ligne",
            "only the first source line is quoted"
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
