//! Synthetic benchmark for large-document load and width-relayout cost.
//!
//! Run with `cargo run --release --example large_file_timing [path]`.
//!
//! With no argument it builds five 641k x 186 corpora (plain printable ASCII,
//! styled ASCII, tab-indented, wide Unicode and styled-plus-tab) and prints
//! construction and width-change relayout timings for each. An optional path
//! benchmarks a real file instead.
//! Nothing here asserts on timing: it is a manual guard against layout
//! regressions, not a CI test. The relayout timings assume a terminal wider
//! than 40 columns so the two configured widths stay distinct; the headless
//! `80x24` fallback satisfies this.

use std::env;
use std::fs;
use std::time::{Duration, Instant};

use txtview::{TxtView, TxtViewConfig};

const LINES: usize = 641_232;
const WIDTH: usize = 186;

fn main() -> std::io::Result<()> {
    if let Some(path) = env::args().nth(1) {
        let text = fs::read_to_string(&path)?;
        let lines = text.lines().count();
        let bytes = text.len();
        bench(&format!("{path} ({lines} lines, {bytes} bytes)"), text);
        return Ok(());
    }

    bench("plain ASCII", plain_corpus(LINES, WIDTH));
    bench("styled ASCII", styled_corpus(LINES, WIDTH));
    bench("tab-indented", tabbed_corpus(LINES, WIDTH));
    bench("wide Unicode", unicode_corpus(LINES, WIDTH));
    bench("styled + tab", styled_tabbed_corpus(LINES, WIDTH));
    Ok(())
}

fn bench(label: &str, text: String) {
    let lines = text.lines().count();
    let bytes = text.len();

    let start = Instant::now();
    let mut viewer = TxtView::from(text);
    let construct = start.elapsed();

    // Two fixed widths that fit an 80-column terminal, so the second call
    // forces a genuine width-changing relayout (the remeasure pass).
    let start = Instant::now();
    viewer = viewer.with_config(width_config(40));
    let relayout_narrow = start.elapsed();

    let start = Instant::now();
    let settled = viewer.with_config(width_config(60));
    let relayout_wide = start.elapsed();
    drop(settled);

    println!("{label}");
    println!("  {lines} lines, {bytes} bytes");
    println!("  construction:    {:>10}", millis(construct));
    println!("  relayout -> 40:  {:>10}", millis(relayout_narrow));
    println!("  relayout -> 60:  {:>10}", millis(relayout_wide));
}

fn width_config(width: u16) -> TxtViewConfig {
    TxtViewConfig {
        viewport_width: Some(width),
        show_help_bar: false,
        ..TxtViewConfig::default()
    }
}

fn millis(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

fn plain_corpus(lines: usize, width: usize) -> String {
    let mut text = String::with_capacity(lines * (width + 1));
    for line in 0..lines {
        if line > 0 {
            text.push('\n');
        }
        for col in 0..width {
            text.push(printable(line, col));
        }
    }
    text
}

fn styled_corpus(lines: usize, width: usize) -> String {
    // A SGR color on every line keeps the line off the plain-ASCII fast path
    // while the visible width stays `width - 1`.
    let body = width.saturating_sub(1);
    let mut text = String::with_capacity(lines * (body + 12));
    for line in 0..lines {
        if line > 0 {
            text.push('\n');
        }
        text.push_str("\x1b[32m");
        for col in 0..body {
            text.push(printable(line, col));
        }
        text.push_str("\x1b[0m");
    }
    text
}

fn tabbed_corpus(lines: usize, width: usize) -> String {
    // A leading tab keeps the line off the plain-ASCII fast path; the text
    // after it still exercises the byte-fast cluster bypass.
    let body = width.saturating_sub(1);
    let mut text = String::with_capacity(lines * (body + 2));
    for line in 0..lines {
        if line > 0 {
            text.push('\n');
        }
        text.push('\t');
        for col in 0..body {
            text.push(printable(line, col));
        }
    }
    text
}

fn unicode_corpus(lines: usize, width: usize) -> String {
    // A CJK-dominant document: every glyph is two columns. Each line is a run
    // of distinct CJK characters, which the facet profile folds into a single
    // two-column run, so relayout is a division per line instead of a full
    // grapheme scan.
    const CJK: [char; 8] = ['中', '文', '字', '符', '测', '试', '文', '本'];
    let per_line = (width / 2).max(1);
    let mut text = String::with_capacity(lines * (per_line * 3 + 1));
    for line in 0..lines {
        if line > 0 {
            text.push('\n');
        }
        for col in 0..per_line {
            text.push(CJK[(line + col) % CJK.len()]);
        }
    }
    text
}

fn styled_tabbed_corpus(lines: usize, width: usize) -> String {
    // A styled, tab-indented line: an SGR color plus a leading tab keeps it off
    // both the plain and the tab-only fast paths, exercising the facet profile
    // on a line that mixes zero-width escapes with a tab.
    let body = width.saturating_sub(1);
    let mut text = String::with_capacity(lines * (body + 14));
    for line in 0..lines {
        if line > 0 {
            text.push('\n');
        }
        text.push_str("\x1b[32m\t");
        for col in 0..body {
            text.push(printable(line, col));
        }
        text.push_str("\x1b[0m");
    }
    text
}

/// A printable-ASCII byte (`0x20..=0x7e`) that varies with the position.
fn printable(line: usize, col: usize) -> char {
    char::from(b' ' + ((line + col) % 95) as u8)
}
