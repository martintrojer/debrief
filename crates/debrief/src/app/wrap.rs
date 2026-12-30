//! Line wrapping in the unified diff (`[view] wrap`, `<leader>w`). A row
//! longer than the text columns breaks into screen lines at grapheme
//! starts, never inside one; continuation lines get a blank gutter. The
//! cursor stays a (row, display column); `scroll` is the first screen line
//! drawn, so the view can start inside a tall row and reach all of it.
//! Side by side never wraps.
//!
//! `lines` holds each row's first screen line (and the total last); it is
//! empty when the view does not wrap, and every lookup is then the
//! identity (a row is a line), so the scroll arithmetic in `motion.rs`
//! and the code that keeps the cursor's place on screen are the same code
//! either way.

use super::App;
use super::commit::CommitView;
use super::display;
use super::motion::Cell;

/// The start column of each screen line `cells` wraps into at `w` text
/// columns: a cell that would end past the line's last column starts the
/// next one. A cell wider than `w` sits alone on its line (and is cut
/// there).
pub(super) fn breaks(cells: &[Cell], w: usize) -> Vec<usize> {
    let w = w.max(1);
    if narrow(cells) {
        return (0..cells.len().max(1)).step_by(w).collect();
    }
    // A cell is a column or more wide: at one column, each is a line.
    if w == 1 {
        return cells.iter().map(|c| c.col).collect();
    }
    let mut out = Vec::new();
    starts(cells, w, |s| out.push(s));
    out
}

/// How many screen lines [`breaks`] gives, without building them.
#[cfg(test)]
fn height(cells: &[Cell], w: usize) -> usize {
    let w = w.max(1);
    match cells.last() {
        Some(c) if c.col + c.width > w => {
            if narrow(cells) {
                cells.len().div_ceil(w)
            } else if w == 1 {
                cells.len()
            } else {
                let mut n = 0;
                starts(cells, w, |_| n += 1);
                n
            }
        }
        _ => 1,
    }
}

/// Every cell is one column wide, so a cell's column is its index and the
/// lines start every `w` columns. Cells are adjacent and at least one
/// column wide (see [`super::display::cells`]), so the end of the last one
/// tells.
fn narrow(cells: &[Cell]) -> bool {
    cells.last().is_none_or(|c| c.col + c.width == cells.len())
}

/// [`breaks`] for any cells and `w >= 1`, each start given to `line`: one
/// walk over the cells, which jumps a line whose cells are all one column
/// wide. Cells are adjacent and at least one column wide, so a line takes
/// at most `w` of them, and exactly `w` when the `w`th still fits.
fn starts(cells: &[Cell], w: usize, mut line: impl FnMut(usize)) {
    line(0);
    // The line's first cell, and its column.
    let (mut i, mut start) = (0, 0);
    loop {
        let end = start + w;
        let fit = |c: &Cell| c.col + c.width <= end;
        if cells.get(i + (w - 1)).is_some_and(fit) {
            i += w;
        } else {
            // The first cell stays on its line even when wider than it.
            i += 1;
            while cells.get(i).is_some_and(fit) {
                i += 1;
            }
        }
        let Some(c) = cells.get(i) else { return };
        start = c.col;
        line(start);
    }
}

/// Widths [`LineCache`] keeps besides the one in use.
const CACHED_WIDTHS: usize = 3;

/// `lines` as built for recent text widths, oldest first, so going back to
/// a width (a resize, the sidebar peek, wrap off and on) does not rewrap
/// every row. Holds for the unified rows' cells: building rows clears it,
/// and side by side, where the sides swap cells, never fills it.
#[derive(Default)]
pub(super) struct LineCache(Vec<(usize, Vec<usize>)>);

impl LineCache {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    fn put(&mut self, w: usize, lines: Vec<usize>) {
        self.0.retain(|e| e.0 != w);
        if self.0.len() == CACHED_WIDTHS {
            self.0.remove(0);
        }
        self.0.push((w, lines));
    }

    fn take(&mut self, w: usize) -> Option<Vec<usize>> {
        let i = self.0.iter().position(|e| e.0 == w)?;
        Some(self.0.remove(i).1)
    }
}

/// A place for the cursor (see [`CommitView::nearest_place`]): a row, and
/// for a row taller than the view, the line of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Place {
    pub row: usize,
    pub line: Option<usize>,
}

impl CommitView {
    /// Rows wrap: wrapping is on and the layout is unified.
    pub(super) fn wrapping(&self) -> bool {
        self.wrap && !self.is_split()
    }

    /// Rebuild `lines` for the current rows, text width and layout when
    /// they changed (`lines_w` is the width they were built for). The view
    /// keeps its top row, and its place inside it.
    pub(super) fn relines(&mut self) {
        let w = self.text_w;
        let fresh = if self.wrapping() {
            self.lines_w == Some(w) && self.lines.len() == self.rows.len() + 1
        } else {
            self.lines.is_empty()
        };
        if fresh {
            return;
        }
        let top = self.row_at(self.scroll);
        let into = self.scroll - self.line(top).min(self.scroll);
        // Out of the cache before the outgoing lines go in, which could
        // evict it.
        let cached = self.wrapping().then(|| self.line_cache.take(w)).flatten();
        let old = std::mem::take(&mut self.lines);
        if let Some(old_w) = self.lines_w.take() {
            self.line_cache.put(old_w, old);
        }
        if self.wrapping() {
            self.lines = cached.unwrap_or_else(|| self.build_lines(w));
            self.lines_w = Some(w);
        }
        let top = top.min(self.last_row());
        self.scroll = self.line(top) + into.min(self.height_of(top) - 1);
    }

    /// `lines` for the current rows at `w` text columns.
    fn build_lines(&self, w: usize) -> Vec<usize> {
        let mut lines = Vec::with_capacity(self.rows.len() + 1);
        let mut at = 0;
        for r in &self.rows {
            lines.push(at);
            at += display::wrap_height(&r.text, w);
        }
        lines.push(at);
        lines
    }

    /// Screen lines in all rows.
    pub(super) fn total_lines(&self) -> usize {
        self.lines.last().copied().unwrap_or(self.rows.len())
    }

    /// The first screen line of `row`; past the last row, one line a row.
    pub(super) fn line(&self, row: usize) -> usize {
        match self.lines.get(row) {
            Some(&l) => l,
            None if self.lines.is_empty() => row,
            None => self.total_lines() + row.saturating_sub(self.rows.len()),
        }
    }

    /// Screen lines `row` takes (at least 1).
    pub(super) fn height_of(&self, row: usize) -> usize {
        (self.line(row + 1) - self.line(row)).max(1)
    }

    /// The row screen line `l` is on; past the last row, one line a row.
    pub(super) fn row_at(&self, l: usize) -> usize {
        if self.lines.is_empty() {
            return l;
        }
        let total = self.total_lines();
        if l >= total {
            return self.rows.len() + (l - total);
        }
        self.lines.partition_point(|&x| x <= l) - 1
    }

    /// The start column of each screen line of `row`: [`breaks`] when
    /// wrapping, else one line.
    pub fn segments(&self, row: usize) -> Vec<usize> {
        if !self.wrapping() {
            return vec![0];
        }
        let Some(r) = self.rows.get(row) else {
            return vec![0];
        };
        let w = self.text_w.max(1);
        let body = r.text.strip_suffix('\r').unwrap_or(&r.text);
        if display::is_printable_ascii(body.as_bytes()) {
            if body.is_empty() {
                return vec![0];
            }
            return (0..body.len()).step_by(w).collect();
        }
        breaks(self.cells(row), w)
    }

    /// The screen line the cursor is on.
    pub(super) fn cursor_line(&self) -> usize {
        let segs = self.segments(self.cur.row);
        let k = segs
            .partition_point(|&s| s <= self.cur.col)
            .saturating_sub(1);
        self.line(self.cur.row) + k
    }

    /// The last screen line on screen.
    pub(super) fn last_visible_line(&self) -> usize {
        (self.scroll + self.view_h.max(1))
            .min(self.total_lines())
            .saturating_sub(1)
    }

    /// Where a drag past the top (`top`) or bottom edge selects to: the
    /// place on screen nearest that edge (see [`Self::nearest_place`]),
    /// else the row on the edge's line; and the line it is on.
    pub(super) fn edge_place(&self, top: bool) -> (usize, usize) {
        let l = if top {
            self.scroll
        } else {
            self.last_visible_line()
        };
        match self.nearest_place(l, None) {
            Some(Place { row, line }) => (row, line.unwrap_or(l)),
            None => (self.row_at(l).min(self.last_row()), l),
        }
    }

    /// In a cursor row taller than the view, the cursor to the start of
    /// its screen line `l` (when `l` is in it).
    pub(super) fn onto_line(&mut self, l: usize) {
        let row = self.cur.row;
        if self.height_of(row) <= self.view_h.max(1) || self.row_at(l) != row {
            return;
        }
        let segs = self.segments(row);
        let k = (l - self.line(row)).min(segs.len() - 1);
        self.set_col(segs[k]);
    }

    /// The cursor is where [`Self::keep_visible`] leaves the view alone:
    /// its whole row on screen, or for a row taller than the view, its
    /// line.
    pub(super) fn cursor_shown(&self) -> bool {
        let (top, vh) = (self.scroll, self.view_h.max(1));
        let (start, h) = (self.line(self.cur.row), self.height_of(self.cur.row));
        let (lo, hi) = if h <= vh {
            (start, start + h)
        } else {
            let l = self.cursor_line();
            (l, l + 1)
        };
        lo >= top && hi <= top + vh
    }

    /// The place on screen nearest screen line `target` (above it on a
    /// tie) that [`Self::keep_visible`] accepts: a row wholly on screen,
    /// or a line on screen of a row taller than the view. With `avoid`
    /// (lines `lo..hi`, the comment box), only places off those lines.
    /// `None` when there is none.
    pub(super) fn nearest_place(
        &self,
        target: usize,
        avoid: Option<(usize, usize)>,
    ) -> Option<Place> {
        let (top, vh) = (self.scroll, self.view_h.max(1));
        let end = (top + vh).min(self.total_lines());
        let off = |a: usize, b: usize| avoid.is_none_or(|(lo, hi)| b <= lo || a >= hi);
        let dist = |a: usize, b: usize| {
            if target < a {
                a - target
            } else if target >= b {
                target + 1 - b
            } else {
                0
            }
        };
        // (distance, first line, place).
        let mut best: Option<(usize, usize, Place)> = None;
        let mut pick = |d: usize, a: usize, p: Place| {
            if best.is_none_or(|b| (d, a) < (b.0, b.1)) {
                best = Some((d, a, p));
            }
        };
        let mut row = self.row_at(top);
        while row <= self.last_row() && self.line(row) < end {
            let (a, h) = (self.line(row), self.height_of(row));
            if h > vh {
                // A tall row: its lines on screen (off `avoid`), the one
                // nearest the target.
                let (lo, hi) = (a.max(top), (a + h).min(end));
                let edges = avoid.map_or([None, None], |(l, h)| [l.checked_sub(1), Some(h)]);
                let near = [Some(target.clamp(lo, hi - 1))]
                    .into_iter()
                    .chain(edges)
                    .flatten()
                    .filter(|&l| l >= lo && l < hi && off(l, l + 1))
                    .min_by_key(|&l| (dist(l, l + 1), l));
                if let Some(l) = near {
                    pick(dist(l, l + 1), l, Place { row, line: Some(l) });
                }
            } else if a >= top && a + h <= end && off(a, a + h) {
                pick(dist(a, a + h), a, Place { row, line: None });
            }
            row += 1;
        }
        best.map(|b| b.2)
    }

    /// The cursor to `p`: its row at the desired column, or the line of a
    /// tall row at the cursor's column on screen.
    pub(super) fn go_to_place(&mut self, p: Place) {
        match p.line {
            Some(l) if l != self.cursor_line() => self.move_to_line(l),
            None if p.row != self.cur.row => self.move_to_row(p.row),
            _ => {}
        }
    }

    /// `row`'s first line is on screen.
    pub(super) fn row_shown(&self, row: usize) -> bool {
        let l = self.line(row);
        l >= self.scroll && l < self.scroll + self.view_h.max(1)
    }

    /// The cursor to screen line `l`: that line's row at the desired
    /// column. Within its own row, or into a row taller than the view, on
    /// line `l` itself at the cursor's column on screen (as vim's `gj`), so
    /// a move by lines also moves through a tall row.
    pub(super) fn move_to_line(&mut self, l: usize) {
        let row = self.row_at(l).min(self.last_row());
        if !self.wrapping() || (row != self.cur.row && self.height_of(row) <= self.view_h.max(1)) {
            return self.move_to_row(row);
        }
        let here = self.segments(self.cur.row);
        let k = here
            .partition_point(|&s| s <= self.cur.col)
            .saturating_sub(1);
        let on_screen = self.cur.col - here[k];
        let segs = self.segments(row);
        let k = l.saturating_sub(self.line(row)).min(segs.len() - 1);
        let mut col = segs[k] + on_screen;
        if let Some(&next) = segs.get(k + 1) {
            col = col.min(next - 1);
        }
        self.cur.row = row;
        self.set_col(col);
    }

    /// `H` `M` `L`: the place on screen nearest line `l` (see
    /// [`Self::nearest_place`], so the view does not move): a row at
    /// column 0, or a tall row's line at its start.
    pub(super) fn goto_screen_line(&mut self, l: usize) {
        match self.nearest_place(l, None) {
            Some(Place { row, line: None }) => self.goto_row(row),
            Some(Place { row, line: Some(l) }) => {
                self.cur.row = row;
                let segs = self.segments(row);
                let k = (l - self.line(row)).min(segs.len() - 1);
                self.set_col(segs[k]);
            }
            None => self.goto_row(self.row_at(l).min(self.last_row())),
        }
    }

    /// The comment box covers screen lines `lo..hi`: the cursor to the
    /// nearest place on screen off it (see [`Self::nearest_place`]), else
    /// the nearest place under it, else into the view.
    pub(super) fn keep_off_box(&mut self, lo: usize, hi: usize) {
        let cur = self.cursor_line();
        match self
            .nearest_place(cur, Some((lo, hi)))
            .or_else(|| self.nearest_place(cur, None))
        {
            Some(p) => self.go_to_place(p),
            None => {
                let l = cur.clamp(self.scroll, self.scroll + self.view_h.max(1) - 1);
                if l != cur {
                    self.move_to_line(l);
                }
            }
        }
    }

    /// Screen lines between the view's top and the cursor's row's first
    /// line: what a rebuild of the rows keeps.
    pub(super) fn screen_offset(&self) -> usize {
        self.line(self.cur.row).saturating_sub(self.scroll)
    }

    /// Scroll so the cursor's row starts `off` lines below the view's top.
    pub(super) fn set_screen_offset(&mut self, off: usize) {
        self.scroll = self
            .line(self.cur.row)
            .saturating_sub(off)
            .min(self.max_scroll());
    }

    /// The row on screen line `dy` (from the pane's top), the start column
    /// of that line within it (0 past the last row), and the next line's
    /// start when the row goes on.
    pub(super) fn screen_hit(&self, dy: usize) -> (usize, usize, Option<usize>) {
        let l = self.scroll + dy;
        let row = self.row_at(l);
        let segs = self.segments(row);
        let k = l.saturating_sub(self.line(row));
        let from = segs.get(k).copied().unwrap_or(0);
        (row, from, segs.get(k + 1).copied())
    }
}

impl App {
    /// `<leader>w`: wrap long rows, or scroll them sideways.
    pub(super) fn toggle_wrap(&mut self) {
        self.wrap = !self.wrap;
        self.set_status(match (self.wrap, self.commit_split()) {
            (true, false) => "wrap",
            (true, true) => "wrap (unified only)",
            (false, _) => "no wrap",
        });
    }

    /// The diff's rows wrap.
    pub fn commit_wraps(&self) -> bool {
        self.commit.as_ref().is_some_and(CommitView::wrapping)
    }

    /// The start column of each screen line of diff row `row`.
    pub fn commit_segments(&self, row: usize) -> Vec<usize> {
        self.commit
            .as_ref()
            .map_or_else(|| vec![0], |v| v.segments(row))
    }

    /// The first row drawn, and how many of its screen lines are above
    /// the view.
    pub fn commit_top(&self) -> (usize, usize) {
        self.commit.as_ref().map_or((0, 0), |v| {
            let row = v.row_at(v.scroll);
            (row, v.scroll - v.line(row).min(v.scroll))
        })
    }

    /// Screen lines in the diff's rows (its row count unless wrapping).
    pub fn commit_total_lines(&self) -> usize {
        self.commit.as_ref().map_or(0, CommitView::total_lines)
    }

    /// The screen lines (from the diff pane's top) of rows `lo..=hi`;
    /// they may lie outside the pane.
    pub(super) fn commit_screen_span(&self, lo: usize, hi: usize) -> (i64, i64) {
        let Some(v) = &self.commit else {
            return (lo as i64, hi as i64);
        };
        let top = v.scroll as i64;
        (v.line(lo) as i64 - top, v.line(hi + 1) as i64 - 1 - top)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::motion::row_cells;
    use crate::app::test_support::fake_app;
    use crate::vcs::CommitDiff;

    #[test]
    fn breaks_at_grapheme_starts() {
        assert_eq!(breaks(&row_cells("abcdefg"), 3), [0, 3, 6]);
        assert_eq!(breaks(&row_cells("abc"), 3), [0]);
        assert_eq!(breaks(&row_cells(""), 3), [0]);
        // A wide grapheme that would straddle the edge starts the next line.
        assert_eq!(breaks(&row_cells("ab日c"), 3), [0, 2]);
        // A tab wider than the line sits alone on it.
        assert_eq!(breaks(&row_cells("\tx"), 3), [0, 4]);
    }

    /// [`breaks`] as a walk over every cell: the definition.
    fn reference(cells: &[Cell], w: usize) -> Vec<usize> {
        let w = w.max(1);
        let mut out = vec![0];
        let mut start = 0;
        for c in cells {
            if c.col + c.width > start + w && c.col > start {
                start = c.col;
                out.push(start);
            }
        }
        out
    }

    #[test]
    fn breaks_and_height_match_a_walk_over_the_cells() {
        const PIECES: &[&str] = &[
            "a",
            "b",
            " ",
            "\t",
            "\r",
            "\x1b",
            "\x7f",
            "é",
            "日",
            "\u{301}",
            "\u{200b}",
            "👨\u{200d}👩",
            "🇸🇪",
        ];
        // xorshift: the same rows every run.
        let mut x = 0x2545_F491_4F6C_DD1D_u64;
        let mut n = |m: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % m as u64) as usize
        };
        for i in 0..3000 {
            // A third all one column wide.
            let kinds = if i % 3 == 0 { 3 } else { PIECES.len() };
            let s: String = (0..n(40)).map(|_| PIECES[n(kinds)]).collect();
            let c = row_cells(&s);
            for w in (0..12).chain([c.len(), c.len() + 1, 80]) {
                let want = reference(&c, w);
                assert_eq!(breaks(&c, w), want, "{s:?} at {w}");
                assert_eq!(height(&c, w), want.len(), "{s:?} at {w}");
            }
        }
    }

    /// A wrapping view of `lines` added to one file.
    fn view(app: &mut App, lines: &[&str]) {
        let n = lines.len();
        let mut patch = format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,{n} @@\n");
        for l in lines {
            patch += &format!("+{l}\n");
        }
        let v = app.commit.as_mut().unwrap();
        v.wrap = true;
        v.set_diff(CommitDiff {
            message: String::new(),
            files: crate::vcs::parse_unified(&patch),
        });
    }

    fn rewrap(v: &mut CommitView, w: usize) -> Vec<usize> {
        v.text_w = w;
        v.relines();
        let mut want = vec![0];
        for r in 0..v.rows.len() {
            want.push(want[r] + reference(v.cells(r), w).len());
        }
        assert_eq!(v.lines, want, "at {w}");
        want
    }

    #[test]
    fn width_cache_reuses_lines_until_the_rows_change() {
        let (_tmp, mut app) = fake_app();
        app.open_index(0);
        view(&mut app, &["abcdefghij", "\t日本語", "x"]);
        let v = app.commit.as_mut().unwrap();
        let at4 = rewrap(v, 4);
        let buf = v.lines.as_ptr();
        rewrap(v, 6);
        assert_eq!(rewrap(v, 4), at4);
        assert_eq!(v.lines.as_ptr(), buf, "a revisited width is not rebuilt");
        // Wrap off and on again keeps it too.
        v.wrap = false;
        v.relines();
        assert!(v.lines.is_empty());
        v.wrap = true;
        rewrap(v, 4);
        assert_eq!(v.lines.as_ptr(), buf);
        for w in 5..20 {
            rewrap(v, w);
            assert!(v.line_cache.0.len() <= CACHED_WIDTHS);
        }
        // A reload with as many rows but other text: nothing stale.
        rewrap(v, 4);
        rewrap(v, 6);
        view(&mut app, &["a", "b", "cdefghijklmnop"]);
        let v = app.commit.as_mut().unwrap();
        assert_ne!(rewrap(v, 4), at4);
        rewrap(v, 6);
        // Side by side and back rebuilds the rows.
        rewrap(v, 4);
        v.relayout(true, &mut []);
        assert!(v.lines.is_empty());
        // Nothing is cached there, so changing sides has nothing to drop.
        v.swap_side();
        v.relines();
        assert!(v.line_cache.0.is_empty());
        v.relayout(false, &mut []);
        rewrap(v, 4);
    }

    #[test]
    fn width_cache_holds_a_cycle_of_four_widths() {
        let (_tmp, mut app) = fake_app();
        app.open_index(0);
        view(&mut app, &["abcdefghij", "\t日本語", "x"]);
        let v = app.commit.as_mut().unwrap();
        for w in 40..44 {
            rewrap(v, w);
            // Spare room marks the buffer: a rebuild has none.
            v.lines.reserve(100);
        }
        for w in (40..44).chain(40..44) {
            rewrap(v, w);
            assert!(v.lines.capacity() >= 100, "rebuilt at {w}");
        }
    }

    #[test]
    fn height_matches_breaks() {
        for (s, w) in [
            ("abcdefg", 3),
            ("abc", 3),
            ("", 2),
            ("ab日c", 3),
            ("日日日", 1),
        ] {
            let c = row_cells(s);
            assert_eq!(height(&c, w), breaks(&c, w).len(), "{s:?} at {w}");
            assert_eq!(
                display::wrap_height(s, w),
                breaks(&c, w).len(),
                "wrap_height({s:?}, {w})"
            );
        }
    }

    #[test]
    fn wrap_height_matches_breaks_across_edge_cases() {
        let cases = [
            "",
            "\r",
            "abcdefg",
            "abcdefg\r",
            "\tx",
            "ab\tcd\tef",
            "a\r\nb\x1bc",
            "ab日cd",
            "日日日",
            "e\u{0301}a\u{200b}b",
            "👨‍👩‍👧‍👦🇺🇸1\u{fe0f}\u{20e3}",
        ];
        for s in cases {
            let c = row_cells(s);
            for w in 0..=10 {
                assert_eq!(
                    display::wrap_height(s, w),
                    breaks(&c, w).len(),
                    "wrap_height({s:?}, {w})"
                );
            }
        }
    }
}
