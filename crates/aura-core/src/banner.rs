//! The Aura wordmark, shared so the TUI's welcome screen and the CLI's
//! "binary not installed" prompt never drift apart.

/// The Aura wordmark in block glyphs: nine lines, no trailing newline.
///
/// Printed where the terminal is known to render Unicode block characters —
/// the TUI's first-sync banner and the CLI's install prompt.
pub const WORDMARK: &str = "   ▄████████ ███    █▄     ▄████████    ▄████████
  ███    ███ ███    ███   ███    ███   ███    ███
  ███    ███ ███    ███   ███    ███   ███    ███
  ███    ███ ███    ███  ▄███▄▄▄▄██▀   ███    ███
▀███████████ ███    ███ ▀▀███▀▀▀▀▀   ▀███████████
  ███    ███ ███    ███ ▀███████████   ███    ███
  ███    ███ ███    ███   ███    ███   ███    ███
  ███    █▀  ████████▀    ███    ███   ███    █▀
                          ███    ███";
