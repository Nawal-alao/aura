//! The glyph an action in flight shows, and the clock it runs on.
//!
//! Pure functions of elapsed time, so nothing here needs a tick counter or a
//! frame budget: a row finds its own frame from when *it* started, two joins
//! that began a second apart do not share a beat, and a test can ask for the
//! frame at any instant without owning a clock.
//!
//! Braille at ten frames a second, because a terminal draws a spinner one cell
//! at a time and ten steps is where the eye stops seeing steps. A locale that
//! cannot draw braille falls back to a four-step `|/-\` at the same rate. When
//! animations are off nothing here is called at all and [`still`] answers.

use std::time::Duration;

/// The braille frames, in the order they are drawn. Ten of them, one per tenth
/// of a second, so one full turn takes a second.
const BRAILLE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The ascii fallback, for a locale that cannot draw braille.
const ASCII: [&str; 4] = ["|", "/", "-", "\\"];

/// How long each frame is held. The spinner is the only thing that redraws
/// without new data, so this is also the floor on how often an idle frame is
/// drawn while something is in flight.
const FRAME: Duration = Duration::from_millis(100);

/// The frame for an action that started `elapsed` ago.
pub fn frame(elapsed: Duration, unicode: bool) -> &'static str {
    // `as_millis` truncates, so a frame is held for its whole interval rather
    // than flashing between two on a boundary; `% len` wraps a long wait.
    let step = (elapsed.as_millis() / FRAME.as_millis()) as usize;
    if unicode {
        BRAILLE[step % BRAILLE.len()]
    } else {
        ASCII[step % ASCII.len()]
    }
}

/// The one glyph shown when animations are off: still, but not blank, so the
/// row still says "something is happening here".
pub fn still(unicode: bool) -> &'static str {
    if unicode { "…" } else { "*" }
}

#[cfg(test)]
mod tests {
    use super::{ASCII, BRAILLE, FRAME, frame, still};
    use std::time::Duration;

    /// The frames advance once per interval and wrap, on both alphabets.
    #[test]
    fn the_frame_advances_with_time_and_wraps() {
        assert_eq!(frame(Duration::ZERO, true), BRAILLE[0]);
        assert_eq!(frame(FRAME, true), BRAILLE[1]);
        assert_eq!(frame(FRAME * 9, true), BRAILLE[9]);
        assert_eq!(frame(FRAME * 10, true), BRAILLE[0], "wraps");

        assert_eq!(frame(Duration::ZERO, false), ASCII[0]);
        assert_eq!(
            frame(FRAME * 5, false),
            ASCII[1],
            "four ascii frames, not ten"
        );
    }

    /// A frame is held for its whole interval, so a redraw landing a millisecond
    /// early does not show the next one.
    #[test]
    fn a_frame_is_held_for_its_whole_interval() {
        let just_short = FRAME - Duration::from_millis(1);
        assert_eq!(frame(just_short, true), BRAILLE[0]);
    }

    /// The still glyph is never empty, on either alphabet.
    #[test]
    fn the_still_glyph_is_visible() {
        assert!(!still(true).is_empty());
        assert!(!still(false).is_empty());
    }
}
