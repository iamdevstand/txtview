mod layout;
#[cfg(test)]
mod layout_tests;
mod navigation;
mod render;
mod run;

use std::borrow::Cow;
use std::fmt;

use crate::TxtViewConfig;

use crossterm::terminal;
use layout::{LayoutGeometry, LineLayout};

/// A terminal text viewer.
///
/// Wrap any text with [`TxtView::new`], optionally tweak it with
/// [`TxtView::with_config`], and show it with [`TxtView::run`]:
///
/// ```
/// use txtview::{TxtView, TxtViewConfig};
///
/// let viewer = TxtView::new("hello world")
///     .with_config(TxtViewConfig::default());
/// ```
///
/// ANSI styling is preserved: SGR color, style codes and OSC8 hyperlinks
/// pass through, and the active style is re-emitted compactly when a styled
/// line wraps. Control bytes and other escape sequences (tabs are expanded
/// to spaces at their column stops) are shown as visible caret notation.
/// See [`TxtViewConfig`] for the available display options.
#[derive(Clone)]
pub struct TxtView {
    /// The original input text, kept so lines can be borrowed from one buffer.
    text: String,
    /// Byte offsets of each logical line's start, indexed per `str::lines()`.
    line_starts: Vec<usize>,
    /// Whether each line is eligible for the O(1) division fast path: pure
    /// printable ASCII or printable ASCII interleaved only with zero-width SGR
    /// and OSC8 escapes. Such a line is one column per printable byte, so its
    /// wrapped row count is a division instead of a measured grapheme scan.
    /// Built alongside `line_starts` in the same pass over the document.
    plain_lines: Vec<bool>,
    /// The visible width of each plain line, present only when at least one
    /// plain line contains zero-width escapes (so its width is no longer its
    /// byte length). `None` for a document whose plain lines are all pure ASCII,
    /// where `line(i).len()` is the width and no per-line widths are stored.
    plain_widths: Option<Vec<u32>>,
    /// Whether every source line is on the division fast path. A single complex
    /// line lowers the size at which row measurement switches to threads.
    all_plain: bool,
    /// The wrapped-row layout: each source line's first display row and row
    /// count. Only this index is kept, the display strings themselves are
    /// materialized on demand while a frame draws, so the whole re-wrapped
    /// document is never held in memory.
    row_layout: Vec<LineLayout>,
    /// The first display row shown, the scroll offset.
    offset: usize,
    /// The largest usable `offset` for the current layout.
    max_offset: usize,
    /// The display options in effect.
    config: TxtViewConfig,
    /// Where a live scrollbar drag grabbed the thumb, `Some` while dragging.
    drag_grab_position: Option<usize>,
    /// Whether the document qualifies for a scrollbar: set from
    /// `config.show_scrollbar` and kept only while the document overflows
    /// the viewport and the track can host a moving thumb. The column is
    /// reserved only when this is also affordable, so `scrollbar_active`
    /// can be true without a column being reserved.
    scrollbar_active: bool,
    /// The geometry the `display` rows were wrapped for, `None` before the
    /// first layout.
    display_geometry: Option<LayoutGeometry>,
    /// Cached terminal size, refreshed once per frame in `refresh_bounds` or
    /// handed straight in through `refresh_bounds_at` on a resize
    cell_size: (u16, u16),
}

impl fmt::Debug for TxtView {
    /// Describe the viewer without dumping its contents: the document can be
    /// huge. Counts, the scroll state, the scrollbar activity and the
    /// configuration are shown. The wrapped rows are materialized on demand
    /// and never dumped here.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TxtView")
            .field("line_count", &self.line_starts.len())
            .field("display_rows", &self.display_len())
            .field("offset", &self.offset)
            .field("max_offset", &self.max_offset)
            .field("scrollbar_active", &self.scrollbar_active)
            .field("config", &self.config)
            .finish()
    }
}

impl TxtView {
    /// Create a viewer for the given text.
    ///
    /// The text is split into lines. Blank lines are preserved and a single
    /// trailing newline is ignored. Both borrowed and owned text are
    /// accepted. The text is copied so the viewer owns its document and can
    /// outlive the input. Owned text that no longer needs to be used can be
    /// taken over without the copy via `TxtView::from`.
    ///
    /// ```
    /// use txtview::TxtView;
    ///
    /// let viewer = TxtView::new("line one\nline two");
    /// assert_eq!(viewer.line_count(), 2);
    ///
    /// let owned = String::from("line one\nline two");
    /// let viewer = TxtView::new(owned);
    /// assert_eq!(viewer.line_count(), 2);
    /// ```
    pub fn new(input: impl AsRef<str>) -> Self {
        Self::from_text(input.as_ref().to_owned())
    }

    fn from_text(text: String) -> Self {
        let index = index_lines(&text);
        let all_plain = index.plain.iter().all(|&plain| plain);
        let mut view = TxtView {
            text,
            line_starts: index.starts,
            plain_lines: index.plain,
            plain_widths: index.widths,
            all_plain,
            row_layout: Vec::new(),
            offset: 0,
            max_offset: 0,
            config: TxtViewConfig::default(),
            drag_grab_position: None,
            scrollbar_active: false,
            display_geometry: None,
            cell_size: Self::query_size(),
        };
        view.refresh_bounds();
        view
    }

    /// Apply configuration and reconcile the display layout (re-wrapping
    /// only when the geometry or overflow state changes).
    ///
    /// Consumes the viewer and returns it so callers can chain:
    ///
    /// ```
    /// use txtview::{TxtView, TxtViewConfig};
    ///
    /// let viewer = TxtView::new("hello")
    ///     .with_config(TxtViewConfig {
    ///         show_line_numbers: true,
    ///         ..TxtViewConfig::default()
    ///     });
    /// ```
    #[must_use]
    pub fn with_config(mut self, config: TxtViewConfig) -> Self {
        self.config = config;
        self.refresh_bounds();
        self
    }

    /// The number of logical lines in the input.
    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// An iterator over the document's lines, matching `str::lines()`.
    ///
    /// Each line is a borrowed slice of the document without its line
    /// terminator, so CRLF input iterates identically to how `str::lines()`
    /// split it. Lines are served from the byte-offset index built at
    /// construction: no re-scan of the buffer, no per-line allocation. It is
    /// exact-size, since the line count is known at construction.
    ///
    /// ```
    /// use txtview::TxtView;
    ///
    /// let viewer = TxtView::new("line one\nline two\r\nline three");
    /// assert_eq!(
    ///     viewer.lines().collect::<Vec<_>>(),
    ///     ["line one", "line two", "line three"]
    /// );
    ///
    /// assert!(TxtView::new("").lines().next().is_none());
    /// ```
    pub fn lines(&self) -> impl ExactSizeIterator<Item = &str> + '_ {
        (0..self.line_starts.len()).map(move |i| self.line(i))
    }

    /// The `i`-th line as a borrowed slice of the single text buffer.
    ///
    /// The slice is the content between line terminators: without the final
    /// newline and without a `\r` that introduces it, so CRLF input renders
    /// identically to how `str::lines()` split it. There is no per-line
    /// allocation, callers that need one can copy the slice themselves.
    fn line(&self, i: usize) -> &str {
        let start = self.line_starts[i];
        let raw_end = self
            .line_starts
            .get(i + 1)
            .copied()
            .unwrap_or(self.text.len());
        let bytes = self.text.as_bytes();
        let mut end = raw_end;
        if end > start && bytes[end - 1] == b'\n' {
            end -= 1;
            if end > start && bytes[end - 1] == b'\r' {
                end -= 1;
            }
        }
        &self.text[start..end]
    }

    /// Returns a reference to the current configuration of this [`TxtView`].
    ///
    /// Use it to inspect the active settings or to build a modified config
    /// and apply it via [`TxtView::with_config`].
    ///
    /// ```
    /// use txtview::{TxtView, TxtViewConfig};
    ///
    /// let viewer = TxtView::new("hello");
    /// let config = viewer.config();
    /// assert!(!config.show_line_numbers);
    /// ```
    pub fn config(&self) -> &TxtViewConfig {
        &self.config
    }

    fn query_size() -> (u16, u16) {
        terminal::size().unwrap_or((80, 24))
    }
}

impl From<String> for TxtView {
    /// A viewer that takes the given text over: the [`String`]'s buffer is
    /// moved into the viewer without a copy.
    ///
    /// Borrowed text should go through [`TxtView::new`], which copies it so the
    /// viewer can outlive the input.
    ///
    /// ```
    /// use txtview::TxtView;
    ///
    /// let owned = String::from("line one\nline two");
    /// let viewer = TxtView::from(owned);
    /// assert_eq!(viewer.line_count(), 2);
    /// ```
    fn from(text: String) -> Self {
        TxtView::from_text(text)
    }
}

impl From<Cow<'_, str>> for TxtView {
    /// A viewer that takes the given text over: an owned [`Cow::Owned`] buffer
    /// is moved into the viewer without a copy, a borrowed [`Cow::Borrowed`]
    /// slice is copied.
    ///
    /// ```
    /// use std::borrow::Cow;
    /// use txtview::TxtView;
    ///
    /// let viewer = TxtView::from(Cow::Owned(String::from("line one\nline two")));
    /// assert_eq!(viewer.line_count(), 2);
    ///
    /// let viewer = TxtView::from(Cow::Borrowed("line one\nline two"));
    /// assert_eq!(viewer.line_count(), 2);
    /// ```
    fn from(input: Cow<'_, str>) -> Self {
        TxtView::from(String::from(input))
    }
}

impl AsRef<str> for TxtView {
    /// The document's text as a slice.
    ///
    /// ```
    /// use txtview::TxtView;
    ///
    /// let viewer = TxtView::new("line one\nline two");
    /// assert_eq!(viewer.as_ref(), "line one\nline two");
    /// ```
    fn as_ref(&self) -> &str {
        &self.text
    }
}

/// A source line's start offset, whether it lines up with the O(1) division
/// fast path and the optional per-line visible widths that fast path needs.
struct LineIndex {
    starts: Vec<usize>,
    plain: Vec<bool>,
    widths: Option<Vec<u32>>,
}

/// Record one line's classification into the parallel `plain` / `widths` vecs.
///
/// A plain line pushes its visible width (equal to its byte length for pure
/// ASCII, smaller when it contains zero-width escapes). A complex line pushes
/// `false` plus a placeholder width it never reads. Widths are only collected
/// when the document contains an escape byte, so a pure-ASCII document keeps
/// them implicit and allocates nothing.
fn push_classified(
    line: &str,
    plain: &mut Vec<bool>,
    widths: &mut Vec<u32>,
    collect_widths: bool,
    has_escaped_plain: &mut bool,
) {
    match crate::text::plain_visible_width(line) {
        Some((width, has_escapes)) => {
            plain.push(true);
            if collect_widths {
                widths.push(u32::try_from(width).unwrap_or(u32::MAX));
            }
            *has_escaped_plain |= has_escapes;
        }
        None => {
            plain.push(false);
            if collect_widths {
                widths.push(0);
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
/// before it stay outside the line and are stripped by [`TxtView::line`].
///
/// The width vec is kept only when a plain line contains zero-width escapes.
/// Otherwise every plain line's width is its byte length and storing it would
/// be redundant.
fn index_lines(text: &str) -> LineIndex {
    let bytes = text.as_bytes();
    // Widths are only needed when the document contains an escape byte. A
    // pure-ASCII document keeps each plain line's width implicit (its byte
    // length) and allocates nothing for the per-line widths.
    let collect_widths = bytes.contains(&0x1b);
    let mut starts = Vec::new();
    let mut plain = Vec::new();
    let mut widths = Vec::new();
    let mut has_escaped_plain = false;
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
            push_classified(
                &text[start..end],
                &mut plain,
                &mut widths,
                collect_widths,
                &mut has_escaped_plain,
            );
            start = i + 1;
        }
    }
    if !bytes.is_empty() && bytes[bytes.len() - 1] != b'\n' {
        starts.push(start);
        // The final unterminated line keeps a trailing `\r`, exactly as
        // `line()` does, so it is classified as complex
        push_classified(
            &text[start..],
            &mut plain,
            &mut widths,
            collect_widths,
            &mut has_escaped_plain,
        );
    }
    LineIndex {
        starts,
        plain,
        widths: has_escaped_plain.then_some(widths),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_reports_counts_instead_of_the_document() {
        let viewer = TxtView::new("alpha\nbeta\ngamma");
        let out = format!("{viewer:?}");
        assert!(
            out.contains("line_count: 3"),
            "must report the line count: {out}"
        );
        assert!(
            out.contains("display_rows:"),
            "must report the wrapped rows: {out}"
        );
        assert!(!out.contains("alpha"), "must not dump the document: {out}");
    }

    #[test]
    fn line_index_matches_str_lines() {
        let cases = [
            ("", vec![] as Vec<&str>),
            ("a", vec!["a"]),
            ("a\nb", vec!["a", "b"]),
            ("a\n", vec!["a"]),
            ("a\n\n", vec!["a", ""]),
            ("\n", vec![""]),
            ("\n\n", vec!["", ""]),
            ("a\n\nb", vec!["a", "", "b"]),
            ("a\r\nb", vec!["a", "b"]),
            ("a\rb", vec!["a\rb"]),
            ("a\r", vec!["a\r"]),
            ("\r\n", vec![""]),
            ("\r\r\n", vec!["\r"]),
            ("a\r\n\r\nb", vec!["a", "", "b"]),
            ("a\r\nb\n", vec!["a", "b"]),
        ];
        for (input, expected) in cases {
            let v = TxtView::new(input);
            let got: Vec<&str> = (0..v.line_count()).map(|i| v.line(i)).collect();
            assert_eq!(got, expected, "indexed lines for {input:?}");
            let reference: Vec<&str> = input.lines().collect();
            assert_eq!(got, reference, "must equal str::lines for {input:?}");
        }
    }
}

#[cfg(test)]
pub(crate) mod test_metrics {
    //! Counting of display rebuilds and wrap passes. Test-only, so the
    //! production struct carries no instrumentation. Each test gets its own
    //! thread, so a thread-local counter is per-test: exact equality
    //! assertions cannot observe other tests rebuilding.

    use std::cell::Cell;

    thread_local! {
        static REBUILDS: Cell<usize> = const { Cell::new(0) };
        static WRAPS: Cell<usize> = const { Cell::new(0) };
        static MATERIALIZED: Cell<usize> = const { Cell::new(0) };
        static HELP_WRAPS: Cell<usize> = const { Cell::new(0) };
        static FAIL_SPAWN: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn reset() {
        REBUILDS.with(|c| c.set(0));
        WRAPS.with(|c| c.set(0));
        MATERIALIZED.with(|c| c.set(0));
        HELP_WRAPS.with(|c| c.set(0));
        FAIL_SPAWN.with(|c| c.set(false));
    }

    pub(crate) fn bump_rebuild() {
        REBUILDS.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn bump_wrap() {
        WRAPS.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn bump_materialized() {
        MATERIALIZED.with(|c| c.set(c.get() + 1));
    }

    pub(crate) fn bump_help_wrap() {
        HELP_WRAPS.with(|c| c.set(c.get() + 1));
    }

    /// Make the next parallel layout spawn report failure, exercising the
    /// single-threaded fallback without needing a real thread limit.
    pub(crate) fn fail_next_spawn() {
        FAIL_SPAWN.with(|c| c.set(true));
    }

    pub(crate) fn take_spawn_failure() -> bool {
        FAIL_SPAWN.with(|c| c.replace(false))
    }

    pub(crate) fn rebuilds() -> usize {
        REBUILDS.with(Cell::get)
    }

    pub(crate) fn wraps() -> usize {
        WRAPS.with(Cell::get)
    }

    pub(crate) fn materialized() -> usize {
        MATERIALIZED.with(Cell::get)
    }

    pub(crate) fn help_wraps() -> usize {
        HELP_WRAPS.with(Cell::get)
    }
}
