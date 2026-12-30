//! `/ ? n N` over the commit view's row text (ramble's search.rs, on rows
//! instead of a source map): literal, smartcase, hits as row + byte range.

use std::ops::Range;

use debrief_review::Side;

use super::commit::{CommitView, Row};
use super::display::{self, DisplayCell, col_of};
use super::motion::Cell;
use super::split::spans_both;
use super::{App, Mode};

/// (row, byte range in the row's text).
pub(crate) type ByteHit = (usize, Range<usize>);

/// Search state of the open commit.
#[derive(Debug, Clone, Default)]
pub(super) struct Search {
    pattern: String,
    /// Direction of the last search: `/` forward.
    forward: bool,
    /// The cursor side's hits (all hits in unified), sorted by row and byte.
    hits: Vec<ByteHit>,
    /// Side by side: the hits on the side the cursor is not on.
    other: Vec<ByteHit>,
    /// Hits on split rows spanning both panes, counted on the cursor's side.
    shared: Vec<ByteHit>,
    /// The prompt text while typing.
    prompt: Option<String>,
    /// The pattern before the prompt opened (restored by Esc).
    saved: Option<String>,
}

/// Literal matches of `pat` in `text`. Case-insensitive unless `pat` has
/// an uppercase letter (smartcase). Non-overlapping, in order.
pub fn find_all(text: &str, pat: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    Pattern::new(pat).for_each_match(text, |range| out.push(range));
    out
}

struct Pattern<'a> {
    text: &'a str,
    fold: bool,
    ascii: bool,
}

impl<'a> Pattern<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            fold: !text.chars().any(char::is_uppercase),
            ascii: text.is_ascii(),
        }
    }

    fn for_each_match(&self, text: &str, mut hit: impl FnMut(Range<usize>)) {
        let pat = self.text;
        if pat.is_empty() {
            return;
        }
        if !self.fold {
            for (i, m) in text.match_indices(pat) {
                hit(i..i + m.len());
            }
            return;
        }
        if self.ascii && text.is_ascii() {
            let text = text.as_bytes();
            let pat = pat.as_bytes();
            let mut i = 0;
            while let Some(window) = text.get(i..i + pat.len()) {
                if window.eq_ignore_ascii_case(pat) {
                    hit(i..i + pat.len());
                    i += pat.len();
                } else {
                    i += 1;
                }
            }
            return;
        }
        // A non-ASCII source can fold to ASCII (e.g. K matches k).
        let mut i = 0;
        while i < text.len() {
            let rest = &text[i..];
            let mut src = rest.char_indices();
            if pat.chars().all(|p| {
                matches!(src.next(), Some((_, c)) if c == p || c.to_lowercase().eq(p.to_lowercase()))
            }) {
                let end = i + src.next().map_or(rest.len(), |(j, _)| j);
                hit(i..end);
                i = end;
            } else {
                i += rest.chars().next().unwrap().len_utf8();
            }
        }
    }
}

impl Search {
    /// Side by side: the cursor changed sides.
    pub(super) fn swap_sides(&mut self) {
        std::mem::swap(&mut self.hits, &mut self.other);
    }
}

fn columns(rows: &[Row], hits: &[ByteHit], shared: &[ByteHit]) -> Vec<(usize, usize, usize)> {
    let mut out: Vec<_> = hits
        .iter()
        .chain(shared)
        .map(|(r, h)| {
            let t = &rows[*r].text;
            (*r, col_of(t, h.start), col_of(t, h.end))
        })
        .collect();
    if !shared.is_empty() {
        out.sort_unstable();
    }
    out
}

/// (row, old before new, match start byte).
type HitKey = (usize, bool, usize);

fn next_start(
    sources: &[(bool, &[ByteHit])],
    from: Option<HitKey>,
    forward: bool,
) -> Option<HitKey> {
    let candidates = sources.iter().filter_map(|&(new, hits)| {
        let key = |(row, range): &ByteHit| (*row, new, range.start);
        let i = match from {
            None if forward => 0,
            None => hits.len(),
            Some(from) if forward => hits.partition_point(|h| key(h) <= from),
            Some(from) => hits.partition_point(|h| key(h) < from),
        };
        if forward {
            hits.get(i)
        } else {
            hits[..i].last()
        }
        .map(key)
    });
    if forward {
        candidates.min()
    } else {
        candidates.max()
    }
}

struct SearchRow<'a> {
    cells: &'a [Cell],
    /// Absent when every byte of the displayed text starts a cell.
    layout: Option<Vec<DisplayCell<'a>>>,
}

impl<'a> SearchRow<'a> {
    fn new(v: &'a CommitView, row: usize, new: bool) -> Self {
        let (rows, cells) = match &v.split {
            Some(s) if new != (v.side == Side::New) => (&s.rows, &s.cells),
            _ => (&v.rows, &v.cells),
        };
        let text = rows.get(row).map_or("", |r| r.text.as_str());
        let cells = if row < rows.len() {
            let cache = cells.get_or_init(|| {
                (0..rows.len())
                    .map(|_| std::cell::OnceCell::new())
                    .collect()
            });
            cache[row]
                .get_or_init(|| super::motion::row_cells(text))
                .as_slice()
        } else {
            &[]
        };
        let body = text.strip_suffix('\r').unwrap_or(text);
        let layout = (cells.len() != body.len()).then(|| display::cells(text));
        Self { cells, layout }
    }

    fn byte(&self, i: usize) -> Option<usize> {
        self.cells
            .get(i)
            .map(|_| self.layout.as_ref().map_or(i, |layout| layout[i].byte))
    }

    /// A byte maps to the column of the first cell starting at or after it.
    fn index_at_byte(&self, byte: usize) -> usize {
        self.layout.as_ref().map_or_else(
            || byte.min(self.cells.len()),
            |cells| cells.partition_point(|c| c.byte < byte),
        )
    }

    /// Byte bounds for strict column comparisons. Starts inside a grapheme
    /// or in skipped zero-width text can map to the same column.
    fn boundary(&self, i: usize, forward: bool) -> usize {
        if forward {
            self.byte(i).unwrap_or(usize::MAX)
        } else {
            i.checked_sub(1)
                .and_then(|prev| self.byte(prev))
                .map_or(0, |b| b + 1)
        }
    }

    fn column(&self, i: usize) -> usize {
        self.cells.get(i).map_or_else(
            || self.cells.last().map_or(0, |c| c.col + c.width),
            |c| c.col,
        )
    }
}

impl App {
    /// The search prompt (`/foo` or `?foo`) while typing; on the log
    /// and the commit list also the filter prompt (`filter: foo`).
    pub fn search_prompt(&self) -> Option<String> {
        if self.screen == super::Screen::Log {
            return self.log_prompt();
        }
        if let Some(p) = self.log_prompt() {
            return Some(p);
        }
        let s = &self.commit.as_ref()?.search;
        let p = s.prompt.as_ref()?;
        Some(format!("{}{p}", if s.forward { '/' } else { '?' }))
    }

    /// Search hits as (row, first column, end column) of the row's text.
    pub fn search_hits(&self) -> Vec<(usize, usize, usize)> {
        let Some(v) = &self.commit else {
            return Vec::new();
        };
        columns(&v.rows, &v.search.hits, &v.search.shared)
    }

    /// Side by side: the search hits of one side, as [`App::search_hits`].
    pub fn split_search_hits(&self, side: Side) -> Vec<(usize, usize, usize)> {
        let Some(v) = &self.commit else {
            return Vec::new();
        };
        match &v.split {
            Some(s) if v.side != side => columns(&s.rows, &v.search.other, &v.search.shared),
            _ => self.search_hits(),
        }
    }

    /// Borrow byte hits in drawing order for unified rows or the given split pane.
    pub(crate) fn search_byte_hits(&self, side: Option<Side>) -> &[ByteHit] {
        self.commit.as_ref().map_or(&[], |v| {
            if side.is_some_and(|s| s != v.side) {
                &v.search.other
            } else {
                &v.search.hits
            }
        })
    }

    pub(crate) fn shared_search_byte_hits(&self) -> &[ByteHit] {
        self.commit.as_ref().map_or(&[], |v| &v.search.shared)
    }

    /// Recompute the hits of the active pattern over the current rows.
    pub(super) fn refresh_search(&mut self) {
        let Some(v) = &mut self.commit else { return };
        let s = &mut v.search;
        s.hits.clear();
        s.other.clear();
        s.shared.clear();
        let pat = Pattern::new(&s.pattern);
        if pat.text.is_empty() {
            return;
        }
        for (i, row) in v.rows.iter().enumerate() {
            let hits = if v.split.is_some() && spans_both(row.kind) {
                &mut s.shared
            } else {
                &mut s.hits
            };
            pat.for_each_match(&row.text, |range| hits.push((i, range)));
        }
        if let Some(split) = &v.split {
            for (i, row) in split
                .rows
                .iter()
                .enumerate()
                .filter(|(_, r)| !spans_both(r.kind))
            {
                pat.for_each_match(&row.text, |range| s.other.push((i, range)));
            }
        }
    }

    /// `/` (forward) or `?`: open the prompt.
    pub(super) fn search_start(&mut self, forward: bool) {
        let Some(v) = &mut self.commit else { return };
        v.search.saved = Some(v.search.pattern.clone());
        v.search.prompt = Some(String::new());
        v.search.forward = forward;
        self.mode = Mode::Search;
    }

    /// A typed character (or `None` for Backspace) in the prompt.
    pub(super) fn search_edit(&mut self, c: Option<char>) {
        let Some(v) = &mut self.commit else { return };
        let Some(prompt) = &mut v.search.prompt else {
            return;
        };
        match c {
            Some(c) => prompt.push(c),
            None if prompt.is_empty() => return self.search_cancel(),
            None => {
                prompt.pop();
            }
        }
        v.search.pattern = prompt.clone();
        self.refresh_search();
    }

    /// Pasted text (one line) appended to the prompt; the hits follow.
    pub(super) fn search_insert(&mut self, text: &str) {
        let Some(v) = &mut self.commit else { return };
        let Some(prompt) = &mut v.search.prompt else {
            return;
        };
        prompt.push_str(text);
        v.search.pattern = prompt.clone();
        self.refresh_search();
    }

    /// Enter: commit the pattern and jump to the first hit.
    pub(super) fn search_commit(&mut self) {
        self.mode = Mode::Normal;
        let Some(v) = &mut self.commit else { return };
        let typed = v.search.prompt.take().unwrap_or_default();
        let saved = v.search.saved.take();
        if typed.is_empty() {
            // An empty pattern repeats the last one, as in vim.
            if let Some(p) = saved {
                v.search.pattern = p;
            }
            self.refresh_search();
        }
        self.search_next(true, 1);
    }

    /// Esc in the prompt: close it and restore the previous pattern.
    pub(super) fn search_cancel(&mut self) {
        self.mode = Mode::Normal;
        let Some(v) = &mut self.commit else { return };
        v.search.prompt = None;
        if let Some(p) = v.search.saved.take() {
            v.search.pattern = p;
        }
        self.refresh_search();
    }

    /// `n` (`same`) / `N`, `count` times; wraps around the ends.
    pub(super) fn search_next(&mut self, same: bool, count: usize) {
        let Some(v) = &self.commit else { return };
        if v.search.pattern.is_empty() {
            self.set_status("no previous search");
            return;
        }
        let mine = v.split_side() == Some(Side::New);
        // A selection stays on its side.
        let other = if self.mode == Mode::Visual {
            &[][..]
        } else {
            &v.search.other
        };
        let sources = [
            (mine, v.search.hits.as_slice()),
            (!mine, other),
            (mine, &v.search.shared),
        ];
        let forward = v.search.forward == same;
        let Some(edge) = next_start(&sources, None, forward) else {
            let p = v.search.pattern.clone();
            self.set_status(format!("pattern not found: {p}"));
            return;
        };
        let (mut row, mut new) = (v.cur.row, mine);
        let mut layout = SearchRow::new(v, row, new);
        let mut index = layout.cells.partition_point(|c| c.col < v.cur.col);
        let mut wrapped = false;
        for _ in 0..count.max(1) {
            let from = (row, new, layout.boundary(index, forward));
            let (next_row, next_new, byte) = next_start(&sources, Some(from), forward)
                .unwrap_or_else(|| {
                    wrapped = true;
                    edge
                });
            if (next_row, next_new) != (row, new) {
                (row, new) = (next_row, next_new);
                layout = SearchRow::new(v, row, new);
            }
            index = layout.index_at_byte(byte);
        }
        let col = layout.column(index);
        let Some(v) = &mut self.commit else { return };
        if mine != new {
            v.swap_side();
        }
        v.cur.row = row;
        v.set_col(col);
        if wrapped {
            self.set_status(if forward {
                "search hit BOTTOM, continuing at TOP"
            } else {
                "search hit TOP, continuing at BOTTOM"
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smartcase_and_utf8() {
        assert_eq!(find_all("Foo foo FOO", "foo"), vec![0..3, 4..7, 8..11]);
        assert_eq!(find_all("Foo foo FOO", "Foo"), vec![0..3]);
        assert_eq!(find_all("é É x", "é"), vec![0..2, 3..5]);
        assert_eq!(find_all("KkK", "k"), vec![0..1, 1..2, 2..5]);
        assert_eq!(find_all("aAAaa", "aa"), vec![0..2, 2..4]);
        assert!(find_all("abc", "").is_empty());
    }
}
