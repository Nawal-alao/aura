//! A soft band of light that sweeps across the loading skeleton and the welcome
//! banner.
//!
//! The loading rows used to pulse as a whole: every bar breathed between the same
//! two shades at the same instant, which at a glance reads as a blink rather than
//! as something happening. A shimmer is the same idea done the way a reader
//! already knows from a web frame: a highlight travels across the placeholder,
//! each row a beat behind the one above it, so the motion descends in a diagonal.
//!
//! The colour of a cell is a level in a precomputed ramp, so the draw pass never
//! blends a colour at 15 frames a second. Two things make the movement smooth
//! rather than steppy:
//!
//! - the band is broad (its soft edge spans most of the row), so the per-frame
//!   move is a fraction of the edge and a cell never jumps more than a level or
//!   three; and
//! - the geometry is a pure function of `(elapsed, row, column, width)`, so the
//!   same instant always draws the same frame, in a test and on screen alike.
//!
//! Everything here is colour-agnostic: it answers a *level* (0..[`LEVELS`]), and
//! the caller maps it through a [`Ramp`] built from the active theme.

use std::time::Duration;

use aura_theme::Rgb;
use ratatui::style::Color;

/// The number of colours in the precomputed ramp.
///
/// Twenty is enough for the band to read as a gradient on a dark theme without
/// collapsing to a handful of visible steps, and small enough to build once.
pub const LEVELS: usize = 20;

/// How long the band takes to cross the row, in seconds.
const SWEEP_SECONDS: f64 = 1.4;

/// The rest after a sweep before the next one starts.
///
/// Short: the movement should feel continuous rather than metered out, but a
/// pause is what keeps the restart from reading as a glitch on the wrap.
const PAUSE_SECONDS: f64 = 0.4;

/// A whole loop: the sweep and its pause.
const CYCLE_SECONDS: f64 = SWEEP_SECONDS + PAUSE_SECONDS;

/// How much later each row starts its sweep, so the motion descends diagonally.
///
/// A little under a third of the sweep: the eighth row is most of a cycle behind
/// the first, which puts the whole pane in one continuous diagonal rather than a
/// repeating stripe.
const ROW_DELAY_SECONDS: f64 = 0.3 * SWEEP_SECONDS;

/// Half the width of the lit band, as a fraction of the row.
///
/// Wide on purpose. A narrow band would have to move many columns between frames,
/// and a cell would jump from dark to lit in one frame -- the flicker this exists
/// to avoid. A broad soft edge keeps the per-frame step to a level or three.
const BAND_HALF_RATIO: f64 = 0.8;

/// A precomputed interpolation between two theme colours.
///
/// Built once per frame from the active theme (at most), never per cell.
#[derive(Debug, Clone)]
pub struct Ramp {
    table: [Rgb; LEVELS],
}

impl Ramp {
    /// Builds a ramp from `base` to `peak`.
    pub fn new(base: Rgb, peak: Rgb) -> Self {
        let mut table = [base; LEVELS];
        for (index, slot) in table.iter_mut().enumerate() {
            let t = index as f32 / (LEVELS - 1) as f32;
            *slot = base.mix(peak, t);
        }
        Self { table }
    }

    /// The colour at `level`, clamped to the ends.
    pub fn colour(&self, level: usize) -> Rgb {
        self.table[level.min(LEVELS - 1)]
    }

    /// The colour at `level` as a ratatui colour.
    pub fn color(&self, level: usize) -> Color {
        let colour = self.colour(level);
        Color::Rgb(colour.r, colour.g, colour.b)
    }
}

/// The lit level of every column in `row` at `elapsed`.
///
/// `None` while this row is between sweeps; the caller draws the resting colour
/// instead. A row with no lit band still returns a full-length vector of zeros,
/// so a caller can index it by column without a branch.
pub fn row_levels(elapsed: Duration, row: usize, width: usize) -> Vec<usize> {
    let mut levels = vec![0usize; width];
    let Some(progress) = row_progress(elapsed, row) else {
        return levels;
    };

    let half = width as f64 * BAND_HALF_RATIO;
    // The band starts fully off the left edge and ends fully off the right, so a
    // sweep never begins or ends with a chunk of the band appearing at an edge.
    let centre = progress * (width as f64 + 2.0 * half) - half;
    for (column, level) in levels.iter_mut().enumerate() {
        let distance = ((column as f64 + 0.5) - centre).abs();
        let intensity = (1.0 - distance / half).max(0.0);
        *level = (intensity * (LEVELS - 1) as f64).round() as usize;
    }
    levels
}

/// Where `row` is in its own sweep, or `None` while it rests between sweeps.
fn row_progress(elapsed: Duration, row: usize) -> Option<f64> {
    let shift = row as f64 * ROW_DELAY_SECONDS;
    let shifted = elapsed.as_secs_f64() - shift;
    // Euclidean remainder: a negative time still lands inside `[0, CYCLE)`.
    let within = shifted.rem_euclid(CYCLE_SECONDS);
    (within < SWEEP_SECONDS).then(|| within / SWEEP_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::{LEVELS, Ramp, row_levels};
    use aura_theme::Rgb;
    use std::time::Duration;

    const FRAME: Duration = Duration::from_millis(66);

    fn ramp() -> Ramp {
        Ramp::new(Rgb::new(0x1e, 0x1e, 0x2e), Rgb::new(0x58, 0x5b, 0x70))
    }

    #[test]
    fn a_cell_never_jumps_more_than_a_small_step_between_frames() {
        // Sampled at the run loop's own cadence, so this is the real step a
        // reader sees, not an idealised one. Three of twenty levels is the
        // largest a broad band can be made to move; anything more would flicker.
        for width in [20usize, 40, 80, 120, 200] {
            for row in 0..8 {
                let mut previous = row_levels(Duration::ZERO, row, width);
                for frame in 1..=400 {
                    let current = row_levels(FRAME * frame, row, width);
                    for (column, (before, after)) in
                        previous.iter().zip(current.iter()).enumerate()
                    {
                        let step = before.abs_diff(*after);
                        assert!(
                            step <= 3,
                            "row {row} column {column} (width {width}) jumped {step} levels: \
                             {before} -> {after}"
                        );
                    }
                    previous = current;
                }
            }
        }
    }

    #[test]
    fn the_effect_is_deterministic_for_a_given_time() {
        // Two calls with the same instant must agree exactly, or the frame would
        // depend on how many times it happened to be drawn.
        for row in 0..8 {
            let first = row_levels(Duration::from_millis(937), row, 80);
            let second = row_levels(Duration::from_millis(937), row, 80);
            assert_eq!(first, second, "row {row} drew two different frames");
        }
    }

    #[test]
    fn the_ramp_uses_its_whole_range() {
        // A ramp that only ever touched a few levels would read as banding on a
        // dark theme, which is the failure the twenty-level table exists for.
        let used: std::collections::BTreeSet<usize> = (0..800)
            .flat_map(|frame| row_levels(FRAME * frame, 0, 120))
            .collect();
        assert_eq!(used.len(), LEVELS, "the sweep skipped levels: {used:?}");
    }

    #[test]
    fn a_row_between_sweeps_rests_at_the_base() {
        // The pause is real: for part of the cycle a row shows no highlight at
        // all, so the diagonal is not a solid wall of light.
        let resting = (0..800)
            .map(|frame| row_levels(FRAME * frame, 0, 80))
            .any(|levels| levels.iter().all(|level| *level == 0));
        assert!(resting, "a row never rested between sweeps");
    }

    #[test]
    fn the_ramp_is_monotonic_from_base_to_peak() {
        let ramp = ramp();
        let base = ramp.colour(0);
        let peak = ramp.colour(LEVELS - 1);
        let mut previous = base;
        for level in 0..LEVELS {
            let colour = ramp.colour(level);
            assert!(
                colour.r >= previous.r && colour.g >= previous.g && colour.b >= previous.b,
                "level {level} went backwards"
            );
            previous = colour;
        }
        assert_eq!(peak, Rgb::new(0x58, 0x5b, 0x70));
    }
}
