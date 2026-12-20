//! Display layout: terminal/viewport geometry, scrolling bounds and the
//! row-count index of the wrapped display rows.

use super::TxtView;
use crate::components::HelpBar;
use crate::components::scrollbar::ScrollGeometry;
use crate::text::{WrappedLine, faceted_rows, wrap_line_ansi_count};

/// A pass with at least this many lines always parallelizes. It walks every
/// line and a plain line costs one division regardless of its length, so the
/// line count, not the byte size, predicts the work.
pub(super) const PARALLEL_MIN_LINES: usize = 90 * 1024;

/// Few-but-large complex lines are worth threading once the grapheme scan has
/// this many bytes to chew through, even below the line floor.
pub(super) const PARALLEL_MIN_BYTES_COMPLEX: usize = 1 << 20;

/// The most threads a layout pass uses, so a many-core machine does not pay for
/// threads the memory-bound scan cannot use.
pub(super) const MAX_LAYOUT_WORKERS: usize = 8;

/// The decimal digit count of `n`, allocation-free. `decimals(0)` is `1`,
/// so a zero value still counts a digit.
pub(super) fn decimals(n: usize) -> usize {
    if n == 0 { 1 } else { n.ilog10() as usize + 1 }
}

/// The geometry the wrapped display is produced from: the columns available
/// to the text and the width of the line-number prefix. Carried as a named
/// struct so the two values cannot be swapped in a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LayoutGeometry {
    avail: usize,
    prefix_width: usize,
}

/// A source line's share of the wrapped display: the display row its first
/// chunk starts at and how many wrapped rows it produces. The whole document
/// is carried as this (offset, count) index instead of the wrapped strings,
/// so the viewer can skip every row that is not on screen.
///
/// `u32` keeps the index at 8 bytes per source line (half of two `usize`s on
/// 64-bit). Display-row counts above `u32::MAX` are saturated, which is far
/// beyond any document the viewer can hold in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineLayout {
    pub(super) first_row: u32,
    pub(super) rows: u32,
}

/// Chain per-line row counts into absolute display rows, saturating the running
/// total so the dense index cannot overflow. The counts must already be filled.
pub(super) fn chain_rows(layout: &mut [LineLayout]) {
    let mut first_row = 0u32;
    for entry in layout {
        #[cfg(test)]
        {
            super::test_metrics::bump_wrap();
        }
        entry.first_row = first_row;
        first_row = first_row.saturating_add(entry.rows);
    }
}

impl TxtView {
    /// The viewport width, clamped to the terminal the way the height is, so
    /// a configured width wider than the terminal cannot push writes past its
    /// edge. A fixed width of 0 is lifted to 1, so `Some(0)` shows one column
    /// instead of silently rendering nothing.
    fn resolved_width(&self) -> u16 {
        let cols = self.cell_size.0;
        match self.config.viewport_width {
            Some(w) => w.max(1).min(cols),
            None => cols,
        }
    }

    pub(super) fn resolved_height(&self) -> u16 {
        let rows = self.cell_size.1;
        match self.config.viewport_height {
            Some(h) => h.max(1).min(rows),
            None => rows,
        }
    }

    /// The height the help bar takes when pinned to the bottom of the
    /// viewport or zero when it hides itself. The bar measures its wrapped
    /// rows with the allocation-free count, so a frame can ask for this as
    /// often as it likes without building them.
    fn help_height(&self) -> u16 {
        if !self.config.show_help_bar {
            return 0;
        }
        HelpBar::help(self.content_cols()).height(self.resolved_height())
    }

    /// The columns the viewport spans: the resolved width, before the
    /// scrollbar column is carved out of the content's text.
    pub(super) fn content_cols(&self) -> u16 {
        self.resolved_width()
    }

    /// The rows the content owns once the help bar takes its footprint.
    pub(super) fn visible_rows(&self) -> u16 {
        // `resolved_height` and `help_height` are both u16, so the whole
        // geometry here stays in u16 and can never need a truncating
        // conversion
        self.resolved_height()
            .saturating_sub(self.help_height())
            .max(1)
    }

    /// The width of the line-number prefix column, zero when line numbers
    /// are off.
    fn prefix_width(&self) -> usize {
        if self.config.show_line_numbers {
            decimals(self.line_count()) + 3
        } else {
            0
        }
    }

    /// Whether the scrollbar column is reserved in the current geometry.
    ///
    /// A scrollbar only appears when it leaves the text at least three
    /// columns: on a one- or two-column viewport (or under a wide
    /// line-number prefix) the track would claim nearly every cell and
    /// leave Content nothing to paint, contradicting the canvas guarantee
    /// that content can never be squeezed away entirely.
    /// When this is false both the wrap geometry and the scrollbar
    /// placement drop the column, so they always agree.
    fn scrollbar_reserved(&self) -> bool {
        self.config.show_scrollbar
            && self.scrollbar_active
            && usize::from(self.content_cols()).saturating_sub(self.prefix_width()) >= 3
    }

    fn layout_geometry(&self) -> LayoutGeometry {
        let cols = usize::from(self.content_cols().max(1));
        let scrollbar_width = usize::from(self.scrollbar_reserved());
        let prefix_width = self.prefix_width();
        let avail = cols
            .saturating_sub(prefix_width)
            .saturating_sub(scrollbar_width)
            .max(1);
        LayoutGeometry {
            avail,
            prefix_width,
        }
    }

    /// The wrapped row count of source line `i`, saturated to `u32` so the
    /// layout index stays compact. Plain lines are one column per printable
    /// byte, so their count is a division. Profiled lines count from their
    /// facets. The rest are measured.
    fn row_count(&self, i: usize, geometry: LayoutGeometry) -> u32 {
        let line = self.line(i);
        let rows = if line.is_empty() {
            1
        } else if self.plain_lines[i] {
            // The visible width is either the byte length (pure ASCII) or the
            // stored count when zero-width escapes are present. Either way the
            // row count is a division, never a grapheme scan.
            let width = match &self.plain_widths {
                Some(widths) => usize::try_from(widths[i]).unwrap_or(usize::MAX),
                None => line.len(),
            };
            width.div_ceil(geometry.avail).max(1)
        } else if let Some(facets) = self
            .facet_profile
            .as_ref()
            .and_then(|profile| profile.line_facets(i))
        {
            // A profiled line is counted from its stored runs: a division per
            // run and a stop advance per tab, instead of re-measuring every
            // grapheme on each width change.
            faceted_rows(facets, geometry.avail, geometry.prefix_width)
        } else {
            wrap_line_ansi_count(line, geometry.avail, geometry.prefix_width)
        };
        u32::try_from(rows).unwrap_or(u32::MAX)
    }

    /// Fill each entry's `rows` count, splitting the lines across `workers`
    /// scoped threads when there is more than one. Each worker owns a
    /// contiguous slice of `layout`, so the writes never overlap and the result
    /// is identical for any worker count. `workers` is explicit so tests can
    /// force the threaded path regardless of document size. Lines are split by
    /// count, not by byte length, so a document dominated by one very long line
    /// is measured mostly on one worker (a single line is one unit here). If a
    /// worker cannot start, the whole pass is redone on this thread so a tight
    /// thread limit cannot panic a rebuild.
    pub(super) fn fill_rows(
        &self,
        geometry: LayoutGeometry,
        layout: &mut [LineLayout],
        workers: usize,
    ) {
        let workers = workers.min(MAX_LAYOUT_WORKERS).min(layout.len()).max(1);
        if workers == 1 {
            self.fill_rows_sequential(geometry, layout);
            return;
        }
        let chunk = layout.len().div_ceil(workers);
        let mut spawned = true;
        std::thread::scope(|scope| {
            for (group, slice) in layout.chunks_mut(chunk).enumerate() {
                let base = group * chunk;
                if self.spawn_chunk(scope, base, slice, geometry).is_err() {
                    spawned = false;
                    break;
                }
            }
        });
        if !spawned {
            // Some spawns may already be running, but the scope has joined
            // them. Redo the pass inline so every row count is filled.
            self.fill_rows_sequential(geometry, layout);
        }
    }

    /// The single-threaded fill used for small documents and as the fallback
    /// when a worker thread cannot start.
    fn fill_rows_sequential(&self, geometry: LayoutGeometry, layout: &mut [LineLayout]) {
        for (i, entry) in layout.iter_mut().enumerate() {
            entry.rows = self.row_count(i, geometry);
        }
    }

    /// Spawn one worker that fills `slice`'s row counts, indexing from `base`.
    /// Returning the OS error lets `fill_rows` fall back instead of panicking.
    fn spawn_chunk<'scope, 'env>(
        &'scope self,
        scope: &'scope std::thread::Scope<'scope, 'env>,
        base: usize,
        slice: &'scope mut [LineLayout],
        geometry: LayoutGeometry,
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if super::test_metrics::take_spawn_failure() {
            return Err(std::io::Error::other("simulated spawn failure"));
        }
        std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                for (offset, entry) in slice.iter_mut().enumerate() {
                    entry.rows = self.row_count(base + offset, geometry);
                }
            })
            .map(|_| ())
    }

    /// How many threads a layout pass should use for `lines` source lines.
    /// Small documents stay on one thread. A pass with many lines parallelizes
    /// because it walks every line and a complex document also crosses over
    /// once its bytes are enough to justify the grapheme scan.
    pub(super) fn layout_workers(&self, lines: usize) -> usize {
        Self::workers_for(self.text.len(), lines, self.all_cheap)
    }

    /// The worker count for a document of `bytes` bytes and `lines` lines.
    /// Split out so the gating can be tested without allocating huge documents.
    pub(super) fn workers_for(bytes: usize, lines: usize, all_cheap: bool) -> usize {
        if lines < 2 {
            return 1;
        }
        let eligible =
            lines >= PARALLEL_MIN_LINES || (!all_cheap && bytes >= PARALLEL_MIN_BYTES_COMPLEX);
        if !eligible {
            return 1;
        }
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        cores.min(MAX_LAYOUT_WORKERS).min(lines)
    }

    /// Index each source line's wrapped display rows as (first row, row count)
    /// pairs into `layout`, reusing its allocation. A plain line (printable
    /// ASCII, optionally interleaved with zero-width SGR/OSC8 escapes) is
    /// counted by division (one column per printable byte). A profiled line is
    /// counted from its stored facets. Everything else is measured with
    /// [`wrap_line_ansi_count`] instead of building any row strings. The counts
    /// are filled in parallel and then chained into absolute display rows in one
    /// pass, so the running total is identical no
    /// matter the worker count. Empty lines still account for one blank row,
    /// exactly as the pre-index display did.
    fn build_row_layout(&self, geometry: LayoutGeometry, layout: &mut Vec<LineLayout>) {
        let count = self.line_count();
        layout.resize(
            count,
            LineLayout {
                first_row: 0,
                rows: 0,
            },
        );
        debug_assert!(
            self.plain_widths
                .as_ref()
                .is_none_or(|widths| widths.len() == count),
            "plain_widths must hold one entry per line"
        );
        debug_assert!(
            self.facet_profile
                .as_ref()
                .is_none_or(|profile| profile.boundaries.len() == count + 1),
            "the facet profile must hold one boundary per line edge"
        );
        self.fill_rows(geometry, layout, self.layout_workers(count));
        chain_rows(layout);
    }

    /// The number of wrapped rows in the current layout: the whole document,
    /// not just the visible window.
    pub(super) fn display_len(&self) -> usize {
        self.row_layout.last().map_or(0, |entry| {
            usize::try_from(entry.first_row)
                .unwrap_or(usize::MAX)
                .saturating_add(usize::try_from(entry.rows).unwrap_or(usize::MAX))
        })
    }

    /// Materialize one display row: scan only the source line the row falls
    /// in and prefix it, so a frame wraps exactly the rows it shows, the scan
    /// skips every row before the target without building any of them, so a
    /// deep row of a long line costs one row build at the cost of measuring
    /// the rows it skips, never a whole-line wrap. `None` past the document's
    /// last row.
    pub(super) fn display_row(&self, row: usize) -> Option<String> {
        #[cfg(test)]
        {
            super::test_metrics::bump_materialized();
        }
        let geometry = self.display_geometry?;
        let row = u32::try_from(row).ok()?;
        let index = self
            .row_layout
            .partition_point(|entry| entry.first_row <= row);
        let entry = self.row_layout.get(index.wrapping_sub(1))?;
        let chunk_index = row.checked_sub(entry.first_row)? as usize;
        if chunk_index >= usize::try_from(entry.rows).unwrap_or(usize::MAX) {
            return None;
        }
        let line_index = index - 1;
        let line = self.line(line_index);
        // Empty lines produced one prefix-only row during the index build,
        // mirroring the old display
        if line.is_empty() {
            return Some(self.line_prefix(line_index, 0));
        }
        let mut row_text = self.line_prefix(line_index, chunk_index);
        let mut scan = WrappedLine::new(line, geometry.avail, geometry.prefix_width);
        let mut chunk = String::new();
        // A row inside the indexed count must always be reachable. If the
        // count and the materializer ever disagree, paint nothing rather than
        // the wrong row.
        if scan.skip_to(chunk_index) != chunk_index || !scan.next(&mut chunk) {
            return None;
        }
        row_text.push_str(&chunk);
        Some(row_text)
    }

    /// Rebuild the row-count index into `row_layout`, deciding scrollbar
    /// presence from the layout itself.
    ///
    /// Reserves the scrollbar column before indexing, so an overflowing
    /// document (the common large-file case) is indexed exactly once. The
    /// column is released, and the document re-indexed at the full width,
    /// only when the layout shows no bar is needed, a cheap pass since a
    /// fitting document is small. The final layout always matches the final
    /// `scrollbar_active`, so the presence check needs no second pass.
    fn rebuild_display(&mut self) {
        #[cfg(test)]
        {
            super::test_metrics::bump_rebuild();
        }
        self.scrollbar_active = self.config.show_scrollbar;
        let geometry = self.layout_geometry();
        self.display_geometry = Some(geometry);
        self.wrap_once(geometry);
        if !ScrollGeometry::room_to_travel(self.display_len(), usize::from(self.visible_rows())) {
            self.scrollbar_active = false;
            let geometry = self.layout_geometry();
            self.display_geometry = Some(geometry);
            self.wrap_once(geometry);
        }
    }

    /// Lay out the row-count index from a geometry, reusing the previous
    /// `row_layout` allocation so a resize does not reallocate it.
    fn wrap_once(&mut self, geometry: LayoutGeometry) {
        let mut layout = std::mem::take(&mut self.row_layout);
        self.build_row_layout(geometry, &mut layout);
        self.row_layout = layout;
    }

    fn line_prefix(&self, line_index: usize, chunk_index: usize) -> String {
        if !self.config.show_line_numbers {
            return String::new();
        }
        let width = decimals(self.line_count());
        let label = if chunk_index == 0 {
            (line_index + 1).to_string()
        } else {
            "↳".to_string()
        };
        format!("{:>width$} │ ", label, width = width)
    }

    /// Reconcile the display model with the current configuration and the
    /// terminal size, querying the terminal itself.
    pub(super) fn refresh_bounds(&mut self) {
        self.refresh_bounds_at(Self::query_size());
    }

    /// Reconcile the display model with the current configuration and a given
    /// viewport size, so a resize event can hand its own reported size in
    /// without a fresh terminal query.
    ///
    /// Rebuilds the row-count index when the geometry changed (resize or
    /// config flip) or the overflow state drifted, then recomputes
    /// `max_offset` and clamps `offset`. The viewport size is taken as
    /// given, so no terminal query runs here. It runs before composing a
    /// frame and can be skipped between mouse events as long as nothing
    /// layout-affecting changed since the last draw.
    pub(super) fn refresh_bounds_at(&mut self, size: (u16, u16)) {
        self.cell_size = size;
        // The visible row count depends only on the viewport size and the
        // configuration, not on the row index, so measure it once and reuse it
        // for the overflow check and the scroll bounds
        let visible = self.visible_rows();
        let overflows = self.config.show_scrollbar
            && ScrollGeometry::room_to_travel(self.display_len(), usize::from(visible));
        if overflows != self.scrollbar_active
            || self.display_geometry != Some(self.layout_geometry())
        {
            self.rebuild_display();
        }
        self.max_offset = self.display_len().saturating_sub(usize::from(visible));
        self.clamp_offset();
    }

    fn clamp_offset(&mut self) {
        if self.offset > self.max_offset {
            self.offset = self.max_offset;
        }
    }

    /// The thumb geometry for a scrollbar spanning the content rows along its
    /// axis.
    ///
    /// The thumb is capped so it always keeps
    /// [`MIN_TRAVEL`](ScrollGeometry::MIN_TRAVEL) cells of the track free to
    /// travel: a document that barely overflows yields a thumb that gives up
    /// a little proportional accuracy rather than a solid block with no room
    /// to show position. Both the forward mapping (offset to top) and the
    /// inverse (top to offset) round to the nearest cell, so the thumb sits
    /// centered on the true fraction instead of always under-stepping it.
    ///
    /// Whether a bar exists is decided by [`TxtView::scrollbar_reserved`]
    /// alone: the scrollbar is composed exactly when the flag is set and the
    /// text keeps at least three columns, and
    /// [`TxtView::refresh_bounds`] keeps the flag equal to "the document
    /// overflows the viewport AND the track can host a moving thumb", so the
    /// wrap-time decision and the canvas agree about the bar's presence. The
    /// guard is belt-and-braces against a transiently inconsistent frame: it
    /// returns `None`, and `compose` then draws no bar for one frame instead
    /// of faulting.
    pub(super) fn scroll_geometry(&self) -> Option<ScrollGeometry> {
        if !self.scrollbar_reserved() {
            return None;
        }
        let visible = usize::from(self.visible_rows());
        debug_assert!(
            self.max_offset > 0,
            "a reserved bar must have a scroll range"
        );
        let travel = self.max_offset.max(1);
        let total = self.display_len().max(1);

        let max = visible
            .saturating_sub(ScrollGeometry::MIN_TRAVEL)
            .max(ScrollGeometry::MIN_THUMB);
        let size = (visible * visible / total)
            .max(ScrollGeometry::MIN_THUMB)
            .min(max);
        let thumb_travel = visible - size;
        // The offset is clamped to `max_offset`, which is `travel`, so the
        // rounded proportion can never land past `thumb_travel`: no extra
        // clamp is needed
        let top = self
            .offset
            .saturating_mul(thumb_travel)
            .saturating_add(travel / 2)
            / travel;
        Some(ScrollGeometry { top, size, visible })
    }
}
