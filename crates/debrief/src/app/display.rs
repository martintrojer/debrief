//! How a row's text maps to screen cells. `Row.text` stays raw
//! (yank, search, comments and excerpts use it as is); rendering, cursor
//! columns and search highlights all go through [`cells`] (or the
//! viewport-bounded [`visible_cells`] and [`cells_in`]):
//! - a tab runs to the next multiple of [`TAB_WIDTH`] columns;
//! - a trailing `\r` (a CRLF line) is not drawn and takes no column;
//! - any other control character is one column, drawn as a dimmed `?`;
//! - other zero-width graphemes are skipped.

use unicode_segmentation::{GraphemeIndices, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

/// Tab stops every this many columns (ramble draws a tab as 4 cells).
pub const TAB_WIDTH: usize = 4;

/// What a cell draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph<'a> {
    /// The grapheme itself.
    Text(&'a str),
    /// Spaces up to the next tab stop.
    Tab,
    /// A control character, drawn as `?`.
    Control,
}

/// One grapheme of a row's text on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayCell<'a> {
    /// Byte offset of the grapheme in the text.
    pub byte: usize,
    /// First display column.
    pub col: usize,
    /// Columns it takes (at least 1).
    pub width: usize,
    pub glyph: Glyph<'a>,
}

/// Whether every byte in `bytes` is printable ASCII (`0x20..=0x7E`).
///
/// In UAX #29, every byte in `0x20..=0x7E` has `Grapheme_Cluster_Break = Other`,
/// so two adjacent bytes in `0x20..=0x7E` (or one followed by any ASCII byte or
/// end-of-string) always form separate 1-byte, 1-column graphemes.
#[inline]
pub(crate) fn is_printable_ascii(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| (0x20..=0x7E).contains(&b))
}

/// Glyph and display width of grapheme `g` starting at display column `col`.
#[inline]
pub(crate) fn cell_of(g: &str, col: usize) -> (Glyph<'_>, usize) {
    if g == "\t" {
        (Glyph::Tab, TAB_WIDTH - col % TAB_WIDTH)
    } else if g.chars().any(char::is_control) {
        (Glyph::Control, 1)
    } else {
        (Glyph::Text(g), g.width())
    }
}

/// The screen cells of `text`, in order.
pub fn cells(text: &str) -> Vec<DisplayCell<'_>> {
    let body = text.strip_suffix('\r').unwrap_or(text);
    if is_printable_ascii(body.as_bytes()) {
        return (0..body.len())
            .map(|i| DisplayCell {
                byte: i,
                col: i,
                width: 1,
                glyph: Glyph::Text(&body[i..i + 1]),
            })
            .collect();
    }
    let mut col = 0;
    let mut out = Vec::new();
    for (byte, g) in body.grapheme_indices(true) {
        let (glyph, width) = cell_of(g, col);
        if width == 0 {
            continue;
        }
        out.push(DisplayCell {
            byte,
            col,
            width,
            glyph,
        });
        col += width;
    }
    out
}

/// The screen cells of `text` overlapping display columns `[from, to)`, in
/// order. Equivalent to filtering [`cells`] for `c.col + c.width > from &&
/// c.col < to`, stopping once `col >= to`.
pub fn cells_in(text: &str, from: usize, to: usize) -> Vec<DisplayCell<'_>> {
    if from >= to {
        return Vec::new();
    }
    let body = text.strip_suffix('\r').unwrap_or(text);
    // Checking one byte past `to` ensures the byte at `to - 1` cannot combine
    // with a following non-ASCII byte (combining mark, variation selector, …).
    let check_end = to.saturating_add(1).min(body.len());
    if is_printable_ascii(&body.as_bytes()[..check_end]) {
        let end = to.min(body.len());
        if from >= end {
            return Vec::new();
        }
        return (from..end)
            .map(|i| DisplayCell {
                byte: i,
                col: i,
                width: 1,
                glyph: Glyph::Text(&body[i..i + 1]),
            })
            .collect();
    }
    let mut col = 0;
    let mut out = Vec::new();
    for (byte, g) in body.grapheme_indices(true) {
        if col >= to {
            break;
        }
        let (glyph, width) = cell_of(g, col);
        if width == 0 {
            continue;
        }
        let cell_end = col + width;
        if cell_end > from {
            out.push(DisplayCell {
                byte,
                col,
                width,
                glyph,
            });
        }
        col = cell_end;
    }
    out
}

enum VisibleInner<'a> {
    Empty,
    Ascii {
        body: &'a str,
        pos: usize,
        end: usize,
    },
    General {
        iter: GraphemeIndices<'a>,
        col: usize,
        from: usize,
        to: usize,
    },
}

/// Streaming iterator returned by [`visible_cells`].
pub struct VisibleCells<'a>(VisibleInner<'a>);

impl<'a> Iterator for VisibleCells<'a> {
    type Item = (DisplayCell<'a>, usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            VisibleInner::Empty => None,
            VisibleInner::Ascii { body, pos, end } => {
                if *pos >= *end {
                    return None;
                }
                let i = *pos;
                *pos = i + 1;
                Some((
                    DisplayCell {
                        byte: i,
                        col: i,
                        width: 1,
                        glyph: Glyph::Text(&body[i..i + 1]),
                    },
                    i,
                    i + 1,
                ))
            }
            VisibleInner::General {
                iter,
                col,
                from,
                to,
            } => {
                for (byte, g) in iter.by_ref() {
                    if *col >= *to {
                        return None;
                    }
                    let (glyph, width) = cell_of(g, *col);
                    if width == 0 {
                        continue;
                    }
                    let c = *col;
                    let cell_end = c + width;
                    *col = cell_end;
                    if cell_end <= *from {
                        continue;
                    }
                    let start = c.max(*from);
                    let end = cell_end.min(*to);
                    let whole = start == c && end == cell_end;
                    if start < end && (whole || glyph == Glyph::Tab) {
                        return Some((
                            DisplayCell {
                                byte,
                                col: c,
                                width,
                                glyph,
                            },
                            start,
                            end,
                        ));
                    }
                }
                None
            }
        }
    }
}

/// The display cells of `text` within columns `[from, from + width)`, each
/// paired with the columns `[start, end)` it shows there. An expanded tab cut
/// by an edge shows its remaining columns; any other cut cell is dropped.
/// Stops scanning as soon as `col >= from + width`.
pub fn visible_cells(text: &str, from: usize, width: usize) -> VisibleCells<'_> {
    if width == 0 {
        return VisibleCells(VisibleInner::Empty);
    }
    let to = from.saturating_add(width);
    let body = text.strip_suffix('\r').unwrap_or(text);
    let check_end = to.saturating_add(1).min(body.len());
    if is_printable_ascii(&body.as_bytes()[..check_end]) {
        let end = to.min(body.len());
        if from >= end {
            return VisibleCells(VisibleInner::Empty);
        }
        return VisibleCells(VisibleInner::Ascii {
            body,
            pos: from,
            end,
        });
    }
    VisibleCells(VisibleInner::General {
        iter: body.grapheme_indices(true),
        col: 0,
        from,
        to,
    })
}

/// Whether [`cells`] would produce at least one display cell for `text`.
pub fn has_cells(text: &str) -> bool {
    let body = text.strip_suffix('\r').unwrap_or(text);
    if body.is_empty() {
        return false;
    }
    if body.as_bytes()[0].is_ascii() {
        return true;
    }
    body.grapheme_indices(true)
        .any(|(_, g)| cell_of(g, 0).1 > 0)
}

/// Display width of the first cell of `text`, or `1` if `text` has no cells.
pub(crate) fn first_cell_width(text: &str) -> usize {
    let body = text.strip_suffix('\r').unwrap_or(text);
    let bytes = body.as_bytes();
    if bytes.is_empty() {
        return 1;
    }
    if (0x20..=0x7E).contains(&bytes[0]) && bytes.get(1).is_none_or(u8::is_ascii) {
        return 1;
    }
    for (_, g) in body.grapheme_indices(true) {
        let (_, width) = cell_of(g, 0);
        if width > 0 {
            return width;
        }
    }
    1
}

/// Whether every display cell of `text` is whitespace (spaces or tabs).
pub(crate) fn is_blank(text: &str) -> bool {
    let body = text.strip_suffix('\r').unwrap_or(text);
    if body.is_ascii() {
        return body.bytes().all(|b| b == b' ' || b == b'\t');
    }
    for (_, g) in body.grapheme_indices(true) {
        let (glyph, width) = cell_of(g, 0);
        if width == 0 {
            continue;
        }
        let blank = match glyph {
            Glyph::Tab => true,
            Glyph::Control => false,
            Glyph::Text(g) => g.chars().next().unwrap_or(' ').is_whitespace(),
        };
        if !blank {
            return false;
        }
    }
    true
}

/// How many wrapped screen lines `text` takes at `w` text columns.
pub(crate) fn wrap_height(text: &str, w: usize) -> usize {
    let w = w.max(1);
    let body = text.strip_suffix('\r').unwrap_or(text);
    if is_printable_ascii(body.as_bytes()) {
        return body.len().div_ceil(w).max(1);
    }
    if body.is_ascii() && !body.contains('\r') {
        let mut lines = 1;
        let mut start = 0;
        let mut col = 0;
        for b in body.bytes() {
            let width = if b == b'\t' {
                TAB_WIDTH - col % TAB_WIDTH
            } else {
                1
            };
            if col + width > start + w && col > start {
                start = col;
                lines += 1;
            }
            col += width;
        }
        return lines;
    }
    let mut lines = 1;
    let mut start = 0;
    let mut col = 0;
    for (_, g) in body.grapheme_indices(true) {
        let (_, width) = cell_of(g, col);
        if width == 0 {
            continue;
        }
        if col + width > start + w && col > start {
            start = col;
            lines += 1;
        }
        col += width;
    }
    lines
}

/// Display column of byte `b` in `text`: the columns of every cell that
/// starts before it.
pub fn col_of(text: &str, b: usize) -> usize {
    let body = text.strip_suffix('\r').unwrap_or(text);
    let b = b.min(body.len());
    if is_printable_ascii(&body.as_bytes()[..b]) && body.as_bytes().get(b).is_none_or(u8::is_ascii)
    {
        return b;
    }
    let mut col = 0;
    for (byte, g) in body.grapheme_indices(true) {
        if byte >= b {
            break;
        }
        col += cell_of(g, col).1;
    }
    col
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(text: &str) -> Vec<(usize, usize, usize)> {
        cells(text)
            .iter()
            .map(|c| (c.byte, c.col, c.width))
            .collect()
    }

    #[test]
    fn tabs_run_to_the_next_stop() {
        assert_eq!(layout("\tx"), [(0, 0, 4), (1, 4, 1)]);
        assert_eq!(
            layout("ab\tx"),
            [(0, 0, 1), (1, 1, 1), (2, 2, 2), (3, 4, 1)]
        );
        assert_eq!(layout("abcd\tx")[4], (4, 4, 4));
        assert_eq!(layout("日\t")[1], (3, 2, 2));
    }

    #[test]
    fn cr_and_control_characters() {
        let c = cells("a\tb\rc");
        let g: Vec<_> = c.iter().map(|c| (c.col, c.glyph)).collect();
        assert_eq!(
            g,
            [
                (0, Glyph::Text("a")),
                (1, Glyph::Tab),
                (4, Glyph::Text("b")),
                (5, Glyph::Control),
                (6, Glyph::Text("c")),
            ]
        );
        assert_eq!(layout("ab\r"), [(0, 0, 1), (1, 1, 1)], "trailing CR hidden");
        assert!(cells("\r").is_empty());
        assert_eq!(cells("\x1b[0m")[0].glyph, Glyph::Control);
        assert_eq!(cells("x\u{7f}")[1].glyph, Glyph::Control);
    }

    #[test]
    fn col_of_maps_bytes_through_tabs() {
        assert_eq!(col_of("\tfoo", 1), 4);
        assert_eq!(col_of("\tfoo", 4), 7);
        assert_eq!(col_of("a\tb\rc", 4), 6);
        assert_eq!(col_of("a日b", 4), 3);
    }

    fn ref_cells(text: &str) -> Vec<DisplayCell<'_>> {
        let body = text.strip_suffix('\r').unwrap_or(text);
        let mut col = 0;
        let mut out = Vec::new();
        for (byte, g) in body.grapheme_indices(true) {
            let (glyph, width) = if g == "\t" {
                (Glyph::Tab, TAB_WIDTH - col % TAB_WIDTH)
            } else if g.chars().any(char::is_control) {
                (Glyph::Control, 1)
            } else {
                (Glyph::Text(g), g.width())
            };
            if width == 0 {
                continue;
            }
            out.push(DisplayCell {
                byte,
                col,
                width,
                glyph,
            });
            col += width;
        }
        out
    }

    fn ref_visible<'a>(
        all: &[DisplayCell<'a>],
        from: usize,
        width: usize,
    ) -> Vec<(DisplayCell<'a>, usize, usize)> {
        let to = from.saturating_add(width);
        all.iter()
            .filter(|c| c.col + c.width > from && c.col < to)
            .filter_map(|&c| {
                let (start, end) = (c.col.max(from), (c.col + c.width).min(to));
                let whole = start == c.col && end == c.col + c.width;
                (start < end && (whole || c.glyph == Glyph::Tab)).then_some((c, start, end))
            })
            .collect()
    }

    const SAMPLES: &[&str] = &[
        "",
        "\r",
        "\r\r",
        "a",
        "abcdef",
        "abcdef\r",
        "   \t  \r",
        "\t",
        "\tx",
        "ab\tc\td",
        "\t\t\t",
        "a\tb\rc",
        "a\r\nb",
        "\x00\x0b\x0c\x1b[0m\x7f",
        "ab日cd",
        "日日日",
        "日\t日",
        "a\u{0301}",
        "abcde\u{0301}f",
        " \u{0301}",
        "\u{200b}",
        "\u{200b}\r",
        "\u{200b}\u{200b}a\u{200b}b",
        "\u{00a0} ",
        "👨‍👩‍👧‍👦🇺🇸a",
        "1\u{fe0f}\u{20e3}",
        "a1\u{fe0f}\u{20e3}b",
        "a\t\u{0301}日",
    ];

    #[test]
    fn fast_paths_match_reference_on_all_samples() {
        for &s in SAMPLES {
            let expected = ref_cells(s);
            assert_eq!(cells(s), expected, "cells({s:?})");
            assert_eq!(has_cells(s), !expected.is_empty(), "has_cells({s:?})");
            assert_eq!(
                first_cell_width(s),
                expected.first().map_or(1, |c| c.width),
                "first_cell_width({s:?})"
            );
            let exp_blank = expected.iter().all(|c| match c.glyph {
                Glyph::Tab => true,
                Glyph::Control => false,
                Glyph::Text(g) => g.chars().next().unwrap_or(' ').is_whitespace(),
            });
            assert_eq!(is_blank(s), exp_blank, "is_blank({s:?})");

            let max_col = expected.last().map_or(0, |c| c.col + c.width) + 2;
            for from in 0..=max_col {
                for width in 0..=max_col {
                    let got: Vec<_> = visible_cells(s, from, width).collect();
                    let exp = ref_visible(&expected, from, width);
                    assert_eq!(got, exp, "visible_cells({s:?}, {from}, {width})");

                    let to = from + width;
                    let got_in = cells_in(s, from, to);
                    let exp_in: Vec<_> = if from >= to {
                        Vec::new()
                    } else {
                        expected
                            .iter()
                            .copied()
                            .filter(|c| c.col + c.width > from && c.col < to)
                            .collect()
                    };
                    assert_eq!(got_in, exp_in, "cells_in({s:?}, {from}, {to})");
                }
            }
            for b in 0..=s.len() {
                let exp_col: usize = expected
                    .iter()
                    .take_while(|c| c.byte < b)
                    .map(|c| c.width)
                    .sum();
                assert_eq!(col_of(s, b), exp_col, "col_of({s:?}, {b})");
            }
        }
        // Saturating overflow edge case.
        assert!(visible_cells("abcdef", usize::MAX, 10).next().is_none());
        assert!(cells_in("abcdef", usize::MAX, usize::MAX).is_empty());
    }
}
