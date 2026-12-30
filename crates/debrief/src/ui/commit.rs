//! The commit view's diff pane: a `●` review gutter (while the commit has
//! comments), a `oooo nnnn ±` gutter, then the row text laid out by
//! [`display::cells`], cut at the pane's width and scrolled horizontally
//! with the cursor, or with `[view] wrap` broken into screen lines (each
//! after a blank gutter). Added, removed, hunk-header, cursor and selected rows
//! are coloured across the whole pane; a file header's rule runs to the
//! right edge. Syntax colours, once they arrive, set the foreground of a
//! line's cells (an expanded tab takes its span's colour); the row
//! background, search hits, the cursor and the dimmed `?` of a control
//! character stay on top.

use crate::app::commit::gutter_width;
use crate::app::display::{self, DisplayCell, Glyph};
use crate::app::highlight::style_at;
use crate::app::review::MARKER;
use crate::app::search::ByteHit;
use crate::app::split::spans_both;
use crate::app::{App, DiffRow, Focus, Mode, RowKind};
use crate::theme::Palette;
use crate::vcs::LineKind;
use debrief_review::Comment;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// The hatch of a filler row.
const FILLER: &str = "╱";

pub(super) fn style_of(pal: &Palette, kind: RowKind) -> Style {
    let s = Style::new().fg(pal.text);
    match kind {
        RowKind::Message => s,
        RowKind::FileHeader => s.fg(pal.blue).add_modifier(Modifier::BOLD),
        RowKind::HunkHeader => s.fg(pal.purple).add_modifier(Modifier::BOLD),
        RowKind::Line(LineKind::Added) => s.fg(pal.green),
        RowKind::Line(LineKind::Removed) => s.fg(pal.red),
        RowKind::Line(LineKind::Context) => s,
        RowKind::NoNewline | RowKind::Binary | RowKind::Blank | RowKind::Filler => s.fg(pal.muted),
    }
}

/// The background a row of `kind` gets across the whole pane, if any.
pub(super) fn row_bg(pal: &Palette, kind: RowKind) -> Option<Color> {
    match kind {
        RowKind::Line(LineKind::Added) => Some(pal.add_bg),
        RowKind::Line(LineKind::Removed) => Some(pal.del_bg),
        RowKind::HunkHeader => Some(pal.hunk_bg),
        _ => None,
    }
}

/// The gutter: old and new line numbers (`w` digits each), and the sign
/// (with its colour) that follows them on Line rows.
fn gutter(app: &App, r: &DiffRow, w: usize) -> (String, Option<(char, Color)>) {
    let line = diff_line(app, r);
    let num = |n: Option<u32>| n.map_or(String::new(), |n| n.to_string());
    let sign = sign_of(&app.theme().palette, r.kind);
    match line {
        Some(l) => (
            format!("{:>w$} {:>w$} ", num(l.old), num(l.new)),
            Some(sign),
        ),
        None => (" ".repeat(gutter_width(w)), None),
    }
}

/// The display `cells` of a row (in column order) within columns
/// `[from, from + width)`, each with the columns `[start, end)` it shows
/// there. An expanded tab cut by an edge shows its remaining columns; any
/// other cut cell is dropped. Only the cells near the window are looked at,
/// so the many screen lines of a long wrapped row cost one pass in all.
fn visible<'c, 'a>(
    cells: &'c [DisplayCell<'a>],
    from: usize,
    width: usize,
) -> impl Iterator<Item = (&'c DisplayCell<'a>, usize, usize)> {
    let to = from + width;
    let first = cells.partition_point(|c| c.col + c.width <= from);
    cells[first..]
        .iter()
        .take_while(move |c| c.col < to)
        .filter_map(move |c| {
            let (start, end) = (c.col.max(from), (c.col + c.width).min(to));
            let whole = start == c.col && end == c.col + c.width;
            (start < end && (whole || c.glyph == Glyph::Tab)).then_some((c, start, end))
        })
}

/// The empty pane: loading, or nothing to show.
fn draw_empty(frame: &mut Frame, app: &App, area: Rect) {
    let pal = &app.theme().palette;
    let msg = if app.commit_loading() {
        " loading…"
    } else {
        " nothing to show"
    };
    frame.render_widget(Paragraph::new(msg).style(Style::new().fg(pal.muted)), area);
}

pub(super) fn draw(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.commit_rows();
    if rows.is_empty() {
        return draw_empty(frame, app, area);
    }
    if app.commit_split() {
        return super::split::draw(frame, app, area);
    }
    let num_w = app.commit_num_width();
    let cur = app.commit_cursor();
    let focused = app.focus() == Focus::Diff || app.mode() != Mode::Normal;
    let comments = app.comments_here();
    let pane = Pane {
        rows,
        hscroll: app.commit_scroll().1,
        hits: app.search_byte_hits(None),
        cursor: Some(cur.row),
        caret: focused.then_some(cur),
        // A comment being typed keeps its rows highlighted.
        sel: app.selection_rows().or(app.comment_rows()),
        comments: &comments,
        gutter: Box::new(|r: &DiffRow| gutter(app, r, num_w)),
        gutter_w: gutter_width(num_w),
        side: None,
    };
    let text_w = (area.width as usize)
        .saturating_sub(pane.gutter_w + usize::from(!pane.comments.is_empty()));
    // Wrapping, the view may start inside its first row.
    let (top, mut skip) = app.commit_top();
    let wrap = app.commit_wraps();
    let mut y = 0;
    for (i, r) in rows.iter().enumerate().skip(top) {
        if y >= area.height {
            break;
        }
        if !wrap {
            let rect = Rect::new(area.x, area.y + y, area.width, 1);
            draw_row(
                frame,
                app,
                &pane,
                (i, r, None),
                rect,
                Seg::whole(pane.hscroll),
            );
            y += 1;
            continue;
        }
        let starts = app.commit_segments(i);
        let row_skip = std::mem::take(&mut skip);
        let rem = (area.height - y) as usize;
        let count = starts.len().saturating_sub(row_skip).min(rem);
        if count == 0 {
            continue;
        }
        // When a wrapped row spans multiple screen lines, slice one bounded
        // cell window covering all visible lines of the row.
        let window = (count > 1).then(|| {
            let first_from = starts[row_skip];
            let last_k = row_skip + count - 1;
            let last_to = starts
                .get(last_k + 1)
                .copied()
                .unwrap_or_else(|| starts[last_k].saturating_add(text_w));
            display::cells_in(&r.text, first_from, last_to)
        });
        for k in row_skip..row_skip + count {
            let rect = Rect::new(area.x, area.y + y, area.width, 1);
            let seg = Seg {
                from: starts[k],
                to: starts.get(k + 1).copied(),
                first: k == 0,
            };
            draw_row(frame, app, &pane, (i, r, window.as_deref()), rect, seg);
            y += 1;
        }
    }
    let (total, scroll) = (app.commit_total_lines(), app.commit_scroll().0);
    super::scrollbar::draw(frame, app, "diff", area, total, scroll);
}

/// The diff line a row shows, if it is one.
pub(super) fn diff_line<'a>(app: &'a App, r: &DiffRow) -> Option<&'a crate::vcs::DiffLine> {
    let d = app.commit_diff()?;
    if !matches!(r.kind, RowKind::Line(_)) {
        return None;
    }
    let ((f, h), l) = r.file.zip(r.hunk).zip(r.line)?;
    d.files.get(f)?.hunks.get(h)?.lines.get(l)
}

/// The sign (and its colour) of a Line row.
pub(super) fn sign_of(pal: &Palette, kind: RowKind) -> (char, Color) {
    match kind {
        RowKind::Line(LineKind::Added) => ('+', pal.green),
        RowKind::Line(LineKind::Removed) => ('-', pal.red),
        _ => (' ', pal.muted),
    }
}

/// The gutter text of a row, and the sign that follows it.
pub(super) type Gutter<'a> = Box<dyn Fn(&DiffRow) -> (String, Option<(char, Color)>) + 'a>;

/// One column of rows as drawn: the unified pane, or one side.
pub(super) struct Pane<'a> {
    pub rows: &'a [DiffRow],
    pub hscroll: usize,
    pub hits: &'a [ByteHit],
    /// The row that gets the cursor-row background.
    pub cursor: Option<usize>,
    /// Where the cursor cell is drawn (focused, on this pane).
    pub caret: Option<crate::app::Cursor>,
    pub sel: Option<(usize, usize)>,
    /// The open commit's review comments: with any, a marker column.
    pub comments: &'a [&'a Comment],
    pub gutter: Gutter<'a>,
    /// Columns of `gutter` and the sign.
    pub gutter_w: usize,
    /// The side drawn in side by side (whose syntax colours).
    pub side: Option<debrief_review::Side>,
}

/// The part of a row one screen line shows: its text columns from `from`
/// (to `to`, the next line's start, when it wraps on), and whether it is
/// the row's first line (the only one with the marker and the gutter).
#[derive(Debug, Clone, Copy)]
pub(super) struct Seg {
    pub from: usize,
    pub to: Option<usize>,
    pub first: bool,
}

impl Seg {
    /// A whole row scrolled to column `hscroll`.
    pub(super) fn whole(hscroll: usize) -> Self {
        Seg {
            from: hscroll,
            to: None,
            first: true,
        }
    }
}

/// Draw screen line `seg` of row `i` of `p` (`r`; optional pre-sliced
/// `cells` covering `seg`, else streamed from `r.text` up to the viewport
/// edge) in the one-row `rect`.
pub(super) fn draw_row(
    frame: &mut Frame,
    app: &App,
    p: &Pane,
    (i, r, cells): (usize, &DiffRow, Option<&[DisplayCell]>),
    rect: Rect,
    seg: Seg,
) {
    let pal = &app.theme().palette;
    let marks = usize::from(!p.comments.is_empty());
    let text_w = (rect.width as usize).saturating_sub(p.gutter_w + marks);
    let shown_w = seg.to.map_or(text_w, |to| (to - seg.from).min(text_w));
    let selected = p.sel.is_some_and(|(lo, hi)| (lo..=hi).contains(&i));
    let bg = if selected {
        Some(pal.selection_bg)
    } else if p.cursor == Some(i) {
        Some(pal.cursor_bg)
    } else {
        row_bg(pal, r.kind)
    };
    // Paint the background across the pane: a Line's style only reaches
    // the cells it draws.
    if let Some(bg) = bg {
        frame.buffer_mut().set_style(rect, Style::new().bg(bg));
    }
    let base = match bg {
        Some(bg) => style_of(pal, r.kind).bg(bg),
        None => style_of(pal, r.kind),
    };
    let caret = p.caret.filter(|c| c.row == i && p.sel.is_none());
    let mut spans = Vec::new();
    if marks > 0 {
        let m = if seg.first && app.row_marked(p.rows, p.side, i, p.comments) {
            MARKER.to_string()
        } else {
            " ".to_string()
        };
        spans.push(Span::styled(m, base.fg(pal.yellow)));
    }
    if seg.first {
        let (nums, sign) = (p.gutter)(r);
        spans.push(Span::styled(nums, base.fg(pal.muted)));
        if let Some((c, fg)) = sign {
            spans.push(Span::styled(format!("{c} "), base.fg(fg)));
        }
    } else {
        spans.push(Span::styled(" ".repeat(p.gutter_w), base));
    }
    if r.kind == RowKind::Filler {
        // The shorter side of a change block: a dim hatch.
        let s = base.fg(pal.muted).add_modifier(Modifier::DIM);
        let mut n = text_w;
        if caret.is_some() {
            spans.push(Span::styled(" ", base.add_modifier(Modifier::REVERSED)));
            n = n.saturating_sub(1);
        }
        spans.push(Span::styled(FILLER.repeat(n), s));
        frame.render_widget(Paragraph::new(Line::from(spans).style(base)), rect);
        return;
    }
    let syntax = app.side_spans(r, p.side);
    let row_hits = if p.side.is_some() && spans_both(r.kind) {
        app.shared_search_byte_hits()
    } else {
        p.hits
    };
    let mut hits: Option<&[(usize, std::ops::Range<usize>)]> = None;
    let mut col = seg.from;
    let mut push_cell = |c: DisplayCell<'_>, start: usize, end: usize| {
        let hits = hits.get_or_insert_with(|| {
            let from = row_hits.partition_point(|(row, bytes)| (*row, bytes.end) <= (i, c.byte));
            let slice = &row_hits[from..];
            &slice[..slice.partition_point(|(row, _)| *row == i)]
        });
        if start > col {
            spans.push(Span::styled(" ".repeat(start - col), base));
        }
        let mut s = base;
        if let Some(st) = syntax.and_then(|sp| style_at(sp, c.byte)) {
            s = s.patch(st);
        }
        // col_of counts cells starting before the byte. Comparing the
        // cell's start also handles matches inside a grapheme or cut tabs.
        while let [(_, bytes), rest @ ..] = *hits {
            if bytes.end > c.byte {
                break;
            }
            *hits = rest;
        }
        if hits
            .first()
            .is_some_and(|(_, bytes)| bytes.contains(&c.byte))
        {
            s = s.bg(pal.yellow).fg(pal.bg);
        }
        let (text, pad) = match c.glyph {
            Glyph::Text(g) => (g.to_string(), String::new()),
            Glyph::Tab => (" ".to_string(), " ".repeat(end - start - 1)),
            Glyph::Control => {
                s = s.fg(pal.muted).add_modifier(Modifier::DIM);
                ("?".to_string(), String::new())
            }
        };
        let pad_style = s;
        if caret.is_some_and(|cur| c.col == cur.col) {
            s = s.add_modifier(Modifier::REVERSED);
        }
        spans.push(Span::styled(text, s));
        if !pad.is_empty() {
            spans.push(Span::styled(pad, pad_style));
        }
        col = end;
    };
    match cells {
        Some(cells) => {
            for (c, start, end) in visible(cells, seg.from, shown_w) {
                push_cell(*c, start, end);
            }
        }
        None => {
            for (c, start, end) in display::visible_cells(&r.text, seg.from, shown_w) {
                push_cell(c, start, end);
            }
        }
    }
    if r.kind == RowKind::FileHeader && seg.to.is_none() {
        // The header's rule runs to the right edge.
        let end = seg.from + text_w;
        if end > col {
            spans.push(Span::styled("─".repeat(end - col), base));
        }
    }
    // A row with no cells (empty, or only a hidden trailing CR) still
    // shows the cursor.
    if caret.is_some() && !display::has_cells(&r.text) {
        spans.push(Span::styled(" ", base.add_modifier(Modifier::REVERSED)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans).style(base)), rect);
}

#[cfg(test)]
mod tests {
    use super::visible;

    fn cols(text: &str, from: usize, width: usize) -> Vec<usize> {
        let cells = crate::app::display::cells(text);
        visible(&cells, from, width)
            .map(|(_, start, _)| start)
            .collect()
    }

    #[test]
    fn visible_cuts_by_columns() {
        assert_eq!(cols("ab日cd", 1, 3), [1, 2]);
        assert_eq!(cols("ab日cd", 3, 2), [4], "a cut wide grapheme is dropped");
        assert_eq!(cols("\tx", 2, 1), [2], "a cut tab shows its remainder");
        assert_eq!(cols("\tx", 2, 4), [2, 4]);
        assert_eq!(cols("ab\tc", 0, 4), [0, 1, 2], "cut on the right too");
    }

    #[test]
    fn draw_row_streaming_is_pixel_identical_to_full_cells() {
        use super::{Pane, Seg, draw_row};
        use crate::app::display;
        use crate::app::test_support::fake_app;
        use crate::app::{Cursor, DiffRow, RowKind};
        use crate::vcs::LineKind;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::Rect;

        let (_tmp, app) = fake_app();
        let minified = "function a(b,c){return b+c;}".repeat(3600); // >100KB
        let texts: Vec<(&str, RowKind)> = vec![
            ("", RowKind::Line(LineKind::Added)),
            ("\r", RowKind::Line(LineKind::Added)),
            ("\u{200b}", RowKind::Line(LineKind::Added)),
            ("── a.rs ──", RowKind::FileHeader),
            ("    let x = 1; // ascii", RowKind::Line(LineKind::Context)),
            ("\t\tab\tcd", RowKind::Line(LineKind::Added)),
            ("ab日cd日本語ef", RowKind::Line(LineKind::Removed)),
            (
                "e\u{0301}a\u{0301}1\u{fe0f}\u{20e3}👨‍👩‍👧‍👦🇺🇸",
                RowKind::Line(LineKind::Added),
            ),
            ("a\tb\rc\x1b[0m\x7f\r", RowKind::Line(LineKind::Added)),
            (minified.as_str(), RowKind::Line(LineKind::Added)),
        ];
        for (text, kind) in texts {
            let row = DiffRow {
                kind,
                file: Some(0),
                hunk: Some(0),
                line: Some(0),
                text: text.to_string(),
            };
            let full = display::cells(&row.text);
            for (width, from, to, caret_col) in [
                (20u16, 0usize, None, Some(0usize)),
                (20, 3, None, Some(5)),
                (20, 1, Some(10), Some(1)),
                (6, 0, None, Some(0)), // text_w == 0 edge case
                (40, 0, None, None),
            ] {
                let make_pane = || Pane {
                    rows: &[],
                    hscroll: from,
                    hits: &[(0, 1..5)],
                    cursor: Some(0),
                    caret: caret_col.map(|col| Cursor { row: 0, col }),
                    sel: None,
                    comments: &[],
                    gutter: Box::new(|_| ("   1 ".to_string(), None)),
                    gutter_w: 6,
                    side: None,
                };
                let seg = Seg {
                    from,
                    to,
                    first: true,
                };
                let rect = Rect::new(0, 0, width, 1);

                let mut t_full = Terminal::new(TestBackend::new(width, 1)).unwrap();
                let p_full = make_pane();
                t_full
                    .draw(|f| draw_row(f, &app, &p_full, (0, &row, Some(&full)), rect, seg))
                    .unwrap();

                let mut t_stream = Terminal::new(TestBackend::new(width, 1)).unwrap();
                let p_stream = make_pane();
                t_stream
                    .draw(|f| draw_row(f, &app, &p_stream, (0, &row, None), rect, seg))
                    .unwrap();

                assert_eq!(
                    t_stream.backend().buffer(),
                    t_full.backend().buffer(),
                    "buffer mismatch for text len={} kind={kind:?} w={width} from={from} to={to:?}",
                    text.len()
                );

                // Also verify cells_in window path matches full cells.
                let text_w = (width as usize).saturating_sub(6);
                let shown_w = to.map_or(text_w, |t| (t - from).min(text_w));
                let win = display::cells_in(&row.text, from, from.saturating_add(shown_w));
                let mut t_win = Terminal::new(TestBackend::new(width, 1)).unwrap();
                let p_win = make_pane();
                t_win
                    .draw(|f| draw_row(f, &app, &p_win, (0, &row, Some(&win)), rect, seg))
                    .unwrap();
                assert_eq!(
                    t_win.backend().buffer(),
                    t_full.backend().buffer(),
                    "window buffer mismatch for text len={} kind={kind:?} w={width} from={from} to={to:?}",
                    text.len()
                );
            }
        }
    }
}
