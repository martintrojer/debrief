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
    // Wrapping, the view may start inside its first row.
    let (top, mut skip) = app.commit_top();
    let wrap = app.commit_wraps();
    let mut y = 0;
    'rows: for (i, r) in rows.iter().enumerate().skip(top) {
        if y >= area.height {
            break;
        }
        let starts = if wrap {
            app.commit_segments(i)
        } else {
            vec![pane.hscroll]
        };
        let cells = display::cells(&r.text);
        for (k, &from) in starts.iter().enumerate().skip(std::mem::take(&mut skip)) {
            if y >= area.height {
                break 'rows;
            }
            let rect = Rect::new(area.x, area.y + y, area.width, 1);
            let seg = Seg {
                from,
                to: starts.get(k + 1).copied(),
                first: k == 0,
            };
            draw_row(frame, app, &pane, (i, r, &cells), rect, seg);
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

/// Draw screen line `seg` of row `i` of `p` (`r`, laid out as `cells`) in
/// the one-row `rect`.
pub(super) fn draw_row(
    frame: &mut Frame,
    app: &App,
    p: &Pane,
    (i, r, cells): (usize, &DiffRow, &[DisplayCell]),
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
    let mut shown = visible(cells, seg.from, shown_w).peekable();
    let mut hits = shown.peek().map_or(&[][..], |(first, _, _)| {
        let hits = if p.side.is_some() && spans_both(r.kind) {
            app.shared_search_byte_hits()
        } else {
            p.hits
        };
        let from = hits.partition_point(|(row, bytes)| (*row, bytes.end) <= (i, first.byte));
        let hits = &hits[from..];
        &hits[..hits.partition_point(|(row, _)| *row == i)]
    });
    let mut col = seg.from;
    for (c, start, end) in shown {
        if start > col {
            spans.push(Span::styled(" ".repeat(start - col), base));
        }
        let mut s = base;
        if let Some(st) = syntax.and_then(|sp| style_at(sp, c.byte)) {
            s = s.patch(st);
        }
        // col_of counts cells starting before the byte. Comparing the
        // cell's start also handles matches inside a grapheme or cut tabs.
        while let [(_, bytes), rest @ ..] = hits {
            if bytes.end > c.byte {
                break;
            }
            hits = rest;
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
    if caret.is_some() && cells.is_empty() {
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
}
