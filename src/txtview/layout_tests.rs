//! The layout module's test suite, split into this file because it outgrew
//! `layout.rs`.

use crate::TxtViewConfig;

use super::TxtView;
use super::layout::{
    LineLayout, MAX_LAYOUT_WORKERS, PARALLEL_MIN_BYTES_COMPLEX, PARALLEL_MIN_LINES, chain_rows,
    decimals,
};
use super::test_metrics::{fail_next_spawn, help_wraps, materialized, rebuilds, reset, wraps};
use crate::surface::Gesture;
use crate::text::{Facet, collect_facets, faceted_rows};

#[test]
fn decimals_matches_to_string_len() {
    for n in [0, 1, 9, 10, 99, 100, 1_000, 12_345, usize::MAX] {
        assert_eq!(decimals(n), n.to_string().len(), "digit count of {n}");
    }
}

/// The whole wrapped document as the old `display` produced it, so the
/// existing assertions still pin row-for-row output while the viewer itself
/// only materializes rows on demand.
fn all_display_rows(v: &TxtView) -> Vec<String> {
    (0..v.display_len())
        .filter_map(|row| v.display_row(row))
        .collect()
}

fn viewer(input: &str, width: u16) -> TxtView {
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: false,
        viewport_width: Some(width),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    TxtView::new(input).with_config(config)
}

fn scrolling_viewer(n: usize) -> TxtView {
    let text = (0..n)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let config = TxtViewConfig {
        viewport_height: Some(10),
        viewport_width: Some(80),
        show_help_bar: false,
        ..TxtViewConfig::default()
    };
    TxtView::new(&text).with_config(config)
}

const LINE_NUMBERS: TxtViewConfig = TxtViewConfig {
    show_help_bar: false,
    show_scrollbar: false,
    show_line_numbers: true,
    viewport_width: Some(8),
    viewport_height: Some(10),
};

#[test]
fn refresh_bounds_at_adopts_the_reported_size() {
    let mut v = viewer("abcdefghij\nkl", 10);
    assert_eq!(v.display_len(), 2, "two lines fit the 10-column width");

    v.refresh_bounds_at((4, 3));
    assert_eq!(
        v.cell_size,
        (4, 3),
        "the handed size must replace the queried one"
    );
    assert_eq!(
        all_display_rows(&v),
        vec!["abcd", "efgh", "ij", "kl"],
        "the narrower width must rewrap the layout against the handed size"
    );
}

#[test]
fn tab_wrapped_line_renders_correctly() {
    let v = viewer("a\tb", 8);
    assert_eq!(all_display_rows(&v), vec!["a\t", "b"]);
}

#[test]
fn display_single_row_per_line_when_fits() {
    let v = viewer("abc\ndef\nghi", 80);
    assert_eq!(all_display_rows(&v), vec!["abc", "def", "ghi"]);
}

#[test]
fn display_wraps_long_lines() {
    let v = viewer("abcdefghij", 4);
    assert_eq!(all_display_rows(&v), vec!["abcd", "efgh", "ij"]);
}

#[test]
fn display_preserves_empty_lines() {
    let v = viewer("a\n\nb", 10);
    assert_eq!(all_display_rows(&v), vec!["a", "", "b"]);
}

#[test]
fn display_adds_line_number_prefix() {
    let v = TxtView::new("abc\ndef").with_config(LINE_NUMBERS);
    assert_eq!(all_display_rows(&v), vec!["1 │ abc", "2 │ def"]);
}

#[test]
fn display_carries_prefix_to_wrapped_rows() {
    let v = TxtView::new("abcdefghijk").with_config(LINE_NUMBERS);
    assert_eq!(
        all_display_rows(&v),
        vec!["1 │ abcd", "↳ │ efgh", "↳ │ ijk"]
    );
}

#[test]
fn display_reserves_no_scrollbar_column_when_fits() {
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: true,
        viewport_width: Some(4),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new("abcdef").with_config(config);
    assert_eq!(all_display_rows(&v), vec!["abcd", "ef"]);
    assert_eq!(v.max_offset, 0);
}

#[test]
fn display_reserves_scrollbar_column_when_overflowing() {
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: true,
        viewport_width: Some(4),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let input = (0..11)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let v = TxtView::new(&input).with_config(config);
    assert!(v.max_offset > 0, "must actually overflow");
    let rows = all_display_rows(&v);
    assert!(
        rows.iter().all(|row| row.chars().count() <= 3),
        "scrollbar column must be reserved on overflow: {rows:?}"
    );
}

#[test]
fn scrollbar_column_released_when_config_turned_off() {
    let config = |show: bool| TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: show,
        viewport_width: Some(4),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let input = (0..11)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let v = TxtView::new(&input).with_config(config(true));
    let reserved = all_display_rows(&v);
    assert!(
        reserved.iter().all(|row| row.chars().count() <= 3),
        "scrollbar enabled + overflow must reserve: {reserved:?}"
    );
    let v = v.with_config(config(false));
    let released = all_display_rows(&v);
    assert!(
        released.iter().all(|row| row.chars().count() <= 4),
        "scrollbar off must release the column: {released:?}"
    );
}

#[test]
fn offset_only_scroll_skips_display_rebuild() {
    reset();
    let input = (0..100)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut v = viewer(&input, 10);
    let built = rebuilds();
    v.scroll_down(50);
    v.refresh_bounds();
    assert_eq!(rebuilds(), built, "scroll re-wrapped the whole document");
    assert_eq!(v.offset, 50);
}

#[test]
fn visible_rows_keep_the_whole_viewport_when_help_cannot_fit() {
    let config = TxtViewConfig {
        show_help_bar: true,
        show_scrollbar: false,
        viewport_width: Some(1),
        viewport_height: Some(24),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new("hello\nworld").with_config(config);
    assert_eq!(v.visible_rows(), 24);
}

#[test]
fn visible_rows_span_a_tiny_terminal_without_help() {
    let config = TxtViewConfig {
        show_help_bar: true,
        show_scrollbar: false,
        viewport_width: Some(80),
        viewport_height: Some(2),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new("hello\nworld").with_config(config);
    assert_eq!(v.visible_rows(), 2);
}

#[test]
fn visible_rows_unchanged_when_help_fits() {
    let config = TxtViewConfig {
        show_help_bar: true,
        show_scrollbar: false,
        viewport_width: Some(80),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new("hello\nworld").with_config(config);
    let wrapped = crate::text::wrap_line_ansi_count(crate::components::helpbar::HELP_TEXT, 80, 0);
    let help = 1 + wrapped;
    assert_eq!(usize::from(v.visible_rows()), 10 - help);
}

#[test]
fn width_change_rebuilds_display() {
    reset();
    let config = |w| TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: false,
        viewport_width: Some(w),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new("abcdefghij").with_config(config(10));
    let n = rebuilds();
    let v = v.with_config(config(5));
    assert!(rebuilds() > n, "width change must re-wrap");
    assert_eq!(all_display_rows(&v), vec!["abcde", "fghij"]);
}

#[test]
fn height_change_reuses_display() {
    reset();
    let config = |h| TxtViewConfig {
        show_help_bar: false,
        viewport_width: Some(80),
        viewport_height: Some(h),
        ..TxtViewConfig::default()
    };
    let input = (0..100)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut v = TxtView::new(input).with_config(config(10));
    let n = rebuilds();
    let m0 = v.max_offset;
    v = v.with_config(config(20));
    assert_eq!(rebuilds(), n, "height change must not re-wrap");
    assert!(v.max_offset < m0);
}

#[test]
fn display_counts_wide_chars_by_visual_width() {
    let v = viewer("ひらがなカタカナ", 8);
    assert_eq!(all_display_rows(&v), vec!["ひらがな", "カタカナ"]);
}

#[test]
fn display_keeps_ansi_codes_intact() {
    let v = viewer("\x1b[31m12345\x1b[0m", 3);
    assert_eq!(
        all_display_rows(&v),
        vec!["\x1b[31m123\x1b[0m", "\x1b[31m45\x1b[0m"]
    );
}

#[test]
fn scrollbar_skipped_when_everything_fits() {
    let v = scrolling_viewer(5);
    assert_eq!(v.max_offset, 0);
    assert!(
        v.scroll_geometry().is_none(),
        "no geometry must be produced when everything fits"
    );
}

#[test]
fn offset_from_thumb_top_is_monotonic_and_bounded() {
    let v = scrolling_viewer(100);
    let g = v.scroll_geometry().expect("scrollbar present");
    let travel = i64::try_from(g.visible - g.size).unwrap_or(i64::MAX);

    assert_eq!(g.offset_from_thumb_top(-5, v.max_offset), 0);
    assert_eq!(g.offset_from_thumb_top(0, v.max_offset), 0);
    assert_eq!(g.offset_from_thumb_top(travel, v.max_offset), v.max_offset);

    let mut prev = 0;
    for top in 0..=travel {
        let off = g.offset_from_thumb_top(top, v.max_offset);
        assert!(off >= prev, "not monotonic at top={top}");
        assert!(off <= v.max_offset, "exceeds max_offset at top={top}");
        prev = off;
    }
}

#[test]
fn dragging_keeps_thumb_on_mouse() {
    let mut v = scrolling_viewer(100);
    let visible = v.visible_rows() as usize;
    let g = v.scroll_geometry().unwrap();

    for mouse_y in 0..u16::try_from(visible).unwrap_or(0) {
        let off = g.offset_from_thumb_top(i64::from(mouse_y), v.max_offset);
        v.offset = off;
        let moved = v.scroll_geometry().unwrap();
        let travel = g.visible - g.size;
        let desired = usize::from(mouse_y).clamp(0, travel);
        assert_eq!(
            moved.top, desired,
            "thumb at {} dragged to {} for y={}",
            moved.top, desired, mouse_y
        );
    }
}

#[test]
fn non_divisible_geometry_keeps_thumb_bounded_and_near_mouse() {
    let mut v = scrolling_viewer(15);
    let visible = v.visible_rows() as usize;
    let g = v.scroll_geometry().expect("scrollbar present");
    let travel = g.visible - g.size;
    assert!(
        v.max_offset % travel.max(1) != 0,
        "the fixture must produce non-divisible geometry"
    );

    let mut prev = 0;
    for mouse_y in 0..u16::try_from(visible).unwrap_or(0) {
        let off = g.offset_from_thumb_top(i64::from(mouse_y), v.max_offset);
        v.offset = off;
        let moved = v.scroll_geometry().unwrap();
        let desired = usize::from(mouse_y).clamp(0, travel);
        assert!(
            moved.top.abs_diff(desired) <= 1,
            "page-flip drifts: thumb at {} dragged to {} for y={}",
            moved.top,
            desired,
            mouse_y
        );
        assert!(
            moved.top >= prev,
            "not monotonic at y={mouse_y}: {} then {}",
            prev,
            moved.top
        );
        assert!(
            moved.top <= travel,
            "thumb escaped the track at y={mouse_y}: {}",
            moved.top
        );
        prev = moved.top;
    }
}

#[test]
fn scrollbar_hidden_when_track_cannot_host_thumb_and_travel() {
    for height in [1, 2] {
        let config = TxtViewConfig {
            show_help_bar: false,
            show_scrollbar: true,
            viewport_width: Some(80),
            viewport_height: Some(height),
            ..TxtViewConfig::default()
        };
        let v = TxtView::new(scratch_lines(100)).with_config(config);
        assert!(
            !v.scrollbar_active,
            "a {height}-row viewport cannot host a thumb plus travel"
        );
        assert!(
            v.scroll_geometry().is_none(),
            "no geometry for a {height}-row viewport"
        );
    }
}

#[test]
fn thumb_capped_so_a_bare_overflow_keeps_travel_room() {
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: true,
        viewport_width: Some(80),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new(scratch_lines(11)).with_config(config.clone());
    let geometry = v
        .scroll_geometry()
        .expect("11 rows over 10 must stay usable");
    assert_eq!(
        geometry.visible - geometry.size,
        2,
        "the 11-over-10 thumb must give up cells to keep MIN_TRAVEL of travel"
    );

    let v = TxtView::new(scratch_lines(100)).with_config(config);
    let geometry = v
        .scroll_geometry()
        .expect("a tall document must keep the smallest thumb");
    assert_eq!(
        geometry.size, 1,
        "the cap must not touch normal sized thumbs"
    );
}

#[test]
fn overflow_reserves_column_only_after_one_wrap() {
    reset();
    let v = scrolling_viewer(100);
    assert!(v.scrollbar_active, "fixture must overflow");
    assert!(rebuilds() >= 1, "construction must have rebuilt");
    assert_eq!(
        wraps(),
        v.line_count() * rebuilds(),
        "an overflowing document must measure every line once per rebuild: the \
         scrollbar column is reserved before indexing, so no re-index is needed \
         to carve it out (measured {} lines over {} rebuilds)",
        wraps(),
        rebuilds(),
    );
}

#[test]
fn fitting_document_releases_the_reserved_column() {
    reset();
    let v = scrolling_viewer(5);
    assert!(
        !v.scrollbar_active,
        "a fitting document must not keep a bar"
    );
    assert_eq!(
        wraps(),
        v.line_count() * rebuilds() * 2,
        "the release re-index costs one extra line-measuring pass per rebuild, \
         on a document small enough that the reserved-width wrap only just fit"
    );
}

fn scratch_lines(n: usize) -> String {
    (0..n)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn scrollbar_column_released_when_height_makes_content_fit() {
    let input = (0..11)
        .map(|i| format!("{i:04}"))
        .collect::<Vec<_>>()
        .join("\n");
    let tall = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: true,
        viewport_width: Some(4),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let mut v = TxtView::new(&input).with_config(tall.clone());
    assert!(v.scrollbar_active, "11 rows must overflow 10");
    let reserved = all_display_rows(&v);
    assert!(
        reserved.iter().all(|row| row.chars().count() <= 3),
        "the scrollbar column must be reserved while it overflows: {reserved:?}"
    );

    let short = TxtViewConfig {
        viewport_height: Some(40),
        ..tall
    };
    v = v.with_config(short);
    v.refresh_bounds();
    assert!(
        !v.scrollbar_active,
        "once the content fits, the bar must go"
    );
    assert_eq!(v.max_offset, 0);
    assert_eq!(
        v.display_len(),
        11,
        "the freed column must stop the wrapping"
    );
    let released = all_display_rows(&v);
    assert!(
        released.iter().all(|row| row.chars().count() <= 4),
        "the freed column must be released: {released:?}"
    );
}

#[test]
fn row_layout_chains_rows_for_every_source_line() {
    let fixtures = [
        ("", 80u16),
        ("a", 4),
        ("abcdefghij", 4),
        ("a\n\nb", 10),
        ("abcdefghij\n\nabc", 4),
        ("\x1b[31m12345\x1b[0m", 3),
        ("ab\tcd", 4),
        ("abc\ndef\nghi", 80),
    ];
    for (input, width) in fixtures {
        let v = viewer(input, width);
        let mut first: usize = 0;
        for entry in &v.row_layout {
            assert_eq!(
                usize::try_from(entry.first_row).unwrap(),
                first,
                "rows must chain end to end for {input:?}"
            );
            assert!(
                entry.rows >= 1,
                "each source line yields at least one row for {input:?}"
            );
            first += usize::try_from(entry.rows).unwrap();
        }
        assert_eq!(
            first,
            v.display_len(),
            "the running total is the display length for {input:?}"
        );
        for row in 0..v.display_len() {
            assert!(
                v.display_row(row).is_some(),
                "every indexed row must materialize for {input:?} at row {row}"
            );
        }
        assert!(
            v.display_row(v.display_len()).is_none(),
            "a row past the document is None for {input:?}"
        );
    }
}

#[test]
fn draw_wraps_and_materializes_only_the_visible_window() {
    reset();
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: false,
        viewport_width: Some(80),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let text = (0..1000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut v = TxtView::new(&text).with_config(config);
    assert_eq!(
        materialized(),
        0,
        "construction must only count rows, never materialize them"
    );
    assert!(
        v.display_len() > usize::from(v.visible_rows()),
        "fixture must overflow the viewport"
    );

    let mut out = Vec::new();
    v.draw(&mut out).unwrap();
    let first = materialized();
    assert_eq!(
        first,
        usize::from(v.visible_rows()),
        "one frame materializes exactly the visible content rows"
    );

    v.scroll_down(1);
    let mut out = Vec::new();
    v.draw(&mut out).unwrap();
    assert_eq!(
        materialized() - first,
        usize::from(v.visible_rows()),
        "scrolling materializes one new window, not the whole document"
    );
    assert!(
        materialized() * 2 < v.display_len(),
        "the materialized rows must stay a fraction of the document"
    );
}

#[test]
fn the_help_bar_wraps_once_per_drawn_frame_and_not_for_a_press() {
    reset();
    let config = TxtViewConfig {
        show_help_bar: true,
        show_scrollbar: false,
        viewport_width: Some(80),
        viewport_height: Some(24),
        ..TxtViewConfig::default()
    };
    let text = (0..200)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut v = TxtView::new(&text).with_config(config);

    assert_eq!(
        help_wraps(),
        0,
        "laying out the viewport must not build the help rows"
    );

    // The mouse paths compose only to route the press.They must never build
    // the help rows, which a frame needs only when it paints the bar
    let _ = v.compose().press(0, 0, v.max_offset, Gesture::Press);
    assert_eq!(help_wraps(), 0, "routing a press built the help rows");

    let mut out = Vec::new();
    v.draw(&mut out).unwrap();
    assert_eq!(
        help_wraps(),
        1,
        "a drawn frame builds the help rows exactly once"
    );
}

#[test]
fn plain_lines_are_classified_and_counted_by_division() {
    // Printable ASCII is one column per byte, so the wrapped row count is
    // exactly ceil(len / avail), the same value the measured scan produces.
    let empty = viewer("", 80);
    assert_eq!(empty.line_count(), 0);
    assert_eq!(empty.display_len(), 0);
    for len in [1usize, 79, 80, 81, 400] {
        let plain = "x".repeat(len);
        let v = viewer(&plain, 80);
        let expected = len.div_ceil(80).max(1);
        assert!(v.plain_lines[0], "len {len} must classify as plain");
        assert_eq!(v.display_len(), expected, "len {len} rows");
        assert_eq!(
            expected,
            crate::text::wrap_line_ansi_count(&plain, 80, 0),
            "len {len} division must equal the measured scan"
        );
    }
}

#[test]
fn complex_lines_are_profiled_and_match_the_measured_count() {
    for line in ["a\x1bb", "a中b", "a\rb", "e\u{301}x"] {
        let v = viewer(line, 10);
        assert!(!v.plain_lines[0], "{line:?} must classify as complex");
        assert!(
            v.facet_profile.is_some(),
            "{line:?} must have a facet profile"
        );
        assert_eq!(
            v.display_len(),
            crate::text::wrap_line_ansi_count(line, 10, 0),
            "{line:?} must keep the measured row count"
        );
    }
}

#[test]
fn crlf_terminator_does_not_mark_a_line_complex() {
    let v = viewer("abc\r\ndef", 10);
    assert_eq!(v.plain_lines.len(), v.line_count());
    assert!(
        v.plain_lines[0] && v.plain_lines[1],
        "the stripped CRLF terminator must not make either line complex"
    );
}

#[test]
fn styled_lines_count_by_visible_division() {
    // SGR and OSC8 are zero-width, so a styled line made only of printable
    // ASCII wraps by visible-width division, exactly like the measured scan.
    for len in [1usize, 79, 80, 81, 400] {
        let body = "x".repeat(len);
        for styled in [
            format!("\x1b[32m{body}\x1b[0m"),
            format!("\x1b]8;;https://example.com\x1b\\{body}\x1b]8;;\x1b\\"),
        ] {
            for width in [10u16, 80] {
                let w = usize::from(width);
                let v = viewer(&styled, width);
                assert!(v.plain_lines[0], "styled line must be plain: {styled:?}");
                assert_eq!(
                    v.display_len(),
                    len.div_ceil(w),
                    "visible division for {styled:?} width {width}"
                );
                assert_eq!(
                    v.display_len(),
                    crate::text::wrap_line_ansi_count(&styled, w, 0),
                    "division must equal the measured scan: {styled:?} width {width}"
                );
            }
        }
    }
}

#[test]
fn escape_only_line_still_counts_one_row() {
    for line in [
        "\x1b[0m",
        "\x1b[31m\x1b[0m",
        "\x1b]8;;u\x1b\\\x1b]8;;\x1b\\",
    ] {
        let v = viewer(line, 80);
        assert!(v.plain_lines[0], "{line:?} is zero-width only");
        assert_eq!(v.display_len(), 1, "{line:?} must render one row");
        assert_eq!(
            v.display_len(),
            crate::text::wrap_line_ansi_count(line, 80, 0),
            "{line:?} division must equal the measured scan"
        );
    }
}

#[test]
fn escape_widths_are_stored_only_when_needed() {
    let pure = viewer("plain ascii", 80);
    assert!(pure.plain_widths.is_none(), "pure ASCII stores no widths");

    let styled = viewer("\x1b[31mred\x1b[0m", 80);
    assert!(
        styled.plain_widths.is_some(),
        "escaped plain lines store widths"
    );
    assert_eq!(styled.plain_widths.as_deref(), Some(&[3u32][..]));
}

#[test]
fn visible_escapes_and_narrow_bytes_stay_complex() {
    for line in [
        "\x1b[2J",              // CSI J is visible caret text, not zero-width
        "\x1b",                 // lone ESC
        "\x1b]8;;unterminated", // OSC8 without a terminator
        "\x1b[31m中",           // SGR plus a wide non-ASCII cluster
        "\x1b[31m\t",           // SGR plus a tab
        "a\x1bb",               // two-byte escape is visible
    ] {
        let v = viewer(line, 10);
        assert!(!v.plain_lines[0], "{line:?} must classify as complex");
        assert_eq!(
            v.display_len(),
            crate::text::wrap_line_ansi_count(line, 10, 0),
            "{line:?} must keep the measured row count"
        );
    }
}

/// A document varied enough to exercise every row-count branch across several
/// worker slices: plain, empty, styled, tab-indented, OSC8, wide text and long
/// lines. The line count is not divisible by the worker counts used in tests,
/// so the shorter trailing chunk is exercised too.
fn parallel_corpus() -> String {
    let mut text = String::new();
    for i in 0..5003 {
        if i > 0 {
            text.push('\n');
        }
        match i % 7 {
            0 => {}
            1 => text.push_str(&"x".repeat(i % 200)),
            2 => text.push_str("\x1b[32mstyled line\x1b[0m"),
            3 => text.push_str("\tindented\tline"),
            4 => text.push_str("\x1b]8;;https://x.dev\x07link\x1b]8;;\x07"),
            5 => text.push_str("宽字符和 ASCII mixed"),
            _ => text.push_str("plain ascii line"),
        }
    }
    text
}

#[test]
fn parallel_row_layout_matches_sequential() {
    reset();
    let text = parallel_corpus();
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: false,
        viewport_width: Some(40),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new(&text).with_config(config);
    let geometry = v.display_geometry.expect("the viewer built a layout");
    let count = v.line_count();

    let mut sequential = vec![
        LineLayout {
            first_row: 0,
            rows: 0
        };
        count
    ];
    v.fill_rows(geometry, &mut sequential, 1);
    chain_rows(&mut sequential);

    for workers in [2, 3, 7, 8, 16] {
        let mut parallel = vec![
            LineLayout {
                first_row: 0,
                rows: 0
            };
            count
        ];
        v.fill_rows(geometry, &mut parallel, workers);
        chain_rows(&mut parallel);
        assert_eq!(
            parallel, sequential,
            "{workers} workers must produce the same row index"
        );
    }
}

#[test]
fn fill_rows_falls_back_when_a_worker_cannot_start() {
    reset();
    let text = parallel_corpus();
    let config = TxtViewConfig {
        show_help_bar: false,
        show_scrollbar: false,
        viewport_width: Some(40),
        viewport_height: Some(10),
        ..TxtViewConfig::default()
    };
    let v = TxtView::new(&text).with_config(config);
    let geometry = v.display_geometry.expect("the viewer built a layout");
    let count = v.line_count();

    let mut expected = vec![
        LineLayout {
            first_row: 0,
            rows: 0
        };
        count
    ];
    v.fill_rows(geometry, &mut expected, 1);
    chain_rows(&mut expected);

    let mut fallback = vec![
        LineLayout {
            first_row: 0,
            rows: 0
        };
        count
    ];
    fail_next_spawn();
    v.fill_rows(geometry, &mut fallback, 8);
    chain_rows(&mut fallback);
    assert_eq!(
        fallback, expected,
        "a worker that cannot start must fall back to one thread"
    );
}

#[test]
fn layout_workers_gates_small_documents_and_caps() {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let capped = |lines: usize| cores.min(MAX_LAYOUT_WORKERS).min(lines);

    // Fewer than two lines always stays sequential, whatever the sizes.
    assert_eq!(TxtView::workers_for(0, 0, true), 1);
    assert_eq!(TxtView::workers_for(usize::MAX, 1, true), 1);

    // An all-plain document is gated by line count, so byte size is ignored at
    // both ends: a huge few-line document stays sequential and a short-line
    // document parallelizes once it has enough lines.
    assert_eq!(
        TxtView::workers_for(usize::MAX, PARALLEL_MIN_LINES - 1, true),
        1
    );
    assert_eq!(
        TxtView::workers_for(0, PARALLEL_MIN_LINES, true),
        capped(PARALLEL_MIN_LINES)
    );

    // A complex document also crosses the byte gate, even with few lines.
    assert_eq!(
        TxtView::workers_for(PARALLEL_MIN_BYTES_COMPLEX, 2, false),
        capped(2)
    );
    // Below both gates it stays sequential.
    assert_eq!(
        TxtView::workers_for(
            PARALLEL_MIN_BYTES_COMPLEX - 1,
            PARALLEL_MIN_LINES - 1,
            false
        ),
        1
    );
    // The line floor applies to complex documents too, even below the byte gate.
    assert_eq!(
        TxtView::workers_for(PARALLEL_MIN_BYTES_COMPLEX - 1, PARALLEL_MIN_LINES, false),
        cores.min(MAX_LAYOUT_WORKERS)
    );

    // The fixed cap holds even for an enormous line count.
    assert_eq!(
        TxtView::workers_for(PARALLEL_MIN_BYTES_COMPLEX, usize::MAX, false),
        cores.min(MAX_LAYOUT_WORKERS)
    );

    // `layout_workers` forwards the document's own size and classification.
    let small = viewer("x", 80);
    assert!(small.all_cheap, "a printable line is on the plain path");
    assert_eq!(small.layout_workers(0), 1);
    assert_eq!(small.layout_workers(1), 1);
}

/// The facet profile of `line`, as the viewer stores it.
fn facets_of(line: &str) -> Vec<Facet> {
    let mut facets = Vec::new();
    assert!(
        collect_facets(line, &mut facets, usize::MAX, usize::MAX),
        "the fixture line must profile within an unbounded cap: {line:?}"
    );
    facets
}

#[test]
fn faceted_rows_match_the_measured_scan() {
    // The faceted count must equal the per-piece measured scan for every kind
    // of complex line the profile accepts, across widths and prefix columns.
    // This is the invariant the profile's division relies on, so it is checked
    // for tabs, wide text, combining clusters, control bytes, visible escapes
    // and the mixes of them, including rows narrower than a wide piece.
    let mut lines: Vec<String> = [
        "abc",
        "a\tb",
        "\t",
        "\t\tx",
        "abcdefgh\tx",
        "ab\tcd",
        "abc\tdef",
        "a\r\nb",
        "一二三四五六七八九十",
        "🎉🏽👍🇺🇸abc",
        "e\u{301}x",
        "a\x07b\x08c\x7fd",
        "a\u{9b}2Jb\u{85}",
        "\x1b[2Aab",
        "\x1b",
        "\x1b]0;longtitle\x07body",
        "中\tx",
        "a中b",
        "中文\u{301}字",
        "中文\u{fe0f}字",
        "中文\x1b[0m字",
        "中文\t字",
        "中文🎉字",
        "\x1b[31ma\tb\x1b[0m",
        "🎉\t🎉",
        // Zero-width pieces that can force a wrap: a leading SGR before an
        // over-wide piece, a leading SGR before a tab, a zero-width between two
        // over-wide pieces and a leading SGR before a long run.
        "\x1b[31m中",
        "\x1b[32m\tx",
        "中\x1b[0m中",
        "\x1b[31m🎉\x1b[0m🎉",
        "x\x1b[31my",
        "\x1b[31m\t",
        "中\x1b[0m",
        "\x1b[31m中\x1b[0m",
        "\x1b[31m中\x1b[0m中\x1b[0m",
        "\x1b[31m🎉\x1b[0m🎉\x1b[31m🎉\x1b[0m",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    // Long runs exercise the division and leftover-top-up math across many
    // rows: a wide run (one column per piece), a uniform wide-glyph run, a
    // narrow/wide transition, many merged tabs and long emoji runs.
    lines.push(format!("{}a\t{}b", "x".repeat(200), "y".repeat(200)));
    lines.push("中".repeat(200));
    lines.push(format!("{}中{}", "x".repeat(50), "中".repeat(50)));
    lines.push("\t".repeat(40));
    lines.push("🎉".repeat(50));
    lines.push(format!("\x1b[31m{}", "y".repeat(200)));
    lines.push("\x1b[31m中\x1b[0m".repeat(super::index::MAX_FACETS_PER_LINE + 5));
    for line in &lines {
        let line = line.as_str();
        let facets = facets_of(line);
        assert!(!facets.is_empty(), "a complex line must profile: {line:?}");
        for width in 1..=16 {
            for start_col in [0, 1, 2, 7, 8, 9, 13] {
                let measured = crate::text::wrap_line_ansi_count(line, width, start_col);
                let profiled = faceted_rows(&facets, width, start_col);
                assert_eq!(
                    profiled, measured,
                    "faceted count {profiled} != measured {measured} for {line:?} \
                     width {width} start {start_col}"
                );
            }
        }
    }
}

#[test]
fn styled_wide_runs_collapse_into_one_facet() {
    let pieces = super::index::MAX_FACETS_PER_LINE + 5;
    let line = "\x1b[31m中\x1b[0m".repeat(pieces);
    let facets = facets_of(&line);
    assert_eq!(
        facets.len(),
        2,
        "a styled wide run must stay under the per-line cap"
    );
    assert!(!facets[0].has_zero_tail());
    assert!(facets[1].has_zero_tail());
    assert_eq!(
        facets[1].piece_count(),
        u32::try_from(pieces).expect("the fixture fits in u32")
    );
    let v = viewer(&line, 1);
    assert!(
        v.facet_profile.is_some(),
        "a collapsed styled wide run must be profiled"
    );
    assert_eq!(
        v.display_len(),
        crate::text::wrap_line_ansi_count(&line, 1, 0)
    );
}

#[test]
fn zero_width_only_lines_are_plain_and_unprofiled() {
    // A line of only zero-width SGR/OSC8 pieces is plain by division, so the
    // viewer never profiles it and its facet profile is absent. (Collected
    // directly, such a line keeps a single leading zero-width facet, which is
    // why it must never be read as an empty-rows line.)
    for line in ["\x1b[31m\x1b[0m", "\x1b]8;;u\x1b\\\x1b]8;;\x1b\\"] {
        let v = viewer(line, 80);
        assert!(
            v.plain_lines[0],
            "a zero-width-only line is plain: {line:?}"
        );
        assert!(
            v.facet_profile.is_none(),
            "an all-plain document builds no facet profile: {line:?}"
        );
    }
}

#[test]
fn faceted_lines_are_profiled_and_cheap() {
    let text = "plain line\n\tindented\tline\n中\tmix\nabc\tdef\nafter";
    let v = viewer(text, 80);
    assert!(
        v.plain_lines[0] && v.plain_lines[4],
        "plain lines stay plain"
    );
    assert!(
        !v.plain_lines[1] && !v.plain_lines[2] && !v.plain_lines[3],
        "tabbed and wide lines are not on the plain path"
    );
    let profile = v
        .facet_profile
        .as_ref()
        .expect("complex lines activate the profile");
    assert_eq!(
        profile.line_facets(0),
        None,
        "a plain line has no facet range"
    );
    assert_eq!(
        profile.line_facets(1),
        Some(&facets_of("\tindented\tline")[..]),
        "the stored facets must equal the collected profile"
    );
    assert!(profile.line_facets(2).is_some());
    assert!(profile.line_facets(3).is_some());
    assert_eq!(profile.line_facets(4), None);
    assert!(v.all_cheap, "plain and faceted lines are all cheap");
}

#[test]
fn faceted_layout_counts_match_the_measured_scan() {
    let text = "a\tb\n\tabcdefgh\nplain\n\t\t\nxyz\t\n😀emoji\n中\t文\n";
    for width in [1u16, 3, 8, 10, 40] {
        let v = viewer(text, width);
        let w = usize::from(width);
        let measured: usize = text
            .lines()
            .map(|line| crate::text::wrap_line_ansi_count(line, w, 0))
            .sum();
        assert_eq!(v.display_len(), measured.max(1), "width {width}");
    }
}

#[test]
fn a_profiled_faceted_line_still_materializes_every_row() {
    let line = "\tindent\t中\tsome\ttext";
    let v = viewer(line, 7);
    let built = crate::text::wrap_line_ansi(line, 7, 0);
    assert_eq!(v.display_len(), built.len());
    for (k, expected) in built.iter().enumerate() {
        assert_eq!(
            v.display_row(k).as_deref(),
            Some(expected.as_str()),
            "row {k} must materialize from the indexed count"
        );
    }
}

#[test]
fn too_many_facets_leaves_the_line_on_the_measured_scan() {
    // Alternating narrow and wide glyphs make every piece a distinct-width
    // facet, so this line exceeds the per-line facet cap and must stay on the
    // measured scan rather than growing the profile without bound.
    let pairs = super::index::MAX_FACETS_PER_LINE + 5;
    let mut line = String::new();
    for _ in 0..pairs {
        line.push('a');
        line.push('中');
    }
    let v = viewer(&line, 12);
    assert!(!v.plain_lines[0]);
    assert!(
        v.facet_profile.is_none(),
        "an over-faceted line must not activate an unbounded profile"
    );
    assert!(!v.all_cheap);
    assert_eq!(
        v.display_len(),
        crate::text::wrap_line_ansi_count(&line, 12, 0)
    );
}
