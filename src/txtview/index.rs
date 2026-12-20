//! The document's line index and wrap-facet profile. It records where each
//! source line starts and whether it counts by division. It also records the
//! facet runs a width change counts the line from.
//!
//! Built once at construction and kept on the viewer, so a relayout never
//! re-scans the document. It only re-reads the stored per-line summaries. Lines
//! the summaries leave out keep the exact measured scan, so the row index is
//! unchanged whatever the profile covers.

use crate::text::{Facet, collect_facets};

use super::layout::{MAX_LAYOUT_WORKERS, PARALLEL_MIN_BYTES_COMPLEX, PARALLEL_MIN_LINES};

/// A source line's start offset, whether it lines up with the O(1) division
/// fast path and the optional per-line visible widths that fast path needs.
pub(super) struct LineIndex {
    pub(super) starts: Vec<usize>,
    pub(super) plain: Vec<bool>,
    pub(super) widths: Option<Vec<u32>>,
}

/// The wrap-facet profiles of the non-plain lines, stored so a width change
/// counts each such line from its stored runs instead of re-segmenting every
/// grapheme.
///
/// Facets are packed into one shared `facets` vec and sliced per line through
/// the `boundaries` table, so a document with many short complex lines carries
/// no per-line allocation. A plain line or a line whose facets were left out
/// to bound memory has an empty range (`boundaries[i] == boundaries[i + 1]`)
/// and falls back to the measured scan. The table holds `line_count + 1`
/// boundaries, so `boundaries[i]..boundaries[i + 1]` is line `i`. Boundaries are
/// `u32` indexes into `facets`. An undecodable or inconsistent range is treated
/// as unprofiled.
#[derive(Clone)]
pub(super) struct FacetProfile {
    pub(super) boundaries: Vec<u32>,
    facets: Vec<Facet>,
}

/// The most facets recorded for a single line before it is left on the measured
/// scan. A line with more distinct-width pieces than this is rare enough that
/// per-byte measurement for it beats the bookkeeping of a larger profile.
pub(super) const MAX_FACETS_PER_LINE: usize = 256;

/// The most facets recorded for the whole document, so a pathological file of
/// nothing but facet-dense lines cannot grow the profile without bound. Each
/// facet is 8 bytes, so this caps the profile at about 16 MiB. Past it, further
/// lines keep the measured scan.
const MAX_FACETS: usize = 2 * 1024 * 1024;

fn facet_boundary(value: usize) -> Option<u32> {
    u32::try_from(value).ok()
}

fn checked_facet_end(base: u32, end: u32) -> Option<u32> {
    base.checked_add(end)
}

impl FacetProfile {
    /// The stored facets of line `i` or `None` when the line was left off the
    /// profile. Its boundary range is empty or not representable and must be
    /// measured.
    pub(super) fn line_facets(&self, i: usize) -> Option<&[Facet]> {
        let start = usize::try_from(*self.boundaries.get(i)?).ok()?;
        let end = usize::try_from(*self.boundaries.get(i + 1)?).ok()?;
        if end < start || end > self.facets.len() {
            return None;
        }
        (end > start).then(|| &self.facets[start..end])
    }
}

/// Accumulates the per-line classification during [`index_lines`]: the `plain`
/// flag and, when the document has any escape byte, the per-line visible width.
///
/// A plain line is printable ASCII optionally interleaved only with zero-width
/// SGR and OSC8 escapes. Its visible width is one column per printable byte.
/// Every other line is a facet candidate, profiled separately by
/// [`build_facet_profile`]. Widths are only collected when the document
/// contains an escape byte, so a pure-ASCII document keeps them implicit and
/// allocates nothing.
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

/// Build the wrap-facet profile of the non-plain lines. It returns `None` when
/// there are none.
///
/// The profile allocates nothing for an all-plain document. Otherwise the lines
/// are split into groups across scoped worker threads. Each group produces its
/// own facet boundaries and facets. The groups are then concatenated in order
/// with a running base offset. A worker that cannot start falls the whole build
/// back to one thread, so a tight thread limit cannot fail a construction. Once
/// the total facet cap is reached a group stops profiling further lines. Its
/// per-group share of the cap can differ from the one-thread build, so which
/// late lines still fit may depend on the worker count. Every profiled line is
/// counted exactly regardless.
pub(super) fn build_facet_profile(
    text: &str,
    starts: &[usize],
    plain: &[bool],
) -> Option<FacetProfile> {
    let count = plain.len();
    if count == 0 || plain.iter().all(|&is_plain| is_plain) {
        return None;
    }
    let complex = plain.iter().filter(|&&is_plain| !is_plain).count();
    build_facet_profile_with(
        text,
        starts,
        plain,
        facet_workers(text.len(), count, complex),
    )
}

/// Build the profile with an explicit `workers` count, so the threaded path and
/// its single-thread fallback can be exercised without a large document.
fn build_facet_profile_with(
    text: &str,
    starts: &[usize],
    plain: &[bool],
    workers: usize,
) -> Option<FacetProfile> {
    let count = plain.len();
    if workers <= 1 {
        return assemble_facet_profile(build_facet_chunk(
            text, starts, plain, 0, count, MAX_FACETS,
        ));
    }
    let chunk = count.div_ceil(workers);
    let groups = count.div_ceil(chunk);
    let mut slots: Vec<Option<(Vec<u32>, Vec<Facet>)>> = (0..groups).map(|_| None).collect();
    let mut spawned = true;
    std::thread::scope(|scope| {
        for (group, slot) in slots.iter_mut().enumerate() {
            let base = group * chunk;
            let len = chunk.min(count - base);
            #[cfg(test)]
            if super::test_metrics::take_spawn_failure() {
                spawned = false;
                break;
            }
            let spawn = std::thread::Builder::new().spawn_scoped(scope, move || {
                *slot = Some(build_facet_chunk(
                    text, starts, plain, base, len, MAX_FACETS,
                ));
            });
            if spawn.is_err() {
                spawned = false;
                break;
            }
        }
    });
    if !spawned || slots.iter().any(|slot| slot.is_none()) {
        return assemble_facet_profile(build_facet_chunk(
            text, starts, plain, 0, count, MAX_FACETS,
        ));
    }
    let mut boundaries = Vec::with_capacity(count + 1);
    boundaries.push(0);
    let mut facets = Vec::new();
    for (ends, group_facets) in slots.into_iter().flatten() {
        let Some(base) = facet_boundary(facets.len()) else {
            return assemble_facet_profile(build_facet_chunk(
                text, starts, plain, 0, count, MAX_FACETS,
            ));
        };
        let valid = facet_boundary(group_facets.len()).is_some()
            && facets.len() + group_facets.len() <= MAX_FACETS
            && ends
                .iter()
                .all(|&end| checked_facet_end(base, end).is_some());
        if !valid {
            return assemble_facet_profile(build_facet_chunk(
                text, starts, plain, 0, count, MAX_FACETS,
            ));
        }
        boundaries.extend(ends.into_iter().map(|end| base + end));
        facets.extend(group_facets);
    }
    if facets.is_empty() || boundaries.len() != count + 1 {
        return None;
    }
    Some(FacetProfile { boundaries, facets })
}

/// Turn one chunk's `(boundaries, facets)` into a profile. It returns `None`
/// when the chunk recorded no facets and every line stayed on the measured scan.
fn assemble_facet_profile((ends, facets): (Vec<u32>, Vec<Facet>)) -> Option<FacetProfile> {
    if facets.is_empty() || facet_boundary(facets.len()).is_none() {
        return None;
    }
    let mut boundaries = Vec::with_capacity(ends.len() + 1);
    boundaries.push(0);
    boundaries.extend(ends);
    Some(FacetProfile { boundaries, facets })
}

/// Profile lines `base..base + len` of `plain` into `(boundaries, facets)`.
///
/// `boundaries` holds `len` facet offsets relative to the returned `facets`,
/// one per line in order, each the running facet count after that line, so line
/// `i` is the range from the previous boundary (or 0) to `boundaries[i]`. A
/// plain line, a line that needs more than [`MAX_FACETS_PER_LINE`] facets or a
/// line whose facets would push the chunk past `total_cap` records an empty
/// range and stays on the measured scan.
fn build_facet_chunk(
    text: &str,
    starts: &[usize],
    plain: &[bool],
    base: usize,
    len: usize,
    total_cap: usize,
) -> (Vec<u32>, Vec<Facet>) {
    let bytes = text.as_bytes();
    let mut boundaries = Vec::with_capacity(len);
    let mut facets: Vec<Facet> = Vec::new();
    let mut scratch: Vec<Facet> = Vec::new();
    for offset in 0..len {
        let i = base + offset;
        if !plain[i] && facets.len() < total_cap {
            let line = line_slice(text, bytes, starts, i);
            scratch.clear();
            let collected = collect_facets(line, &mut scratch, MAX_FACETS_PER_LINE);
            if collected && !scratch.is_empty() && facets.len() + scratch.len() <= total_cap {
                facets.extend_from_slice(&scratch);
            }
        }
        let Some(boundary) = facet_boundary(facets.len()) else {
            return (vec![0; len], Vec::new());
        };
        boundaries.push(boundary);
    }
    (boundaries, facets)
}

/// How many threads a facet build should use for a document of `bytes` bytes,
/// `lines` lines and `complex` non-plain lines. Collecting facets is the only
/// per-line work worth a thread, so a document with fewer than two complex
/// lines stays sequential whatever its size. The thread count never exceeds
/// the complex lines.
fn facet_workers(bytes: usize, lines: usize, complex: usize) -> usize {
    if lines < 2 || complex < 2 {
        return 1;
    }
    let eligible = lines >= PARALLEL_MIN_LINES || bytes >= PARALLEL_MIN_BYTES_COMPLEX;
    if !eligible {
        return 1;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    cores.min(MAX_LAYOUT_WORKERS).min(complex)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txtview::test_metrics;

    #[test]
    fn facet_build_falls_back_when_a_worker_cannot_start() {
        // Complex lines so the profile is built, several of them so an explicit
        // worker count actually splits into groups.
        let mut text = String::new();
        for i in 0..4 {
            text.push_str(&format!("row {i}\t中🦀 mix {}\n", "x".repeat(40)));
        }
        let index = index_lines(&text);
        let sequential = build_facet_profile_with(&text, &index.starts, &index.plain, 1)
            .expect("complex lines produce a profile");
        let threaded = build_facet_profile_with(&text, &index.starts, &index.plain, 4)
            .expect("the threaded build produces a profile");
        assert_eq!(threaded.boundaries, sequential.boundaries);
        assert_eq!(threaded.facets, sequential.facets);

        test_metrics::fail_next_spawn();
        let fallback = build_facet_profile_with(&text, &index.starts, &index.plain, 4)
            .expect("a failed spawn still produces a profile");
        assert_eq!(
            fallback.boundaries, sequential.boundaries,
            "a worker that cannot start must fall back to one thread"
        );
        assert_eq!(fallback.facets, sequential.facets);
    }

    #[test]
    fn facet_workers_gates_on_the_complex_line_count() {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        // Fewer than two complex lines never parallelizes, whatever the size,
        // and the thread count never exceeds the complex lines.
        assert_eq!(facet_workers(usize::MAX, 100, 0), 1);
        assert_eq!(facet_workers(usize::MAX, 100, 1), 1);
        assert_eq!(facet_workers(0, 1, 100), 1);
        assert_eq!(facet_workers(0, 100, 100), 1);
        assert_eq!(
            facet_workers(usize::MAX, 100, 100),
            cores.min(MAX_LAYOUT_WORKERS).min(100)
        );
        assert_eq!(facet_workers(usize::MAX, 100, 2), 2);
    }

    #[test]
    fn invalid_facet_boundaries_fall_back_to_measured() {
        let profile = FacetProfile {
            boundaries: vec![0, u32::MAX],
            facets: vec![Facet { width: 1, count: 1 }],
        };
        assert_eq!(profile.line_facets(0), None);

        let profile = FacetProfile {
            boundaries: vec![1, 0],
            facets: vec![Facet { width: 1, count: 1 }],
        };
        assert_eq!(profile.line_facets(0), None);
    }
}
