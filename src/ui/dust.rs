//! The disintegration a deleted row leaves behind: its glyphs crumble from the
//! right edge inwards and blow away to the right as dust.
//!
//! **Pure and clockless.** A frame is a function of the row, a seed and a frame
//! number, so every frame is assertable and two draws of the same frame agree.
//! What advances the number is [`crate::app::App::advance_animation`], and what
//! paces *that* is the event loop.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// How many frames a row takes to vanish. With `main`'s frame interval this is
/// a little under a second.
pub const FRAMES: u8 = 26;

/// When the erosion front reaches the last (leftmost) cell, as a fraction of
/// the animation. With [`JITTER`] and [`CRUMBLE`] it adds up to exactly `1.0`,
/// which is what guarantees nothing is left on the final frame.
const SWEEP: f32 = 0.45;
/// How ragged the front is.
const JITTER: f32 = 0.2;
/// How long one glyph takes to go from intact to nothing.
const CRUMBLE: f32 = 0.35;

/// Furthest a particle drifts, in cells.
const MAX_DRIFT: f32 = 14.0;

/// What a glyph turns into as it crumbles. All one cell wide.
const DUST: [char; 6] = ['▓', '▒', '░', '∙', '·', '.'];

/// From this stage on a particle has lost its row's colour.
const FADED_FROM: usize = 2;

/// One frame of `row` falling apart, clipped to `width` cells.
///
/// Frame `0` is the row as it was; [`FRAMES`] and beyond is blank.
pub fn dust_line(row: &Line<'_>, seed: u64, frame: u8, width: usize) -> Line<'static> {
    let progress = f32::from(frame) / f32::from(FRAMES);
    let mut cells: Vec<Option<(char, Style)>> = vec![None; width];
    let mut intact: Vec<(usize, char, Style)> = Vec::new();

    let mut x = 0;
    for span in &row.spans {
        let style = row.style.patch(span.style);
        for c in span.content.chars() {
            // A zero-width mark has no cell of its own to crumble in.
            let glyph_width = c.width().unwrap_or(0);
            if glyph_width == 0 {
                continue;
            }
            // `>` rather than clipping: half a double-width glyph is not drawable.
            if x + glyph_width > width {
                break;
            }
            if c != ' ' {
                let noise = noise(seed, x);
                let from_right = 1.0 - x as f32 / width as f32;
                let starts = from_right * SWEEP + unit(noise) * JITTER;
                let age = (progress - starts) / CRUMBLE;
                if age <= 0.0 {
                    intact.push((x, c, style));
                } else if age < 1.0 {
                    let stage = ((age * DUST.len() as f32) as usize).min(DUST.len() - 1);
                    // Squared, so a particle lets go slowly and then is gone.
                    let drift = age * age * MAX_DRIFT * (0.3 + 0.7 * unit(noise >> 32));
                    if let Some(cell) = cells.get_mut(x + drift as usize) {
                        let style = if stage >= FADED_FROM {
                            Style::default().fg(Color::DarkGray)
                        } else {
                            style
                        };
                        *cell = Some((DUST[stage], style));
                    }
                }
            }
            x += glyph_width;
        }
    }

    // Laid over the dust: a particle never hides text that is still standing,
    // and a double-width glyph has to own both of its cells.
    let mut covered = vec![false; width];
    for (at, c, style) in intact {
        cells[at] = Some((c, style));
        if c.width() == Some(2) {
            covered[at + 1] = true;
        }
    }

    let spans: Vec<Span<'static>> = cells
        .into_iter()
        .zip(covered)
        .filter(|(_, covered)| !covered)
        .map(|(cell, _)| match cell {
            Some((c, style)) => Span::styled(c.to_string(), style),
            None => Span::raw(" "),
        })
        .collect();
    Line::from(spans)
}

/// A seed for a task id (FNV-1a), so each row falls apart its own way and does
/// so identically on every redraw.
pub fn seed(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Per-cell noise (splitmix64). A PRNG dependency would buy nothing here.
fn noise(seed: u64, x: usize) -> u64 {
    let mut z = seed.wrapping_add((x as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The low bits of `noise` as a fraction in `0.0..1.0`.
fn unit(noise: u64) -> f32 {
    (noise & 0xffff) as f32 / 65_536.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::display_width;

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn it_starts_as_the_row_and_ends_as_nothing() {
        let row = Line::from("Some.Release.2024  finished  41.2 GiB");
        let width = 60;
        assert_eq!(
            text(&dust_line(&row, 7, 0, width)).trim_end(),
            "Some.Release.2024  finished  41.2 GiB"
        );
        for seed in 0..200 {
            assert_eq!(text(&dust_line(&row, seed, FRAMES, width)).trim(), "");
        }
    }

    #[test]
    fn every_frame_is_exactly_the_requested_width() {
        // Double-width glyphs are where a cell goes missing or gets counted
        // twice, and a clipped width is where one straddles the edge.
        let row = Line::from("映画.コレクション 🎬 Some.Release  seeding");
        for width in 0..50 {
            for frame in 0..=FRAMES {
                let line = dust_line(&row, 42, frame, width);
                assert_eq!(display_width(&text(&line)), width, "frame {frame}");
            }
        }
    }

    #[test]
    fn it_crumbles_from_the_right() {
        let row = Line::from("x".repeat(100));
        let middle = text(&dust_line(&row, 3, FRAMES / 2, 100));
        let standing = |half: &str| half.chars().filter(|c| *c == 'x').count();
        let cells: Vec<char> = middle.chars().collect();
        let left: String = cells[..50].iter().collect();
        let right: String = cells[50..].iter().collect();
        assert!(standing(&left) > standing(&right), "{middle}");
    }

    #[test]
    fn different_tasks_crumble_differently() {
        let row = Line::from("x".repeat(80));
        assert_ne!(
            text(&dust_line(&row, seed("dbid_1"), FRAMES / 2, 80)),
            text(&dust_line(&row, seed("dbid_2"), FRAMES / 2, 80))
        );
    }
}
