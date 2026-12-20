//! Fast wrapped-row counting from a precomputed per-line "facet" profile.
//!
//! A [`Facet`] is a run of identical wrap pieces compressed into one entry: a
//! run of `count` printable columns that each occupy `width` terminal columns,
//! or [`TAB_FACET`] for `count` consecutive tabs. The profile stores a line as
//! its ordered facets, so a width change counts the line by walking its facets
//! (a division per run, a stop advance per tab) instead of re-segmenting every
//! grapheme. Runs and tabs cover every cheap and mildly complex line: styled
//! and plain ASCII, wide text, control bytes, visible escapes and tabs.
//!
//! The count here mirrors [`WrappedLine`](super::wrap::WrappedLine) exactly, so
//! it can never disagree with the rows the builder materializes for the same
//! line, width and prefix.

use super::wrap::TAB_WIDTH;

/// A run of wrap pieces that share a terminal width.
///
/// `width` is the columns one piece occupies. It is [`TAB_FACET`] for a run of
/// tabs, whose width depends on the column they start at and so is recomputed
/// per placement. `count` carries the piece count in its low 31 bits and a
/// zero-tail marker in its high bit. A marked run has a zero-width piece after
/// each piece, which closes a row when that piece is wider than the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Facet {
    pub(crate) width: u32,
    pub(crate) count: u32,
}

/// The `width` sentinel marking a facet whose pieces are tabs.
pub(crate) const TAB_FACET: u32 = u32::MAX;

pub(crate) const MAX_FACET_PIECES: u32 = (1 << 31) - 1;

const ZERO_TAIL_BIT: u32 = 1 << 31;

impl Facet {
    #[inline]
    pub(crate) fn new(width: u32, count: u32, zero_tail: bool) -> Self {
        debug_assert!(count <= MAX_FACET_PIECES);
        Self {
            width,
            count: count | if zero_tail { ZERO_TAIL_BIT } else { 0 },
        }
    }

    #[inline]
    pub(crate) fn piece_count(self) -> u32 {
        self.count & MAX_FACET_PIECES
    }

    #[inline]
    pub(crate) fn has_zero_tail(self) -> bool {
        self.count & ZERO_TAIL_BIT != 0
    }

    #[inline]
    pub(crate) fn with_zero_tail(mut self) -> Self {
        self.count |= ZERO_TAIL_BIT;
        self
    }

    #[inline]
    pub(crate) fn with_piece_count(mut self, count: u32) -> Self {
        debug_assert!(count <= MAX_FACET_PIECES);
        self.count = (count & MAX_FACET_PIECES) | (self.count & ZERO_TAIL_BIT);
        self
    }
}

/// The wrapped row count of a line described by `facets`, computed with one
/// division per fixed-width run and one tab stop advance per tab instead of a
/// per-grapheme scan, for the given `width` and prefix `start_col`.
///
/// The result equals
/// [`wrap_line_ansi_count`](super::wrap::wrap_line_ansi_count) for the same
/// line and therefore the rows [`wrap_line_ansi`](super::wrap::wrap_line_ansi)
/// would build. A zero-width piece is recorded only where it can force a wrap.
/// After an over-wide piece it is folded into that run as a zero-tail marker, so
/// a styled wide run stays one facet.
pub(crate) fn faceted_rows(facets: &[Facet], width: usize, start_col: usize) -> usize {
    let width = width.max(1);
    let mut rows = 0;
    let mut used = 0;
    let mut started = false;
    for &facet in facets {
        if facet.width == TAB_FACET {
            for _ in 0..facet.piece_count() {
                place_tab(&mut rows, &mut used, &mut started, width, start_col);
            }
        } else {
            place_run(&mut rows, &mut used, &mut started, width, facet);
        }
    }
    rows + usize::from(started)
}

/// Lay down `facet.piece_count()` pieces of `facet.width` columns into the open row,
/// wrapping by division, exactly as the wrapper places the same pieces one at
/// a time.
///
/// The first pieces fill the open row (or a fresh one when they overflow it).
/// The rest wrap one division per full row and the trailing partial row is
/// left open for the next facet to top up. A piece wider than the whole row
/// cannot be split, so each such piece gets its own row (the current open row
/// counts for the first one when it is already started). A zero-tailed run also
/// closes the row after each over-wide piece.
#[inline]
fn place_run(rows: &mut usize, used: &mut usize, started: &mut bool, width: usize, facet: Facet) {
    let count = facet.piece_count();
    if count == 0 {
        return;
    }
    if facet.width == 0 {
        debug_assert_eq!(count, 1, "zero-width facets are never merged");
        if *started && *used > width {
            *rows += 1;
            *used = 0;
        }
        *started = true;
        return;
    }
    let w = facet.width as usize;
    let count = count as usize;
    if w > width {
        if facet.has_zero_tail() {
            let closes = count.saturating_mul(2);
            *rows += if *started {
                closes
            } else {
                closes.saturating_sub(1)
            };
            *used = 0;
            *started = true;
            return;
        }
        *rows += if *started {
            count
        } else {
            count.saturating_sub(1)
        };
        *used = w;
        *started = true;
        return;
    }
    if *started && *used + w > width {
        *rows += 1;
        *used = 0;
        *started = false;
    }
    let room = if *started { width - *used } else { width };
    let fit_now = (room / w).min(count);
    *used += fit_now * w;
    *started = true;
    let remaining = count - fit_now;
    if remaining == 0 {
        return;
    }
    // The open row is full. Wrap the rest with one division per full row and
    // leave the last partial row open for the next facet.
    *rows += 1;
    let per_row = width / w;
    let needed = remaining.div_ceil(per_row);
    *rows += needed - 1;
    let tail = if remaining % per_row == 0 {
        per_row
    } else {
        remaining % per_row
    };
    *used = tail * w;
    *started = true;
}

/// Advance the open row over one tab. It matches the wrapper. A tab overflowing
/// an open row closes it and re-measures its stop from the fresh row's first
/// column. A tab whose stop is past the whole width fills the row instead of
/// overrunning it.
#[inline]
fn place_tab(
    rows: &mut usize,
    used: &mut usize,
    started: &mut bool,
    width: usize,
    start_col: usize,
) {
    let tw = TAB_WIDTH - (start_col + *used) % TAB_WIDTH;
    if *started && *used + tw > width {
        *rows += 1;
        let fresh = TAB_WIDTH - start_col % TAB_WIDTH;
        *used = if fresh > width { width } else { fresh };
        *started = true;
    } else if tw > width {
        *used = width;
        *started = true;
    } else {
        *used += tw;
        *started = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn over_wide_zero_count_facet_is_inert() {
        let facet = Facet {
            width: u32::MAX,
            count: 0,
        };
        let mut rows = 0;
        let mut used = 0;
        let mut started = false;
        place_run(&mut rows, &mut used, &mut started, 8, facet);
        assert_eq!((rows, used, started), (0, 0, false));
        assert_eq!(faceted_rows(&[facet], 8, 0), 0);
    }
}
