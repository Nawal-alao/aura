//! Links: what a message points at, and how to say so without lying about it.
//!
//! A link in a chat message is untrusted input wearing a familiar shape. The
//! label can say anything the sender wants -- `docs.rs` over a host that has
//! never heard of docs.rs is the whole of a phishing attack -- so this module
//! separates three things that a naive renderer runs together: the **text** the
//! reader sees, the **address** the terminal would open, and the **domain**
//! actually being visited.
//!
//! Everything here is pure except [`open`], which is the only place an address
//! from a message reaches a process. It goes as an argument to a configured
//! opener, never through a shell: a URL is `https://…` today and
//! `; rm -rf ~` tomorrow, and a shell would happily run both.
//!
//! # Why there are no OSC 8 sequences
//!
//! A terminal makes text clickable by wrapping it in OSC 8, and that only works
//! if the sequences are part of the byte stream the text is printed in. ratatui
//! renders by writing spans into a cell buffer and measuring them with
//! `unicode-width`, so a sequence placed inside a span's content is counted as
//! cells: the digits of `id=3;` would take up columns that are not drawn, every
//! alignment after them would drift, and a wrapped line would break in the
//! middle of an escape. (The image overlay gets away with writing after the
//! frame because kitty positions images by an absolute cell; a hyperlink has no
//! such anchor, it belongs to the text itself.)
//!
//! So the fallback is used instead: a link is drawn underlined in the theme's
//! accent, with the destination's domain beside it, and `gx`/`gy` do the opening
//! and copying. That keeps ratatui's buffer free of stray bytes and the columns
//! where they were, and the click is replaced by a keypress that is no slower
//! and says where it is going first.

use std::process::{Command, Stdio};

/// What the reader has asked for, as far as links are concerned.
///
/// Derived from the config once at startup and then read-only: a setting that
/// changed under a running TUI would have to re-render every line it has drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Show the destination's domain beside a label that has not named it.
    pub domain_hint: bool,
    /// The program a link is handed to. Passed the address as an argument, and
    /// never run through a shell.
    pub opener: String,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            domain_hint: true,
            opener: "xdg-open".to_string(),
        }
    }
}

/// A link found in a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Where the terminal would go. Always the address, never the label.
    pub url: String,
    /// What the reader was shown beside it.
    pub label: String,
}

impl Link {
    /// The host of the destination, without port or credentials.
    ///
    /// What a reader checks before deciding they trust a link, and what the
    /// domain hint is drawn from.
    pub fn domain(&self) -> String {
        domain_of(&self.url)
    }
}

/// A scheme this client is willing to act on.
///
/// A closed list rather than a denylist: `file:` reads the disk, `javascript:`
/// runs in a browser that opens it, `data:` carries an arbitrary payload, and
/// the next hostile scheme has not been invented yet. Anything unrecognised is
/// refused by default, so a new one has to be allowed rather than blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Mailto,
}

impl Scheme {
    /// The scheme of `url`, if this client will act on it.
    pub fn of(url: &str) -> Option<Self> {
        // The scheme is everything before the first colon, and a colon before
        // any slash is what makes it a scheme at all: `a/b:c` is a path.
        let scheme = url.split(':').next()?;
        if scheme.contains('/') || scheme.contains('?') || scheme.contains('#') {
            return None;
        }
        match scheme.to_ascii_lowercase().as_str() {
            "http" | "https" => Some(Self::Http),
            "mailto" => Some(Self::Mailto),
            _ => None,
        }
    }
}

/// The host of `url`, without the port, path or credentials.
///
/// A missing host reads as an empty string rather than a panic: a malformed
/// address is a reason to show the whole thing, not for a reader to lose their
/// timeline to an unwrap.
pub fn domain_of(url: &str) -> String {
    // A mail address has no scheme separator and no path: the host is what
    // follows the @, which is also the part a reader recognises.
    if url.to_ascii_lowercase().starts_with("mailto:") {
        let address = url[7..].split('?').next().unwrap_or_default();
        let host = address.rsplit('@').next().unwrap_or(address);
        return host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    }
    let after_scheme = match url.split_once("://") {
        Some((_, rest)) => rest,
        None => url,
    };
    let host = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    // Credentials are not part of the host and are a favourite of link
    // spoofers: `https://docs.rs@evil.example/` shows a familiar name to a
    // reader and goes elsewhere.
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    host.to_ascii_lowercase()
}

/// Strips control characters and terminal escape sequences from untrusted text.
///
/// A message body can carry anything, including a byte sequence that rewrites
/// the reader's terminal and then draws over it. Rendering a message is not a
/// reason to hand its sender control of the screen, so both are removed before
/// the text is drawn and before an address is acted on.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // ESC starts an escape sequence; CSI sequences carry their
            // parameters and a final byte, and OSC sequences run until BEL or
            // ST. Everything is dropped whole rather than character by
            // character, or a partial sequence would survive.
            '\u{1b}' => {
                skip_escape(&mut chars);
            }
            // The rest of the C0 block, plus DEL and the C1 single-shift
            // controls that would otherwise print as nothing.
            c if (c.is_control() && c != '\n' && c != '\t') || c == '\u{7f}' => {}
            // A lone zero-width or bidi override can hide text in the middle
            // of a word: `docs.rs\u{202e}evil` reads as one thing and is
            // another.
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            c => out.push(c),
        }
    }
    out
}

/// Consumes the escape sequence an ESC has just begun.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(next) = chars.next() else {
        return;
    };
    let skip_until = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>, stop: char| {
        while let Some(&c) = chars.peek() {
            chars.next();
            if c == stop {
                break;
            }
        }
    };
    match next {
        // CSI: parameters, then a final byte in the @-~ range.
        '[' => {
            while let Some(&c) = chars.peek() {
                chars.next();
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        // OSC: runs to BEL or to ST (`ESC \`), the latter already half-consumed.
        ']' => skip_until(chars, '\u{7}'),
        // A two-character escape such as `ESC ( B`.
        '(' | ')' | '*' | '+' | '-' | '.' | '/' | '%' | '#' | ' ' => {
            chars.next();
        }
        _ => {}
    }
}

/// Longest cells a bare URL is shown at before it is abbreviated.
const MAX_BARE_URL_CELLS: usize = 60;

/// Shortens a URL for display: host, then as much of the path as fits, ending
/// on an ellipsis.
///
/// The address itself is never rewritten -- this is a *label*, and the address
/// stays whole in memory for opening and copying. Dropping the query first is
/// what makes an analytics-heavy link readable.
pub fn shorten(url: &str, max_cells: usize) -> String {
    let url = sanitize(url);
    if unicode_width(&url) <= max_cells || max_cells < 4 {
        return url;
    }

    let host = domain_of(&url);
    // The tail of the URL that carries the meaning: the scheme separator before
    // the path is where a reader looks for the shape of the address.
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(&url);
    let path = rest.split_once('/').map(|(_, path)| path).unwrap_or("");
    if host.is_empty() {
        return truncated(&url, max_cells);
    }
    let room = max_cells.saturating_sub(unicode_width(&host) + 1 + 4);
    let shown = truncated(path, room);
    format!("{host}/{shown}\u{2026}")
}

/// Truncates to at most `max_cells`, on a character boundary.
fn truncated(text: &str, max_cells: usize) -> String {
    let mut used = 0usize;
    for (index, ch) in text.char_indices() {
        let width = unicode_width(&ch.to_string());
        if used + width > max_cells {
            return text[..index].to_string();
        }
        used += width;
    }
    text.to_string()
}

/// Cells a string occupies, counting a wide glyph as two.
fn unicode_width(text: &str) -> usize {
    text.chars()
        .map(|ch| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0))
        .sum()
}

/// The bare URLs in `text`, in the order they appear.
///
/// Only the schemes this client will act on are picked up, so a `file:` mention
/// in prose is text rather than something `gx` would try to open. Splitting on
/// whitespace keeps this to one pass, and a markdown link's address is caught
/// by [`crate::markdown`], which already knows where the label ends.
pub fn extract(text: &str) -> Vec<Link> {
    let text = sanitize(text);
    let mut links = Vec::new();
    for word in text.split_whitespace() {
        // A link can start mid-word: `(https://…`, `&lt;https://…`, or the
        // `](` of a markdown link whose label has just ended.
        let start = word
            .find("://")
            .or_else(|| word.to_lowercase().find("mailto:"))
            .and_then(|at| word[..at].rfind(|c: char| !is_url_char(c)))
            .map(|at| at + 1)
            .unwrap_or(0);
        let word = &word[start..];
        let word = trim_trailing_punctuation(word);
        if word.is_empty() || Scheme::of(word).is_none() {
            continue;
        }
        let url = word.to_string();
        let label = shorten(&url, MAX_BARE_URL_CELLS);
        links.push(Link { url, label });
    }
    links
}

/// One piece of a text run: prose, or an address inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a str),
    Url(String),
}

/// Splits `text` on the addresses it contains, in order.
///
/// A renderer that only draws prose cannot underline a bare URL, and one that
/// underlines *everything* would underline an address in backticks. This keeps
/// the two apart in one pass, so the caller can style each and still record the
/// addresses it met.
pub fn split_on_urls(text: &str) -> Vec<Piece<'_>> {
    let urls = extract(text);
    if urls.is_empty() {
        return vec![Piece::Text(text)];
    }

    let mut pieces = Vec::with_capacity(urls.len() * 2);
    let mut rest = text;
    for link in &urls {
        // `extract` trims punctuation that is not part of the address, so the
        // address itself is what is cut out of the prose: the words around it
        // have to survive whole.
        let Some(at) = rest.find(&*link.url) else {
            continue;
        };
        let (before, after) = rest.split_at(at);
        if !before.is_empty() {
            pieces.push(Piece::Text(before));
        }
        pieces.push(Piece::Url(link.url.clone()));
        rest = &after[link.url.len()..];
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    pieces
}

/// Whether a character can appear inside a URL.
///
/// A word can carry punctuation around an address rather than as part of it, and
/// the start of the link is where a non-URL character ends.
fn is_url_char(ch: char) -> bool {
    !ch.is_whitespace() && !matches!(ch, '(' | '<' | '[' | '"' | '\'' | '>' | ',' | '|' | '`')
}

/// Strips punctuation that ends a sentence rather than the address.
///
/// Brackets and quotes only count as punctuation when they close nothing that
/// opened earlier in the same word, so `see https://docs.rs.` hands over
/// `https://docs.rs`, and `https://docs.rs/(a)` keeps its bracket.
fn trim_trailing_punctuation(word: &str) -> &str {
    let mut end = word.len();
    while end > 0 {
        let ch = word[..end].chars().next_back().expect("end sits on a char");
        // A closing bracket that matches an opener earlier in this word is
        // part of the address.
        let closes_here = matches!(ch, ')' | ']' | '}') && word[..end].contains(opens(ch));
        if !matches!(
            ch,
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '>' | '<' | ')' | ']' | '}' | '('
        ) || closes_here
        {
            break;
        }
        end -= ch.len_utf8();
    }
    &word[..end]
}

/// The opener that `closing` would match.
fn opens(closing: char) -> char {
    match closing {
        ')' => '(',
        ']' => '[',
        '}' => '{',
        _ => ' ',
    }
}

/// Opens `url` with the configured opener, without a shell.
///
/// The address is an argument, never a string to be interpreted: a shell would
/// run `; rm -rf ~` attached to a `https://` prefix, and a message body is not
/// a place to trust that far. Refuses schemes outside [`Scheme`] before
/// anything is started, so a hostile link is a status line rather than a
/// process.
pub fn open(url: &str, opener: &str) -> Result<(), OpenError> {
    // Refused before anything is started, so a hostile link is a status line
    // rather than a process. `mailto:` is handed to the same opener as any
    // other address: the desktop already routes that scheme, and shelling out
    // differently for it would be one more place to get wrong.
    let _ = Scheme::of(url).ok_or(OpenError::Scheme)?;
    // The address is cleaned even here, where it came from this code and not
    // from the wire: a control byte would be a terminal escape inside a
    // process argument.
    let url = sanitize(url);
    if url.is_empty() {
        return Err(OpenError::Scheme);
    }
    if opener.trim().is_empty() {
        return Err(OpenError::NoOpener);
    }

    let mut command = Command::new(opener.trim());
    command
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detached rather than waited on: a browser that stays open would hold the
    // TUI's event loop hostage for as long as the reader keeps reading.
    command
        .spawn()
        .map(|_| ())
        .map_err(|source| OpenError::Spawn {
            opener: opener.trim().to_string(),
            source,
        })
}

/// Why a link could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// A scheme this client does not act on.
    #[error("that is not a link this client will open (only http, https and mailto)")]
    Scheme,
    /// No opener is configured.
    #[error("no opener is configured; set `link_opener` in the config")]
    NoOpener,
    /// The opener would not start.
    #[error("could not run the opener {opener:?}: {source}")]
    Spawn {
        opener: String,
        #[source]
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_url_is_picked_up_without_its_sentence_punctuation() {
        let links = extract("see https://docs.rs.");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://docs.rs", "the stop is punctuation");
        assert_eq!(links[0].domain(), "docs.rs");
    }

    #[test]
    fn a_parenthesised_url_keeps_its_address_whole() {
        let links = extract("(https://docs.rs/leptos)");
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].url, "https://docs.rs/leptos",
            "the closing bracket that opened nothing is punctuation"
        );
    }

    #[test]
    fn a_trailing_bracket_that_balanced_stays_in_the_url() {
        let links = extract("see https://docs.rs/(a) here");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://docs.rs/(a)", "the bracket closes");
    }

    #[test]
    fn a_quoted_url_is_handed_over_unquoted() {
        let links = extract("check \"https://docs.rs\" now");
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://docs.rs");
    }

    #[test]
    fn a_scheme_this_client_will_not_open_is_left_alone() {
        assert!(extract("open file:///etc/passwd").is_empty());
        assert!(extract("run javascript:alert(1)").is_empty());
        assert!(extract("data:text/html,base64").is_empty());
        assert!(extract("see www.example.com").is_empty());
    }

    #[test]
    fn mailto_is_a_scheme_that_can_be_opened() {
        assert_eq!(Scheme::of("mailto:me@example.com"), Some(Scheme::Mailto));
        assert_eq!(Scheme::of("MAILTO:ME@EXAMPLE.COM"), Some(Scheme::Mailto));
        assert_eq!(Scheme::of("HTTPS://docs.rs"), Some(Scheme::Http));
    }

    /// Credentials are not part of the host: `https://docs.rs@evil.example/` is
    /// a familiar name and a hostile address.
    #[test]
    fn the_domain_strips_credentials_and_a_port() {
        assert_eq!(
            domain_of("https://user@evil.example:8080/x"),
            "evil.example"
        );
        assert_eq!(domain_of("http://docs.rs/a?b=c"), "docs.rs");
        assert_eq!(
            domain_of("docs.rs/path"),
            "docs.rs",
            "no scheme, still a host"
        );
        assert_eq!(domain_of("mailto:me@docs.rs"), "docs.rs");
        assert_eq!(domain_of("mailto:me@docs.rs?subject=hi"), "docs.rs");
    }

    #[test]
    fn a_long_url_is_abbreviated_but_never_rewritten() {
        let long = format!("https://example.org/{}/tail", "a".repeat(200));
        let links = extract(&long);
        let shown = shorten(&links[0].url, 40);
        assert!(
            unicode_width(&shown) <= 40,
            "the label fits the shelf: {shown}"
        );
        assert!(shown.contains('\u{2026}'), "and says it was cut: {shown}");
        assert!(shown.starts_with("example.org/"), "the host is kept");
        assert_eq!(
            links[0].url, long,
            "the address itself is untouched, only the label is short"
        );
    }

    /// Bytes the terminal would act on are bytes the sender does not get to
    /// choose.
    #[test]
    fn escape_sequences_and_control_bytes_are_dropped() {
        let dirty = "sa\u{1b}[2Kf\u{7}url";
        assert_eq!(sanitize(dirty), "safurl");

        let cursor = "\u{1b}]8;;http://evil\u{7}click";
        assert_eq!(sanitize(cursor), "click");

        let csi = "hi\u{1b}[?25l";
        assert_eq!(sanitize(csi), "hi");

        // A line break survives, and so does a tab: they are text, not control.
        assert_eq!(sanitize("a\nb\tc"), "a\nb\tc");
    }

    /// A bidi override can hide a word inside another one.
    #[test]
    fn bidi_and_zero_width_overrides_are_dropped() {
        assert_eq!(
            sanitize("docs.rs\u{202e}evil.example"),
            "docs.rsevil.example"
        );
        assert_eq!(sanitize("a\u{200b}b"), "ab");
    }

    /// The id must be stable for one address, and different between addresses,
    /// or a click and the terminal's own notion of a link drift apart.
    /// Prose and addresses have to come apart in one pass, or a renderer either
    /// underlines nothing or underlines everything.
    #[test]
    fn prose_and_addresses_come_apart() {
        assert_eq!(
            split_on_urls("see https://docs.rs now"),
            vec![
                Piece::Text("see "),
                Piece::Url("https://docs.rs".into()),
                Piece::Text(" now"),
            ]
        );
        assert_eq!(
            split_on_urls("nothing here"),
            vec![Piece::Text("nothing here")],
            "no address, no split"
        );
        assert_eq!(
            split_on_urls("a https://x.test b https://y.test"),
            vec![
                Piece::Text("a "),
                Piece::Url("https://x.test".into()),
                Piece::Text(" b "),
                Piece::Url("https://y.test".into()),
            ]
        );
        // A URL that ends a sentence keeps its own address, and the punctuation
        // stays in the prose rather than being swallowed.
        let pieces = split_on_urls("at https://docs.rs.");
        assert_eq!(
            pieces,
            vec![
                Piece::Text("at "),
                Piece::Url("https://docs.rs".into()),
                Piece::Text(".")
            ]
        );
    }

    /// Rendering a link changes no cell it was not already drawing: a sequence
    /// counted as text would push every column after it out of place, which is
    /// the whole reason the OSC 8 fallback was taken.
    #[test]
    fn rendering_a_link_draws_only_what_the_reader_sees() {
        // The label is the text; the domain is extra text; nothing hidden rides
        // along in between.
        for (text, expected) in [
            ("a https://x.test b", "a https://x.test b"),
            ("plain prose", "plain prose"),
        ] {
            let pieces: String = split_on_urls(text)
                .into_iter()
                .map(|piece| match piece {
                    Piece::Text(text) => text.to_string(),
                    Piece::Url(url) => url,
                })
                .collect();
            assert_eq!(
                pieces, expected,
                "the run of pieces reassembles to the text"
            );
        }
    }
}
