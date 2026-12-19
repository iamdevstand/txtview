//! The document's line index. It records where each source line starts and
//! whether it counts by division.
//!
//! Built once at construction and kept on the viewer, so a relayout never
//! re-scans the document.

/// A source line's start offset, whether it lines up with the O(1) division
/// fast path and the optional per-line visible widths that fast path needs.
pub(super) struct LineIndex {
    pub(super) starts: Vec<usize>,
    pub(super) plain: Vec<bool>,
    pub(super) widths: Option<Vec<u32>>,
}

/// Accumulates the per-line classification during [`index_lines`]: the `plain`
/// flag and, when the document has any escape byte, the per-line visible width.
///
/// A plain line is printable ASCII optionally interleaved only with zero-width
/// SGR and OSC8 escapes. Its visible width is one column per printable byte.
/// Every other line is left for the measured row scan. Widths are only
/// collected when the document contains an escape byte, so a pure-ASCII
/// document keeps them implicit and allocates nothing.
struct LineBuilder {
    plain: Vec<bool>,
    widths: Vec<u32>,
    collect_widths: bool,
    has_escaped_plain: bool,
}

impl LineBuilder {
    fn new(collect_widths: bool) -> Self {
        LineBuilder {
            plain: Vec::new(),
            widths: Vec::new(),
            collect_widths,
            has_escaped_plain: false,
        }
    }

    /// Classify `line` and record it.
    fn push(&mut self, line: &str) {
        match crate::text::plain_visible_width(line) {
            Some((visible_width, has_escapes)) => {
                self.plain.push(true);
                if self.collect_widths {
                    self.widths
                        .push(u32::try_from(visible_width).unwrap_or(u32::MAX));
                }
                self.has_escaped_plain |= has_escapes;
            }
            None => {
                self.plain.push(false);
                if self.collect_widths {
                    self.widths.push(0);
                }
            }
        }
    }
}

/// Byte offsets of each line's content, its division-fast-path flag and (when
/// needed) its visible width, matching `str::lines()`.
///
/// Each `\n` ends the line that precedes it, a segment after the last newline
/// is a line only when the text does not end with one (the trailing
/// terminator is final, `""` has no lines at all). The `\n` and any `\r`
/// before it stay outside the line and are stripped by [`super::TxtView::line`].
///
/// The width vec is kept only when a plain line contains zero-width escapes.
/// Otherwise every plain line's width is its byte length and storing it would
/// be redundant.
pub(super) fn index_lines(text: &str) -> LineIndex {
    let bytes = text.as_bytes();
    // Widths are only needed when the document contains an escape byte. A
    // pure-ASCII document keeps each plain line's width implicit (its byte
    // length) and allocates nothing for the per-line widths.
    let collect_widths = bytes.contains(&0x1b);
    let mut starts = Vec::new();
    let mut builder = LineBuilder::new(collect_widths);
    let mut start = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            starts.push(start);
            // `line()` strips the `\n` and a `\r` directly before it, so a
            // CRLF terminator does not make the line complex
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            builder.push(&text[start..end]);
            start = i + 1;
        }
    }
    if !bytes.is_empty() && bytes[bytes.len() - 1] != b'\n' {
        starts.push(start);
        // The final unterminated line keeps a trailing `\r`, exactly as
        // `line()` does, so it is classified as complex
        builder.push(&text[start..]);
    }
    LineIndex {
        starts,
        plain: builder.plain,
        widths: builder.has_escaped_plain.then_some(builder.widths),
    }
}

/// The `i`-th line as the slice [`super::TxtView::line`] returns: the content
/// between line terminators, without the final `\n` and without a `\r` that
/// introduces it. Shared by the viewer and the facet profiler so both see the
/// same bytes.
pub(super) fn line_slice<'a>(text: &'a str, bytes: &[u8], starts: &[usize], i: usize) -> &'a str {
    let start = starts[i];
    let raw_end = starts.get(i + 1).copied().unwrap_or(text.len());
    let mut end = raw_end;
    if end > start && bytes[end - 1] == b'\n' {
        end -= 1;
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
    }
    &text[start..end]
}
