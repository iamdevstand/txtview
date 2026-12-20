//! Line wrapping that keeps ANSI styling intact while neutralizing control
//! bytes and non-SGR escape sequences.

use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;

use super::ansi::{
    Esc, caret_notation, display_width, escape_display, escape_display_width, parse_escape,
};
use super::facet::{Facet, MAX_FACET_PIECES, TAB_FACET};
use super::sgr::SgrState;

/// Columns between tab stops.
pub(crate) const TAB_WIDTH: usize = 8;

// Test-only count of `measure_piece` calls, so a test can prove a run of
// printable ASCII is consumed in bulk instead of one measured piece per byte,
// and of the bytes the bulk run scan walks, so a test can prove the scan stays
// linear in the line length across wraps. Every test runs on its own thread,
// so the thread-local counters are exact.
#[cfg(test)]
thread_local! {
    static MEASURED_PIECES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BULK_SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_measured_pieces() {
    MEASURED_PIECES.with(|c| c.set(0));
}

#[cfg(test)]
fn measured_pieces() -> usize {
    MEASURED_PIECES.with(|c| c.get())
}

#[cfg(test)]
fn reset_bulk_scanned() {
    BULK_SCANNED.with(|c| c.set(0));
}

#[cfg(test)]
fn bulk_scanned() -> usize {
    BULK_SCANNED.with(|c| c.get())
}

/// The terminal columns a grapheme cluster starting at column `col` occupies,
/// measured the way the wrapper lays rows out: a tab advances to its next
/// 8-column stop, a control character takes its caret notation width, and
/// anything else keeps its [`cluster_visual_width`]. Both the wrapper and
/// [`write_visible_row`](super::write_visible_row) measure rows through this
/// one function.
pub(super) fn cluster_width_at(cluster: &str, col: usize) -> usize {
    let c = cluster.chars().next().unwrap_or('\u{fffd}');
    match c {
        '\t' => TAB_WIDTH - col % TAB_WIDTH,
        c if c.is_control() => 2,
        _ => cluster_visual_width(cluster),
    }
}

/// Measure the next wrapped piece of `line` starting at byte `i`, which is
/// the first piece at terminal column `col` of its (possibly fresh) row.
///
/// Returns the text to place (SGR and OSC8 sequences raw, every other escape
/// and control char as visible caret notation), the terminal columns it
/// occupies, whether it is a tab, the byte offset of the next piece and the
/// SGR sequence itself when the piece is one, so callers that track
/// replayable style can fold it into their live state.
///
/// When `materialize` is false, only SGR and OSC8 sequences are returned raw
/// (both zero-width, so a counting scan never consumes them for output). The
/// visible caret-notation and escape-display text is not built. The counting
/// scan only needs each piece's width and boundary, so skipping those
/// allocations is free of behavior: the width is always computed the same way,
/// so the two modes can never disagree about a wrap.
fn measure_piece<'a>(
    line: &'a str,
    bytes: &'a [u8],
    i: usize,
    col: usize,
    materialize: bool,
) -> (Cow<'a, str>, usize, bool, usize, Option<&'a str>) {
    #[cfg(test)]
    MEASURED_PIECES.with(|c| c.set(c.get() + 1));
    if bytes[i] == 0x1b {
        let (end, kind) = parse_escape(bytes, i);
        let seq = &line[i..end];
        match kind {
            Esc::Sgr => (Cow::Borrowed(seq), 0, false, end, Some(seq)),
            Esc::Osc8 => {
                // OSC8 hyperlinks pass through raw so they render as real
                // links, emitted as one atomic unit (opener, payload and
                // terminator together) so a wrap can never split them. OSC
                // bytes take zero terminal columns, so no width
                (Cow::Borrowed(seq), 0, false, end, None)
            }
            Esc::Visible => {
                // Any other escape (OSC titles, cursor moves, clears, CSI,
                // 2-byte) is shown as visible caret notation, like `less`.
                // It is emitted as one atomic unit: never executed, never
                // split across a wrap boundary
                let width = escape_display_width(seq);
                let display = if materialize {
                    Cow::Owned(escape_display(seq))
                } else {
                    Cow::Borrowed("")
                };
                (display, width, false, end, None)
            }
        }
    } else {
        // An ASCII byte followed by another ASCII byte is its own grapheme
        // cluster, with the single exception of CR x LF. Indexed lines never
        // contain `\n` (it splits them), but the guard keeps an embedded CRLF
        // exact for any caller. Taking the single byte here skips grapheme
        // segmentation and the width table for the bulk of plain,
        // tab-indented and styled-ASCII text. Everything else (multi-byte
        // UTF-8, combining marks, skin-tone modifiers, ZWJ sequences, flags)
        // still goes through full extended-grapheme segmentation so a wrap
        // can never split it.
        let next = bytes.get(i + 1);
        let whole_ascii_byte = bytes[i] < 0x80
            && next.is_none_or(|b| *b < 0x80)
            && !(bytes[i] == b'\r' && next == Some(&b'\n'));
        let cluster = if whole_ascii_byte {
            &line[i..i + 1]
        } else {
            line[i..].graphemes(true).next().unwrap_or_default()
        };
        let is_tab = cluster == "\t";
        let end = i + cluster.len();
        let c = cluster.chars().next().unwrap_or('\u{fffd}');
        // Map the character to the text placed in the chunk, neutralizing
        // control bytes so they cannot corrupt the terminal:
        // - tab keeps its literal byte in the display row (wrapped at
        //   its 8-column stop, the write layer expands it to spaces),
        // - C0/C1 controls and DEL become visible caret notation.
        let replacement: Cow<'_, str> = if !materialize {
            Cow::Borrowed("")
        } else {
            match c {
                '\t' => Cow::Borrowed(cluster),
                c if c.is_control() => Cow::Owned(caret_notation(c)),
                _ => Cow::Borrowed(cluster),
            }
        };
        let ch_width = cluster_width_at(cluster, col);
        (replacement, ch_width, is_tab, end, None)
    }
}

/// A resumable scan of one line's wrapped display rows.
///
/// [`next`](WrappedLine::next) materializes one display row at a time into a
/// caller-provided buffer and [`skip_to`](WrappedLine::skip_to) advances past
/// rows without building them, so the layout can produce exactly the one row
/// it paints instead of the line's whole `Vec`. [`wrap_line_ansi`] and
/// [`wrap_line_ansi_count`] are thin loops over this same scan, so the row
/// boundaries, the tab-overflow substitution and the style replay live in one
/// place and the count can never drift from the build. A row this scan
/// produces is byte-identical to the matching entry [`wrap_line_ansi`]
/// builds.
pub(crate) struct WrappedLine<'a> {
    line: &'a str,
    bytes: &'a [u8],
    width: usize,
    start_col: usize,
    /// Byte offset of the next piece to measure.
    i: usize,
    /// The style folded through every SGR processed so far, replayed as the
    /// next row's opening prefix.
    style: SgrState,
    /// The piece that overflowed the previous row, placed at the top of the
    /// fresh row it started. A wrapped tab's width is already re-measured
    /// from the fresh row's first column.
    pending: Option<(Cow<'a, str>, usize, bool)>,
    /// Whether each piece's display text is built. A counting scan only needs
    /// widths and boundaries, so it leaves this false and allocates nothing
    /// for control bytes or escapes. A building scan sets it true.
    materialize: bool,
    /// Every piece is consumed and the last row emitted.
    exhausted: bool,
}

impl<'a> WrappedLine<'a> {
    pub(crate) fn new(line: &'a str, width: usize, start_col: usize) -> Self {
        WrappedLine::with_materialization(line, width, start_col, true)
    }

    /// A width-only scan for [`wrap_line_ansi_count`]: it walks the same
    /// boundaries as a building scan, but never materializes a piece's display
    /// text, so counting a whole document allocates nothing for the control
    /// bytes and escapes it sees.
    fn counting(line: &'a str, width: usize, start_col: usize) -> Self {
        WrappedLine::with_materialization(line, width, start_col, false)
    }

    fn with_materialization(
        line: &'a str,
        width: usize,
        start_col: usize,
        materialize: bool,
    ) -> Self {
        WrappedLine {
            line,
            bytes: line.as_bytes(),
            width: width.max(1),
            start_col,
            i: 0,
            style: SgrState::default(),
            pending: None,
            materialize,
            exhausted: false,
        }
    }

    /// Replace `out`'s contents with the next display row and return `true`,
    /// `false` once the line is exhausted, after which the scan emits nothing
    /// more and `out` is left unchanged.
    pub(crate) fn next(&mut self, out: &mut String) -> bool {
        self.next_row(Some(out))
    }

    /// Advance past `target` display rows without building them, returning
    /// how many rows were skipped. Style keeps being folded and wrapped tabs
    /// stay re-measured while skipping, so a row read afterwards replays and
    /// measures exactly as if the skipped rows had been built.
    pub(crate) fn skip_to(&mut self, target: usize) -> usize {
        let mut skipped = 0;
        while skipped < target && self.skip_one() {
            skipped += 1;
        }
        skipped
    }

    /// Consume the remaining rows, counting them without building them.
    fn count_rows(&mut self) -> usize {
        let mut rows = 0;
        while self.skip_one() {
            rows += 1;
        }
        rows
    }

    /// Skip the next display row without producing it, `false` at the end.
    fn skip_one(&mut self) -> bool {
        self.next_row(None)
    }

    /// Produce exactly one display row: written to `out` when present,
    /// otherwise consumed without output. Both paths run the same scan with
    /// the same boundary decision, tab-overflow substitution, style folding
    /// and re-measurement, so a skipped row costs what measuring a row
    /// costs, never what building one does.
    fn next_row(&mut self, mut out: Option<&mut String>) -> bool {
        if self.exhausted {
            return false;
        }
        if let Some(out) = &mut out {
            out.clear();
        }
        let mut row_started = false;
        let mut visible_width = 0;
        // A fresh row opens with its folded style replayed, exactly as the
        // builder seeds a chunk at a wrap boundary. The first row gets no
        // prefix because the scan starts in the default style.
        if self.style.is_active() {
            row_started = true;
            if let Some(out) = &mut out {
                self.style.write_replay(out);
            }
        }

        loop {
            let (piece, piece_width, is_tab) = match self.pending.take() {
                // A piece that overflowed the previous row was measured and
                // folded there, on the row it started it is placed without a
                // second boundary decision, exactly like the builder
                Some(pending) => pending,
                None => {
                    if self.i >= self.bytes.len() {
                        // End of the line: a row that holds anything is
                        // flushed with its closing reset. One that holds
                        // nothing ends the scan
                        if !row_started {
                            self.exhausted = true;
                            return false;
                        }
                        if self.style.is_active() {
                            if let Some(out) = &mut out {
                                out.push_str("\x1b[0m");
                            }
                        }
                        self.exhausted = true;
                        return true;
                    }
                    // A run of printable ASCII is one column per byte and
                    // carries no styling, so it neither wraps differently than
                    // a division nor needs to go through `measure_piece` one
                    // byte at a time. Consuming the whole run at once keeps a
                    // tab (or any other non-ASCII piece) from taxing the text
                    // around it with per-grapheme work: only the sparse pieces
                    // between runs are measured. The run is capped to the
                    // columns left in this row, so across the rows of a long
                    // line the total scanned is the line's bytes, never more.
                    if matches!(self.bytes[self.i], 0x20..=0x7e) {
                        let room = self.width.saturating_sub(visible_width);
                        if room > 0 {
                            let limit = self.i.saturating_add(room).min(self.bytes.len());
                            let end = ascii_run_end(self.bytes, self.i, limit);
                            if end > self.i {
                                if let Some(out) = &mut out {
                                    out.push_str(&self.line[self.i..end]);
                                }
                                visible_width += end - self.i;
                                row_started = true;
                                self.i = end;
                                continue;
                            }
                        }
                    }
                    let (piece, piece_width, is_tab, next, sgr) = measure_piece(
                        self.line,
                        self.bytes,
                        self.i,
                        self.start_col + visible_width,
                        self.materialize,
                    );
                    self.i = next;
                    if let Some(seq) = sgr {
                        self.style.apply(seq);
                    }
                    if visible_width + piece_width > self.width && row_started {
                        // The piece overflows the row it landed in: close the
                        // row and start a fresh one with it, re-measuring a
                        // wrapped tab from the fresh row's first column
                        if self.style.is_active() {
                            if let Some(out) = &mut out {
                                out.push_str("\x1b[0m");
                            }
                        }
                        // `visible_width` is 0 on the fresh row, so the tab
                        // re-measure lands on the row's first column stop
                        let width = if is_tab {
                            TAB_WIDTH - self.start_col % TAB_WIDTH
                        } else {
                            piece_width
                        };
                        self.pending = Some((piece, width, is_tab));
                        return true;
                    }
                    (piece, piece_width, is_tab)
                }
            };

            if piece_width > self.width && is_tab {
                // A tab whose stop lies beyond the whole row cannot reach it,
                // so it renders as spaces filling the row and never pushes
                // the cursor past the wrap width. Grapheme clusters stay
                // whole even when wider than the width (they cannot be
                // split), so only tabs get this substitution
                if let Some(out) = &mut out {
                    out.push_str(&" ".repeat(self.width));
                }
                visible_width = self.width;
                row_started = true;
            } else {
                if let Some(out) = &mut out {
                    out.push_str(&piece);
                }
                visible_width += piece_width;
                row_started = true;
            }
        }
    }
}

/// Wrap `line` into visual rows of at most `width` terminal columns.
///
/// `start_col` is the width of any prefix the caller renders before the
/// line, used so tabs land on their column stops and wraps line up under
/// the prefix.
///
/// The wrapping preserves safe content verbatim and neutralizes the rest:
/// - text is measured per grapheme cluster, so combining marks, skin-tone
///   modifiers, ZWJ sequences and flag pairs never split across a wrap,
/// - SGR (`ESC [...]m`) and OSC8 hyperlinks pass through raw (OSC8 emits as
///   one atomic unit so a wrap can never split it),
/// - C0 and C1 controls, DEL, and every other escape become visible caret
///   notation,
/// - tabs stay as literal bytes in the wrapped row, measured at their
///   8-column stop, a tab whose stop lies beyond the wrap width renders as
///   spaces filling the row so the row never exceeds the width. The display
///   rows can therefore contain literal tabs, the write layer expands them
///   to spaces, so a tab byte itself never reaches the terminal
///   ([`write_visible_row`](super::write_visible_row)).
pub(crate) fn wrap_line_ansi(line: &str, width: usize, start_col: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut scan = WrappedLine::new(line, width, start_col);
    let mut row = String::new();
    while scan.next(&mut row) {
        chunks.push(std::mem::take(&mut row));
    }

    if chunks.is_empty() {
        chunks.push(String::new());
    }

    chunks
}

/// Count the wrapped display rows [`wrap_line_ansi`] would produce for `line`
/// at a given `width` and `start_col`, without building them.
///
/// The count is [`WrappedLine`]'s own scan run in build-less mode: the same
/// boundary and tab-overflow decisions as the building path, with the style
/// folded rather than emitted. A fresh-row style prefix is zero width, so
/// counting and building through one state machine can never disagree.
/// Skipping rows costs what measuring them costs, never what building does.
pub(crate) fn wrap_line_ansi_count(line: &str, width: usize, start_col: usize) -> usize {
    // An empty line still produces one blank display row, mirroring the
    // builder's `[String::new()]` fallback
    WrappedLine::counting(line, width, start_col)
        .count_rows()
        .max(1)
}

/// The index just past the run of printable ASCII starting at `i`. It stops at
/// `cap` and returns `i` when `i` does not index a printable byte. Capping the
/// scan to the columns left in the current row keeps a long line's scan linear.
/// A row never looks past where the next row starts. A byte the row stops on is
/// scanned again only if the stop left it adjacent to a non-ASCII byte.
///
/// A printable byte directly before a non-ASCII byte is left to the piece
/// measurer. It may be the base of a keycap, VS16 emoji or combining-mark
/// cluster (`#`, `1`, `e`, ...) that segments differently than a standalone
/// byte. The measurer handles it exactly as the per-piece path always did.
/// The check holds at a capped stop too. A non-ASCII byte at `cap` sends the
/// last printable byte to the measurer. A printable one means the run continues
/// on the next row. A tab or escape ends the run without grapheme joining.
fn ascii_run_end(bytes: &[u8], i: usize, cap: usize) -> usize {
    if !matches!(bytes[i], 0x20..=0x7e) {
        return i;
    }
    let mut end = i;
    while end < cap && matches!(bytes[end], 0x20..=0x7e) {
        end += 1;
    }
    #[cfg(test)]
    BULK_SCANNED.with(|c| c.set(c.get() + (end - i)));
    if end < bytes.len() && bytes[end] >= 0x80 {
        end.saturating_sub(1)
    } else {
        end
    }
}

fn is_bulk_wide_char(c: char) -> bool {
    matches!(c,
        '\u{2329}'..='\u{232a}'
        | '\u{3000}'..='\u{3003}'
        | '\u{3005}'
        | '\u{3007}'
        | '\u{3008}'..='\u{3011}'
        | '\u{3014}'..='\u{301f}'
        | '\u{3021}'..='\u{3029}'
        | '\u{3030}'
        | '\u{303d}'
        | '\u{3041}'..='\u{3096}'
        | '\u{309d}'..='\u{30ff}'
        | '\u{3105}'..='\u{312f}'
        | '\u{3190}'..='\u{319f}'
        | '\u{31a0}'..='\u{31bf}'
        | '\u{31f0}'..='\u{31ff}'
        | '\u{3300}'..='\u{33ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{a000}'..='\u{a48c}'
        | '\u{a490}'..='\u{a4c6}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe19}'
        | '\u{fe30}'..='\u{fe52}'
        | '\u{fe54}'..='\u{fe66}'
        | '\u{ff01}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{20000}'..='\u{2fa1f}'
    )
}

fn wide_run_end(line: &str, i: usize) -> Option<(usize, usize)> {
    let mut end = i;
    let mut count = 0;
    for (offset, c) in line[i..].char_indices() {
        if !is_bulk_wide_char(c) {
            break;
        }
        end = i + offset + c.len_utf8();
        count += 1;
    }
    #[cfg(test)]
    BULK_SCANNED.with(|c| c.set(c.get() + (end - i)));
    if count == 0 {
        return None;
    }
    if end < line.len() {
        let last = line[..end].chars().next_back()?;
        end -= last.len_utf8();
        count -= 1;
    }
    if count == 0 {
        return None;
    }
    Some((end, count))
}

/// Build the wrap-facet profile of `line` into `out` (appending, so the caller
/// passes a cleared scratch buffer), keeping only the zero-width pieces that can
/// force a wrap.
///
/// Runs of printable ASCII and standalone wide glyphs are consumed in bulk.
/// Every other piece is measured with [`measure_piece`], the same function the
/// builder uses, so the resulting facets wrap exactly like the built rows.
/// Consecutive pieces of equal width collapse into one run, consecutive tabs
/// collapse into one tab facet, and a zero after each over-wide piece folds into
/// that run as a zero-tail marker. Returns `false` when the line needs more than
/// `max_facets` entries. It also returns `false` when it would measure more
/// than `max_pieces` pieces or has a width that no `u32` fits. The caller can
/// leave that one line on the measured scan instead of growing the profile
/// without bound.
pub(crate) fn collect_facets(
    line: &str,
    out: &mut Vec<Facet>,
    max_facets: usize,
    max_pieces: usize,
) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut pieces = 0;
    while i < bytes.len() {
        if pieces == max_pieces {
            return false;
        }
        pieces += 1;
        // A run of printable ASCII is one column per byte, so it folds into a
        // single width-1 facet of `run` pieces without measuring each byte.
        let end = ascii_run_end(bytes, i, bytes.len());
        if end > i {
            let count = match u32::try_from(end - i) {
                Ok(count) => count,
                Err(_) => return false,
            };
            if !push_facet(out, 1, count, false, max_facets) {
                return false;
            }
            i = end;
            continue;
        }
        if let Some((wide_end, wide_count)) = wide_run_end(line, i) {
            let count = match u32::try_from(wide_count) {
                Ok(count) => count,
                Err(_) => return false,
            };
            if !push_facet(out, 2, count, false, max_facets) {
                return false;
            }
            i = wide_end;
            continue;
        }
        let (_, width, is_tab, next, _) = measure_piece(line, bytes, i, 0, false);
        i = next;
        let facet_width = if is_tab {
            TAB_FACET
        } else if width == 0 {
            // A zero-width piece (SGR, OSC8) sets the wrapper's row as started
            // without adding columns, so it only forces a wrap when the row
            // already overflows the width - which a leading piece (opening a
            // row of its own) or a piece wider than the row can leave behind.
            // A zero after one over-wide piece folds into that facet as a
            // zero-tail marker, so a styled wide run stays one facet. Drop it
            // everywhere else, where it can never change a wrap.
            let forces_wrap = match out.last() {
                None => true,
                Some(last) => last.width != TAB_FACET && last.width >= 2,
            };
            if !forces_wrap {
                continue;
            }
            if !out.is_empty() && mark_zero_tail(out) {
                continue;
            }
            0
        } else {
            match u32::try_from(width) {
                Ok(w) if w != TAB_FACET => w,
                _ => return false,
            }
        };
        if !push_facet(out, facet_width, 1, false, max_facets) {
            return false;
        }
    }
    true
}

/// Append `count` pieces of `width` to the profile, merging them into the
/// previous facet when they share a width and zero-tail marker. Returns `false`
/// when the profile is full and the pieces would need a new facet.
#[inline]
fn push_facet(
    out: &mut Vec<Facet>,
    width: u32,
    count: u32,
    zero_tail: bool,
    max_facets: usize,
) -> bool {
    if count == 0 {
        return true;
    }
    if count > MAX_FACET_PIECES {
        return false;
    }
    if let Some(last) = out.last_mut() {
        if last.width == width && last.has_zero_tail() == zero_tail {
            if let Some(merged) = last.piece_count().checked_add(count) {
                if merged <= MAX_FACET_PIECES {
                    *last = last.with_piece_count(merged);
                    return true;
                }
            }
        }
    }
    if out.len() >= max_facets {
        return false;
    }
    out.push(Facet::new(width, count, zero_tail));
    true
}

fn mark_zero_tail(out: &mut Vec<Facet>) -> bool {
    let Some(&last) = out.last() else {
        return false;
    };
    if last.has_zero_tail() {
        return true;
    }
    if last.width == TAB_FACET || last.width < 2 || last.piece_count() != 1 {
        return false;
    }
    let marked = last.with_zero_tail();
    if let Some(slot) = out.last_mut() {
        *slot = marked;
    }
    if out.len() >= 2 {
        let prev_index = out.len() - 2;
        let prev = out[prev_index];
        if prev.width == marked.width && prev.has_zero_tail() {
            if let Some(count) = prev.piece_count().checked_add(marked.piece_count()) {
                if count <= MAX_FACET_PIECES {
                    out[prev_index] = prev.with_piece_count(count);
                    out.pop();
                }
            }
        }
    }
    true
}

/// Visual width of a grapheme cluster. Emoji-presentation sequences carry the
/// U+FE0F variation selector (e.g. ❤️, ©️) or a U+20E3 keycap (e.g. #️⃣, 1️⃣)
/// for rendering at double width in modern terminals; `unicode-width` keeps
/// the base char's text width, so bump those clusters to two columns.
pub(super) fn cluster_visual_width(cluster: &str) -> usize {
    if cluster.len() == 1 {
        let b = cluster.as_bytes()[0];
        if (0x20..=0x7e).contains(&b) {
            return 1;
        }
    }
    let width = display_width(cluster);
    if cluster.contains('\u{fe0f}') || cluster.contains('\u{20e3}') {
        width.max(2)
    } else {
        width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_ending_in_multibyte_keeps_the_char() {
        assert_eq!(wrap_line_ansi("\x1b[中", 20, 0), vec!["^[[中"]);
        assert_eq!(wrap_line_ansi("\x1b[31中x", 20, 0), vec!["^[[31中x"]);
    }

    #[test]
    fn facet_collection_stops_at_the_piece_budget() {
        let mut facets = Vec::new();
        assert!(!collect_facets("x中x中x中", &mut facets, usize::MAX, 2));
    }

    #[test]
    fn bulk_wide_chars_are_single_two_column_graphemes() {
        let accepted: Vec<char> = (0..=0x10ffff)
            .filter_map(char::from_u32)
            .filter(|c| is_bulk_wide_char(*c))
            .collect();
        assert!(!accepted.is_empty());

        let mut representatives = Vec::new();
        let mut start = 0;
        while start < accepted.len() {
            let first = accepted[start];
            let mut end = start;
            while end + 1 < accepted.len()
                && u32::from(accepted[end + 1]) == u32::from(accepted[end]) + 1
            {
                end += 1;
            }
            representatives.push(first);
            if end != start {
                representatives.push(accepted[end]);
            }
            start = end + 1;
        }

        for c in accepted {
            let one = c.to_string();
            assert_eq!(display_width(&one), 2, "{c:?} must be two columns");
            assert_eq!(one.graphemes(true).count(), 1, "{c:?} must be one grapheme");
            for other in &representatives {
                let joined = format!("{c}{other}");
                assert_eq!(
                    joined.graphemes(true).count(),
                    2,
                    "{c:?} must not join {other:?}"
                );
            }
        }
    }

    #[test]
    fn wide_run_scan_is_bulk_and_leaves_join_boundaries() {
        let line = "中文测试文本";
        reset_bulk_scanned();
        let (end, count) = wide_run_end(line, 0).expect("a pure wide run");
        assert_eq!(end, line.len());
        assert_eq!(count, 6);
        assert_eq!(bulk_scanned(), line.len());

        let line = "中文abc";
        let (end, count) = wide_run_end(line, 0).expect("a wide prefix");
        assert_eq!(end, 3);
        assert_eq!(count, 1);

        let line = "中文\u{301}字";
        let (end, count) = wide_run_end(line, 0).expect("a wide prefix before a mark");
        assert_eq!(end, 3);
        assert_eq!(count, 1);

        let line = "中\u{fe0f}文";
        assert!(wide_run_end(line, 0).is_none());

        let line = "中\u{200d}文";
        assert!(wide_run_end(line, 0).is_none());

        let line = "中文\x1b[31m字";
        let (end, count) = wide_run_end(line, 0).expect("a wide prefix before an escape");
        assert_eq!(end, 3);
        assert_eq!(count, 1);

        assert!(wide_run_end("🎉🎉", 0).is_none());
        assert!(wide_run_end("🇺🇸🇺🇸", 0).is_none());
    }

    #[test]
    fn wide_run_collection_matches_measurements_in_bulk() {
        let line = "中".repeat(200);
        let mut facets = Vec::new();
        reset_measured_pieces();
        reset_bulk_scanned();
        assert!(collect_facets(&line, &mut facets, usize::MAX, 1));
        assert_eq!(facets, vec![Facet::new(2, 200, false)]);
        assert_eq!(measured_pieces(), 0);
        assert_eq!(bulk_scanned(), line.len());
    }

    #[test]
    fn adversarial_inputs_do_not_panic() {
        let inputs = [
            "\x1b[🎉",
            "\x1b[中x",
            "a\x1b[🎉b",
            "🎉\x1b[🎉",
            "\x1b\x1b[中",
            "\x1b[3;🎉",
            "\x1b[;中",
            "\x1b[中\x1b[0m",
        ];
        for input in inputs {
            let _ = wrap_line_ansi(input, 4, 0);
        }
    }

    #[test]
    fn grapheme_clusters_are_not_split() {
        assert_eq!(
            wrap_line_ansi("🎉🏽👍🇺🇸abc", 4, 0),
            vec!["🎉🏽", "👍🇺🇸", "abc"]
        );
        assert_eq!(wrap_line_ansi("e\u{301}x", 1, 0), vec!["e\u{301}", "x"]);
        assert_eq!(
            wrap_line_ansi("x👨\u{200d}👩\u{200d}👧y", 4, 0),
            vec!["x", "👨\u{200d}👩\u{200d}👧", "y"]
        );
    }

    #[test]
    fn keycap_sequence_counts_two_columns() {
        let chunks = wrap_line_ansi("#\u{fe0f}\u{20e3}x", 2, 0);
        assert_eq!(chunks, vec!["#\u{fe0f}\u{20e3}", "x"]);
    }

    #[test]
    fn vs16_emoji_counts_two_columns() {
        let chunks = wrap_line_ansi("❤\u{fe0f}x", 2, 0);
        assert_eq!(chunks, vec!["❤\u{fe0f}", "x"]);
    }

    #[test]
    fn vs15_emoji_keeps_text_width() {
        let chunks = wrap_line_ansi("❤\u{fe0e}x", 2, 0);
        assert_eq!(chunks, vec!["❤\u{fe0e}x"]);
    }

    #[test]
    fn ansi_single_style_fits_one_row() {
        let line = "\x1b[31mhello\x1b[0m";
        let chunks = wrap_line_ansi(line, 10, 0);
        assert_eq!(chunks, vec!["\x1b[31mhello\x1b[0m"]);
    }

    #[test]
    fn ansi_wraps_without_splitting_codes() {
        let line = "\x1b[31m12345\x1b[0m";
        let chunks = wrap_line_ansi(line, 3, 0);
        assert_eq!(chunks.len(), 2);
        assert!(chunks[0].contains("\x1b[31m"));
        assert!(chunks[0].contains("123"));
        assert!(chunks[0].ends_with("\x1b[0m"));
        assert!(chunks[1].contains("\x1b[31m"));
        assert!(chunks[1].contains("45"));
        assert!(chunks[1].ends_with("\x1b[0m"));
    }

    #[test]
    fn ansi_state_cleared_by_reset() {
        let line = "\x1b[31mabc\x1b[0mdefghi";
        let chunks = wrap_line_ansi(line, 3, 0);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0], "\x1b[31mabc\x1b[0m");
        assert_eq!(chunks[1], "def");
        assert_eq!(chunks[2], "ghi");
    }

    #[test]
    fn empty_sgr_reset_clears_tracked_state() {
        let chunks = wrap_line_ansi("\x1b[31mab\x1b[mcd\x1b[0m", 3, 0);
        assert_eq!(chunks, vec!["\x1b[31mab\x1b[mc", "d\x1b[0m"]);
    }

    #[test]
    fn attribute_off_removes_attribute_from_replay() {
        let chunks = wrap_line_ansi("\x1b[1mbold\x1b[22mnormal", 4, 0);
        assert_eq!(chunks, vec!["\x1b[1mbold\x1b[22m", "norm", "al"]);
    }

    #[test]
    fn replayed_state_is_canonical_and_compact() {
        let chunks = wrap_line_ansi("\x1b[1m\x1b[31mabcdef\x1b[0m", 3, 0);
        assert_eq!(
            chunks,
            vec!["\x1b[1m\x1b[31mabc\x1b[0m", "\x1b[1;31mdef\x1b[0m"]
        );
    }

    #[test]
    fn extended_color_survives_replay() {
        let chunks = wrap_line_ansi("\x1b[38;5;123mabcdef\x1b[0m", 3, 0);
        assert_eq!(
            chunks,
            vec!["\x1b[38;5;123mabc\x1b[0m", "\x1b[38;5;123mdef\x1b[0m"]
        );
    }

    #[test]
    fn newer_foreground_replaces_older_in_replay() {
        let chunks = wrap_line_ansi("\x1b[31m\x1b[32mabcdef\x1b[0m", 3, 0);
        assert_eq!(
            chunks,
            vec!["\x1b[31m\x1b[32mabc\x1b[0m", "\x1b[32mdef\x1b[0m"]
        );
    }

    #[test]
    fn exclusive_pair_replays_only_the_later_member_across_wrap() {
        assert_eq!(
            wrap_line_ansi("\x1b[21m\x1b[4mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[21m\x1b[4mabc\x1b[0m", "\x1b[4mdef\x1b[0m"],
            "a wrapped row opens single underlined, not double"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[4m\x1b[21mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[4m\x1b[21mabc\x1b[0m", "\x1b[21mdef\x1b[0m"],
            "a wrapped row opens double underlined, not single"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[6m\x1b[5mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[6m\x1b[5mabc\x1b[0m", "\x1b[5mdef\x1b[0m"],
            "a wrapped row opens blinking, not rapid blinking"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[5m\x1b[6mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[5m\x1b[6mabc\x1b[0m", "\x1b[6mdef\x1b[0m"],
            "a wrapped row opens rapid blinking, not blinking"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[52m\x1b[51mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[52m\x1b[51mabc\x1b[0m", "\x1b[51mdef\x1b[0m"],
            "a wrapped row opens framed, not encircled"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[51m\x1b[52mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[51m\x1b[52mabc\x1b[0m", "\x1b[52mdef\x1b[0m"],
            "a wrapped row opens encircled, not framed"
        );
        assert_eq!(
            wrap_line_ansi("\x1b[1m\x1b[21m\x1b[4mabcdef\x1b[0m", 3, 0),
            vec!["\x1b[1m\x1b[21m\x1b[4mabc\x1b[0m", "\x1b[1;4mdef\x1b[0m"],
            "a wrapped row keeps bold alongside the later underline"
        );
    }

    #[test]
    fn plain_text_unchanged() {
        let line = "hello world";
        let chunks = wrap_line_ansi(line, 5, 0);
        assert_eq!(chunks, vec!["hello", " worl", "d"]);
    }

    #[test]
    fn tab_advances_to_next_stop() {
        let chunks = wrap_line_ansi("a\tb", 8, 0);
        assert_eq!(chunks, vec!["a\t", "b"]);
    }

    #[test]
    fn tab_overshoots_own_row_when_it_does_not_fit() {
        let chunks = wrap_line_ansi("a\tb", 5, 0);
        assert_eq!(chunks, vec!["a", "     ", "b"]);
    }

    #[test]
    fn tab_at_column_zero_advances_full_width() {
        let chunks = wrap_line_ansi("\t\tx", 8, 0);
        assert_eq!(chunks, vec!["\t", "\t", "x"]);
    }

    #[test]
    fn tab_advance_accounts_for_prefix_column() {
        assert_eq!(wrap_line_ansi("\tX", 5, 0), vec!["     ", "X"]);
        assert_eq!(wrap_line_ansi("\tX", 5, 5), vec!["\tX"]);
    }

    #[test]
    fn mid_tab_stop_wraps_tab_followed_by_text() {
        let chunks = wrap_line_ansi("abcdefgh\tx", 12, 0);
        assert_eq!(chunks, vec!["abcdefgh", "\tx"]);
    }

    #[test]
    fn tab_mid_line_wraps_after_the_stop() {
        assert_eq!(wrap_line_ansi("abc\tdef", 8, 0), vec!["abc\t", "def"]);
        assert_eq!(wrap_line_ansi("ab\tcde", 8, 0), vec!["ab\t", "cde"]);
    }

    #[test]
    fn tab_at_line_end_and_following_wrap() {
        assert_eq!(wrap_line_ansi("ab\tcd", 4, 0), vec!["ab", "    ", "cd"]);
    }

    #[test]
    fn styled_tab_on_narrow_viewport_never_exceeds_the_width() {
        let chunks = wrap_line_ansi("\x1b[31ma\tb\x1b[0m", 5, 0);
        assert_eq!(
            chunks,
            vec![
                "\x1b[31ma\x1b[0m",
                "\x1b[31m     \x1b[0m",
                "\x1b[31mb\x1b[0m"
            ]
        );
    }

    #[test]
    fn emoji_wider_than_the_viewport_stays_whole() {
        assert_eq!(
            wrap_line_ansi("🎉", 1, 0),
            vec!["🎉"],
            "a grapheme wider than the viewport is never split or dropped"
        );
        assert_eq!(wrap_line_ansi("🎉\t🎉", 1, 0), vec!["🎉", " ", "🎉"]);
    }

    #[test]
    fn tab_survives_ansi_prefix_replay_on_next_row() {
        let chunks = wrap_line_ansi("\x1b[31mabcd\tef\x1b[0m", 8, 0);
        assert_eq!(chunks, vec!["\x1b[31mabcd\t\x1b[0m", "\x1b[31mef\x1b[0m"]);
    }

    #[test]
    fn tab_after_wide_char_counts_remaining_stop() {
        assert_eq!(wrap_line_ansi("中\tx", 10, 0), vec!["中\tx"]);
        assert_eq!(wrap_line_ansi("中\tx", 8, 0), vec!["中\t", "x"]);
    }

    #[test]
    fn control_chars_become_caret_notation() {
        let chunks = wrap_line_ansi("a\x07b\x08c\x7fd", 20, 0);
        assert_eq!(chunks, vec!["a^Gb^Hc^?d"]);
    }

    #[test]
    fn c1_controls_become_caret_notation() {
        // U+009B is the 8-bit CSI and U+0085 the 8-bit NEL; fed to a terminal
        // raw they execute, so they must become visible caret notation.
        assert_eq!(wrap_line_ansi("a\u{9b}2Jb\u{85}", 20, 0), vec!["a^[2Jb^E"]);
        assert_eq!(
            wrap_line_ansi("\u{9b}2J", 3, 0),
            vec!["^[2", "J"],
            "8-bit CSI caret notation must count two columns"
        );
        assert_eq!(
            wrap_line_ansi("\u{80}\u{9f}", 20, 0),
            vec!["^@^_"],
            "C1 maps to the same caret range as its C0 equivalent"
        );
    }

    #[test]
    fn caret_notation_counts_two_columns() {
        assert_eq!(wrap_line_ansi("ab\x07cd", 4, 0), vec!["ab^G", "cd"]);
    }

    #[test]
    fn caret_notation_carries_ansi_state_across_wrap() {
        let chunks = wrap_line_ansi("\x1b[31mab\x07cd\x1b[0m", 4, 0);
        assert_eq!(chunks, vec!["\x1b[31mab^G\x1b[0m", "\x1b[31mcd\x1b[0m"]);
    }

    #[test]
    fn sgr_passes_through_lone_control_becomes_caret() {
        let chunks = wrap_line_ansi("\x1b[1mhi\x07\x1b[0m", 20, 0);
        assert_eq!(chunks, vec!["\x1b[1mhi^G\x1b[0m"]);
    }

    #[test]
    fn non_sgr_csi_is_visible_not_executed() {
        assert_eq!(wrap_line_ansi("\x1b[2Aab", 20, 0), vec!["^[[2Aab"]);
        assert_eq!(wrap_line_ansi("\x1b[2Jx", 20, 0), vec!["^[[2Jx"]);
    }

    #[test]
    fn csi_with_non_alpha_final_byte_is_visible() {
        assert_eq!(wrap_line_ansi("\x1b[2~ab", 20, 0), vec!["^[[2~ab"]);
    }

    #[test]
    fn osc8_hyperlink_passes_through_whole() {
        let chunks = wrap_line_ansi("\x1b]8;;https://x.dev\x07here", 8, 0);
        assert_eq!(chunks, vec!["\x1b]8;;https://x.dev\x07here"]);
    }

    #[test]
    fn osc8_never_split_across_wrap() {
        let chunks = wrap_line_ansi("abcde\x1b]8;;u\x07fghij", 5, 0);
        assert_eq!(chunks, vec!["abcde\x1b]8;;u\x07", "fghij"]);
    }

    #[test]
    fn osc8_kept_with_styling_across_wrap() {
        let chunks = wrap_line_ansi("\x1b[31mabc\x1b]8;;u\x07defgh", 5, 0);
        assert_eq!(
            chunks,
            vec!["\x1b[31mabc\x1b]8;;u\x07de\x1b[0m", "\x1b[31mfgh\x1b[0m"]
        );
    }

    #[test]
    fn osc8_hyperlink_reset_link_passes_through() {
        let chunks = wrap_line_ansi("\x1b]8;;u\x07go\x1b]8;;\x07", 40, 0);
        assert_eq!(chunks, vec!["\x1b]8;;u\x07go\x1b]8;;\x07"]);
    }

    #[test]
    fn unterminated_osc8_is_visible_not_raw() {
        let chunks = wrap_line_ansi("\x1b]8;;https://x.dev", 40, 0);
        assert_eq!(chunks, vec!["^[]8;;https://x.dev"]);
    }

    #[test]
    fn non_osc8_osc_stays_visible() {
        let chunks = wrap_line_ansi("\x1b]0;longtitle\x07body", 8, 0);
        assert_eq!(chunks, vec!["^[]0;longtitle^G", "body"]);
    }

    #[test]
    fn osc_terminated_by_st_is_visible() {
        assert_eq!(
            wrap_line_ansi("\x1b]0;hi\x1b\\x", 20, 0),
            vec!["^[]0;hi^[\\x"]
        );
    }

    #[test]
    fn two_byte_and_lone_escapes_are_visible() {
        assert_eq!(wrap_line_ansi("\x1b7abc", 20, 0), vec!["^[7abc"]);
        assert_eq!(wrap_line_ansi("\x1bXab", 20, 0), vec!["^[Xab"]);
        assert_eq!(wrap_line_ansi("\x1b", 20, 0), vec!["^["]);
    }

    #[test]
    fn empty_line_returns_empty_string() {
        let chunks = wrap_line_ansi("", 10, 0);
        assert_eq!(chunks, vec![""]);
    }

    #[test]
    fn cjk_chars_wrap_by_visual_width() {
        let chunks = wrap_line_ansi("一二三四五六七八九十", 10, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "一二三四五");
        assert_eq!(chunks[1], "六七八九十");
    }

    #[test]
    fn japanese_chars_wrap_by_visual_width() {
        let chunks = wrap_line_ansi("ひらがなカタカナ", 8, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "ひらがな");
        assert_eq!(chunks[1], "カタカナ");
    }

    #[test]
    fn korean_chars_wrap_by_visual_width() {
        let chunks = wrap_line_ansi("한국어테스트", 8, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "한국어테");
        assert_eq!(chunks[1], "스트");
    }

    #[test]
    fn mixed_ascii_cjk_wrap_correctly() {
        let chunks = wrap_line_ansi("A中B日C", 5, 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "A中B");
        assert_eq!(chunks[1], "日C");
    }

    #[test]
    fn mixed_ascii_japanese_wrap_correctly() {
        let chunks = wrap_line_ansi("A日本語B", 4, 0);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0], "A日");
        assert_eq!(chunks[1], "本語");
        assert_eq!(chunks[2], "B");
    }

    #[test]
    fn count_matches_wrap_line_ansi() {
        for line in scan_corpus() {
            for width in 1..=12 {
                for start_col in [0, 2, 4, 7] {
                    let counted = wrap_line_ansi_count(line, width, start_col);
                    let built = wrap_line_ansi(line, width, start_col).len();
                    assert_eq!(
                        counted, built,
                        "count({line:?}, width {width}, start {start_col}) \
                         must equal the built row count ({built})"
                    );
                }
            }
        }
    }

    #[test]
    fn count_treats_purely_styled_input_as_one_row() {
        assert_eq!(wrap_line_ansi_count("\x1b[31m\x1b[1m\x1b[0m", 5, 0), 1);
        assert_eq!(
            wrap_line_ansi_count("\x1b[31m\x1b[1m", 3, 0),
            1,
            "an unterminated style on an empty line still yields one row"
        );
    }

    #[test]
    fn count_anchors_pin_literal_rows() {
        assert_eq!(wrap_line_ansi_count("abc", 3, 0), 1);
        assert_eq!(wrap_line_ansi_count("abcdefghij", 3, 0), 4);
        assert_eq!(
            wrap_line_ansi_count("ab\tcdef", 4, 0),
            3,
            "a tab padding a row to the exact width still counts the wrap"
        );
        assert_eq!(
            wrap_line_ansi_count("\x1b[31m12345\x1b[0m", 3, 0),
            2,
            "a styled row replaying on the next row still counts it"
        );
        assert_eq!(
            wrap_line_ansi_count("\x1b[31mabcd\tef\x1b[0m", 8, 0),
            2,
            "matches the pinned builder output for the same input"
        );
    }

    #[test]
    fn ascii_lines_wrap_by_division() {
        // A line of printable ASCII is one column per byte, so the hard wrap
        // is exactly ceil(len / width). The byte-fast cluster path must agree
        // with that closed form, and the builder with the counter.
        for len in 0..=40 {
            let line: String = (0..len)
                .map(|i| char::from(b'!' + (i % 90) as u8))
                .collect();
            for width in 1..=12 {
                let expected = line.len().div_ceil(width).max(1);
                assert_eq!(
                    wrap_line_ansi_count(&line, width, 0),
                    expected,
                    "count({line:?}, width {width})"
                );
                assert_eq!(
                    wrap_line_ansi(&line, width, 0).len(),
                    expected,
                    "build({line:?}, width {width})"
                );
            }
        }
    }

    #[test]
    fn a_tab_does_not_measure_the_text_around_it_per_byte() {
        // The bulk ASCII-run path must consume printable text in one piece, so
        // a tab (or any other non-ASCII piece) only taxes the sparse pieces
        // between runs. Assert the measured-piece count stays far below the
        // byte count for the three shapes a tab can take: leading, trailing
        // and embedded.
        const BODY: usize = 1_000;
        let body = "x".repeat(BODY);
        let cases = [
            format!("\t{body}"),
            format!("{body}\t"),
            format!("{}a\t{}b", "x".repeat(BODY / 2), "y".repeat(BODY / 2)),
        ];
        for line in cases {
            reset_measured_pieces();
            let counted = wrap_line_ansi_count(&line, 40, 0);
            let built = wrap_line_ansi(&line, 40, 0);
            assert_eq!(counted, built.len(), "count must equal build for {line:?}");
            let pieces = measured_pieces();
            assert!(
                pieces < BODY / 4,
                "a tab in a {BODY}-byte line measured {pieces} pieces; the ASCII \
                 runs must be consumed in bulk, not per byte"
            );
        }
    }

    #[test]
    fn a_long_ascii_run_stays_linear_across_wraps() {
        // The run scan must stop at the columns left in the row, not at the
        // run's end: `n` bytes across `n / width` rows scan about `n` bytes
        // total, never `n` bytes per row.
        const BODY: usize = 100_000;
        const WIDTH: usize = 40;
        let line = "x".repeat(BODY);
        let expected = BODY / WIDTH;
        assert_eq!(wrap_line_ansi_count(&line, WIDTH, 0), expected);
        reset_bulk_scanned();
        let built = wrap_line_ansi(&line, WIDTH, 0);
        assert_eq!(built.len(), expected);
        let scanned = bulk_scanned();
        assert!(
            scanned <= BODY + expected,
            "a {BODY}-byte run scanned {scanned} bytes at width {WIDTH}; the \
             bulk scan must stay linear in the line, not rescan the run on \
             every row"
        );
    }

    #[test]
    fn a_printed_run_keeps_the_scan_boundaries_exact() {
        // The bulk path must produce the same rows the per-piece path would:
        // a long run that crosses wrap boundaries and ends on a tab, across
        // widths and prefixes.
        for body in [0usize, 1, 7, 8, 9, 39, 40, 41, 200] {
            let line = format!("{}a\t{}b", "x".repeat(body), "y".repeat(body));
            for width in 1..=12 {
                for start_col in [0, 2, 7] {
                    let counted = wrap_line_ansi_count(&line, width, start_col);
                    let built = wrap_line_ansi(&line, width, start_col);
                    assert_eq!(
                        counted,
                        built.len(),
                        "count/build disagree for {line:?} width {width} start {start_col}"
                    );
                    for (k, expected) in built.iter().enumerate() {
                        let mut scan = WrappedLine::new(&line, width, start_col);
                        assert_eq!(scan.skip_to(k), k);
                        let mut row = String::new();
                        assert!(scan.next(&mut row));
                        assert_eq!(
                            &row, expected,
                            "row {k} drifted for {line:?} width {width} start {start_col}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_run_stops_before_a_grapheme_that_borrows_an_ascii_base() {
        // A printable ASCII byte is not always its own cluster: it can be the
        // base of a combining mark, a VS16 emoji or a keycap. The bulk path
        // must leave that byte to the segmenter so the cluster stays whole,
        // even when the byte sits in the middle of a longer ASCII run.
        assert_eq!(
            wrap_line_ansi("xxxxe\u{301}xxxx", 20, 0),
            vec!["xxxxe\u{301}xxxx"]
        );
        assert_eq!(
            wrap_line_ansi("xxxx1\u{fe0f}\u{20e3}xxxx", 20, 0),
            vec!["xxxx1\u{fe0f}\u{20e3}xxxx"]
        );
        assert_eq!(
            wrap_line_ansi("abcde\u{301}f", 5, 0),
            vec!["abcde\u{301}", "f"],
            "a cluster that fills the row must not be split by the run fast path"
        );
    }

    #[test]
    fn crlf_pair_stays_one_cluster() {
        // CR x LF is the one ASCII-to-ASCII grapheme merge. The fast path must
        // not split it into two control pieces. It measures two columns, so
        // "a\r\nb" is exactly four columns and fits a width of four.
        assert_eq!(wrap_line_ansi_count("a\r\nb", 4, 0), 1);
        assert_eq!(wrap_line_ansi_count("ab\r\ncd", 5, 0), 2);
        assert_eq!(
            wrap_line_ansi_count("ab\r\ncd", 5, 0),
            wrap_line_ansi("ab\r\ncd", 5, 0).len()
        );
    }

    /// Inputs for the scan checks and the count cross-check: styled and plain
    /// text, tabs, wide graphemes, control bytes and OSC8 hyperlinks, across
    /// a spread of widths and prefixes.
    fn scan_corpus() -> [&'static str; 26] {
        [
            "",
            "abc",
            "hello world",
            "a\tb",
            "\t",
            "\t\tx",
            "abcdefgh\tx",
            "ab\tcd",
            "abcdefghij",
            "a\r\nb",
            "\x1b[31mhello\x1b[0m",
            "\x1b[31m12345\x1b[0m",
            "\x1b[1m\x1b[31mabcdef\x1b[0m",
            "\x1b[1m\x1b[21m\x1b[4mabcdef\x1b[0m",
            "一二三四五六七八九十",
            "🎉🏽👍🇺🇸abc",
            "e\u{301}x",
            "a\x07b\x08c\x7fd",
            "\x1b]8;;https://x.dev\x07here",
            "abcde\x1b]8;;u\x07fghij",
            "\x1b[31mabc\x1b]8;;u\x07defgh",
            "\x1b[2Aab",
            "\x1b",
            "a中b",
            "\x1b[31ma\tb\x1b[0m",
            "🎉\t🎉",
        ]
    }

    #[test]
    fn scan_pins_literal_rows() {
        let mut row = String::new();
        let mut scan = WrappedLine::new("hello world", 5, 0);
        assert!(scan.next(&mut row));
        assert_eq!(row, "hello");
        assert!(scan.next(&mut row));
        assert_eq!(row, " worl");
        assert!(scan.next(&mut row));
        assert_eq!(row, "d");
        assert!(!scan.next(&mut row), "the last row exhausts the scan");

        let mut scan = WrappedLine::new("a中b", 3, 0);
        assert!(scan.next(&mut row));
        assert_eq!(row, "a中");
        assert!(scan.next(&mut row));
        assert_eq!(row, "b");

        let mut scan = WrappedLine::new("e\u{301}x", 4, 0);
        assert!(scan.next(&mut row));
        assert_eq!(
            row, "e\u{301}x",
            "combining marks travel with their base char"
        );

        let mut scan = WrappedLine::new("", 5, 0);
        assert!(!scan.next(&mut row), "an empty line produces no scan row");
    }

    #[test]
    fn skip_then_next_reaches_each_built_row() {
        for line in scan_corpus() {
            for width in 1..=12 {
                for start_col in [0, 2, 4, 7] {
                    let built = wrap_line_ansi(line, width, start_col);
                    for (k, expected) in built.iter().enumerate() {
                        let mut scan = WrappedLine::new(line, width, start_col);
                        assert_eq!(
                            scan.skip_to(k),
                            k,
                            "skipping {k} rows must land on row {k} of {line:?}"
                        );
                        let mut row = String::new();
                        let present = scan.next(&mut row);
                        if line.is_empty() {
                            assert!(
                                !present,
                                "an empty line has no scan row {k}; the blank row is \
                                 the builder's `[String::new()]` fallback"
                            );
                        } else {
                            assert!(
                                present,
                                "row {k} must still be materializable after the skip"
                            );
                            assert_eq!(
                                &row, expected,
                                "row {k} after skip_to must equal the built row ({expected:?})"
                            );
                        }
                    }
                }
            }
        }
    }
}
