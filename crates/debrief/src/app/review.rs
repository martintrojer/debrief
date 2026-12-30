//! The review batch in the app: the debrief-review
//! batch for `Vcs::root()`, shared with ramble, re-read at most once a
//! second from the tick. Comments made on the displayed commit mark their
//! rows in the gutter; `]r` / `[r` jump between them, `K` shows them.
//!
//! No re-anchoring: a comment marks rows only when its revision
//! is the displayed commit. A comment on an earlier version of a jj change
//! stays in the batch with its own revision and excerpt.
//!
//! On the working copy the markers are working-copy comments
//! (no revision, ramble's too) on the new side, and comments on the base
//! commit's old side.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use debrief_review::{Comment, Review, Side};

use ratatui::layout::Rect;
use unicode_width::UnicodeWidthChar;

use super::commit::{RowKind, file_path};
use super::{App, DiffRow, Mode};
use crate::session::WORKING;
use crate::vcs::{CommitDiff, DiffLine, FileDiff, LineKind};

/// The gutter marker.
pub const MARKER: char = '●';
/// How often the batch file is re-read.
pub const REVIEW_POLL: Duration = Duration::from_secs(1);
/// Status when `]r` / `[r` finds nothing on this commit.
pub const NO_REVIEW: &str = "No review comments on this commit";
/// Status when `]r` / `[r` is at the last / first comment.
pub const NO_MORE_REVIEW: &str = "No more review comments";
/// Status when there is no batch (the cache dir couldn't be read).
pub const NO_BATCH: &str = "No review batch";

/// `[ISSUE] ` for a typed comment, `""` for an untyped one.
pub fn kind_tag(c: &Comment) -> String {
    c.kind.as_deref().map_or(String::new(), |k| {
        format!("[{}] ", debrief_review::Kind::label(k))
    })
}

/// Comment `c` was made on `commit`: its revision is `commit`; on the
/// working copy (`working`) also every comment without a revision and
/// removed-line comments on its base commit `base`.
pub(super) fn made_on(c: &Comment, commit: &str, working: bool, base: Option<&str>) -> bool {
    match &c.rev {
        None => working,
        Some(rev) if rev.commit == commit => true,
        Some(rev) => working && c.side == Some(Side::Old) && base == Some(rev.commit.as_str()),
    }
}

/// The commits `c` was made on, as [`made_on`] has it (the working copy
/// is [`WORKING`]): its own, and for a removed line of the working copy's
/// base `base` the working copy too.
pub(super) fn made_on_keys<'a>(c: &'a Comment, base: Option<&str>) -> [Option<&'a str>; 2] {
    let Some(rev) = &c.rev else {
        return [Some(WORKING), None];
    };
    let on_base = c.side == Some(Side::Old) && base == Some(rev.commit.as_str());
    [Some(&rev.commit), on_base.then_some(WORKING)]
}

impl App {
    /// Open the batch for the repo root; a failure leaves the status.
    pub(super) fn review_open(&mut self) {
        match Review::open(&self.opts.cache_dir, self.vcs.root()) {
            Ok(r) => self.review = Some(r),
            Err(e) => self.set_status(format!("review: {e}")),
        }
        self.review_polled = Some(Instant::now());
    }

    /// The open batch.
    pub fn review(&self) -> Option<&Review> {
        self.review.as_ref()
    }

    /// Re-read the batch now; errors go to the status line.
    pub(super) fn review_reload(&mut self) {
        self.review_read(Review::reload);
    }

    fn review_read(&mut self, read: fn(&mut Review) -> std::io::Result<bool>) {
        if let Some(r) = &mut self.review
            && let Err(e) = read(r)
        {
            let msg = format!("review: {e}");
            self.set_status(msg);
        }
    }

    /// From the tick: poll the batch at most once per [`REVIEW_POLL`].
    pub(super) fn review_tick(&mut self, now: Instant) {
        if self.review.is_none() || self.review_polled.is_some_and(|t| now < t + REVIEW_POLL) {
            return;
        }
        self.review_polled = Some(now);
        self.review_read(Review::poll_reload);
        self.picker_refresh();
    }

    /// Comments made on the displayed commit.
    pub(crate) fn comments_here(&self) -> Vec<&Comment> {
        let (Some(r), Some(id)) = (&self.review, self.commit_id()) else {
            return Vec::new();
        };
        let working = self.viewing_working_copy();
        let base = working
            .then(|| self.working_base().ok().map(|b| b.commit))
            .flatten();
        r.comments()
            .iter()
            .filter(|c| made_on(c, id, working, base.as_deref()))
            .collect()
    }

    /// Whether diff row `row` lies in comment `c` (its file, side and line).
    pub(super) fn row_in(&self, row: usize, c: &Comment) -> bool {
        let side = self.split_side();
        self.row_in_side(self.commit_rows(), side, row, c)
    }

    /// [`App::row_in`] over `rows`: unified rows (`side` `None`), or one
    /// side by side's, where a comment marks only the side it is on.
    fn row_in_side(&self, rows: &[DiffRow], side: Option<Side>, row: usize, c: &Comment) -> bool {
        self.commit_diff()
            .is_some_and(|diff| row_covers(diff, rows, side, row, c))
    }

    /// Whether any of `cs` marks row `row` of `rows` (see
    /// [`App::row_in_side`]). Drawing asks this of the rows it paints only.
    pub(crate) fn row_marked(
        &self,
        rows: &[DiffRow],
        side: Option<Side>,
        row: usize,
        cs: &[&Comment],
    ) -> bool {
        cs.iter().any(|c| self.row_in_side(rows, side, row, c))
    }

    /// Comments on the displayed commit that cover diff row `row`.
    pub fn comments_at(&self, row: usize) -> Vec<&Comment> {
        self.comments_here()
            .into_iter()
            .filter(|c| self.row_in(row, c))
            .collect()
    }

    /// Every marked diff row, sorted.
    pub fn review_marked_rows(&self) -> Vec<usize> {
        let cs = self.comments_here();
        if cs.is_empty() {
            return Vec::new();
        }
        let (rows, side) = (self.commit_rows(), self.split_side());
        (0..rows.len())
            .filter(|&r| self.row_marked(rows, side, r, &cs))
            .collect()
    }

    /// Side by side: the marked rows of one side, sorted.
    pub fn split_marked_rows(&self, side: Side) -> Vec<usize> {
        let cs = self.comments_here();
        let rows = self.split_rows(side);
        if cs.is_empty() {
            return Vec::new();
        }
        (0..rows.len())
            .filter(|&r| self.row_marked(rows, Some(side), r, &cs))
            .collect()
    }

    /// Columns of the marker gutter: 1 while the commit has comments.
    pub fn review_gutter(&self) -> usize {
        usize::from(!self.comments_here().is_empty())
    }

    /// The status-line preview: `● `, the kind (`[ISSUE] `) and the first
    /// line of the first comment on the cursor row.
    pub fn review_preview(&self) -> Option<String> {
        let c = *self.comments_at(self.commit_cursor().row).first()?;
        Some(format!(
            "{MARKER} {}{}",
            kind_tag(c),
            c.body.lines().next().unwrap_or("")
        ))
    }

    /// Rows `]r` / `[r` stop on: the first marked row of each comment.
    fn review_targets(&self) -> Vec<usize> {
        let Some(diff) = self.commit_diff() else {
            return Vec::new();
        };
        let (rows, side) = (self.commit_rows(), self.split_side());
        let mut cs = self.comments_here();
        if let Some(shown) = side {
            cs.retain(|c| c.side.unwrap_or(Side::New) == shown);
        }
        // Scan linearly while cumulative row checks stay within one pass over
        // the diff (or for tiny batches), then build the index once for the
        // remaining comments so near-top batches stay O(pos) even on huge diffs.
        let mut targets = Vec::new();
        let mut budget = if cs.len() <= SCAN_COMMENTS {
            usize::MAX
        } else {
            rows.len()
        };
        let mut index: Option<LineIndex<'_>> = None;
        for c in cs {
            if let Some(idx) = &index {
                if let Some(r) = idx.first_row(c) {
                    targets.push(r);
                }
                continue;
            }
            let limit = rows.len().min(budget);
            let mut found = None;
            let mut checked = 0;
            for r in 0..limit {
                checked += 1;
                if row_covers(diff, rows, side, r, c) {
                    found = Some(r);
                    break;
                }
            }
            budget = budget.saturating_sub(checked);
            if let Some(r) = found {
                targets.push(r);
            } else if limit < rows.len() {
                let idx = index.insert(LineIndex::new(diff, rows, side));
                if let Some(r) = idx.first_row(c) {
                    targets.push(r);
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        targets
    }

    /// `]r` (true) / `[r`: the next / previous commented row.
    pub(super) fn review_jump(&mut self, forward: bool, count: usize) {
        let targets = self.review_targets();
        if targets.is_empty() {
            return self.set_status(NO_REVIEW);
        }
        let mut row = self.commit_cursor().row;
        let mut moved = false;
        for _ in 0..count.max(1) {
            let next = if forward {
                targets.iter().find(|&&r| r > row)
            } else {
                targets.iter().rev().find(|&&r| r < row)
            };
            match next {
                Some(&r) => {
                    row = r;
                    moved = true;
                }
                None => break,
            }
        }
        if !moved {
            return self.set_status(NO_MORE_REVIEW);
        }
        if let Some(v) = &mut self.commit {
            v.goto_row(row);
        }
    }

    /// `K`: every comment on the cursor row, `● line a` / `● lines a-b`
    /// (and its kind, `[ISSUE]`) over its body, in a popup. A row without
    /// comments shows the commit message instead.
    pub(super) fn review_hover(&mut self) {
        let cs = self.comments_at(self.commit_cursor().row);
        if cs.is_empty() {
            return self.message_popup();
        }
        let parts: Vec<String> = cs
            .iter()
            .map(|c| {
                let (a, b) = c.lines;
                let at = if a == b {
                    format!("line {a}")
                } else {
                    format!("lines {a}-{b}")
                };
                let head = format!("{MARKER} {at} {}", kind_tag(c));
                format!("{}\n{}", head.trim_end(), c.body.trim_end())
            })
            .collect();
        self.open_popup(PopupKind::Comments, parts.join("\n\n"));
    }

    /// `gK` (and `K` on a row without comments): the open commit's whole
    /// message in the popup.
    pub(super) fn message_popup(&mut self) {
        let msg = self
            .commit_diff()
            .map(|d| d.message.trim_end().to_string())
            .unwrap_or_default();
        if msg.trim().is_empty() {
            return self.set_status(NO_MESSAGE);
        }
        self.open_popup(PopupKind::Message, msg);
    }

    fn open_popup(&mut self, kind: PopupKind, text: String) {
        self.popup = Some(text);
        self.popup_kind = kind;
        self.popup_scroll = 0;
        self.mode = Mode::Popup;
    }

    /// The popup's title: ` review ` or ` message `.
    pub fn popup_title(&self) -> &'static str {
        match self.popup_kind {
            PopupKind::Comments => " review ",
            PopupKind::Message => " message ",
        }
    }

    /// The `K` popup's text while it is open.
    pub fn popup(&self) -> Option<&str> {
        self.popup.as_deref()
    }

    /// The `K` popup laid out for the current screen: its box, its text
    /// wrapped to the box, and the first visible line. The box grows with
    /// the wrapped line count up to the screen height minus 2 (one row of
    /// margin above and below). A commit message gets 72 text columns, the
    /// usual wrap width, so its lines don't re-wrap.
    pub fn popup_view(&self) -> Option<PopupView> {
        let text = self.popup.as_deref()?;
        let (sw, sh) = (self.size.0, self.size.1.saturating_sub(1));
        if sw < 6 || sh < 3 {
            return None;
        }
        let cap = match self.popup_kind {
            PopupKind::Comments => 72,
            PopupKind::Message => 74,
        };
        let w = sw.saturating_sub(4).clamp(1, cap);
        let lines = wrap(text, w.saturating_sub(2).max(1) as usize);
        let body = (lines.len() as u16).min(sh.saturating_sub(4)).max(1);
        let h = body + 2;
        let rect = Rect::new((sw - w) / 2, (sh - h) / 2, w, h);
        let max = lines.len().saturating_sub(body as usize);
        Some(PopupView {
            rect,
            scroll: self.popup_scroll.min(max),
            max_scroll: max,
            lines,
        })
    }

    /// `j` / `k` / `C-d` / `C-u` / `gg` / `G` in an overflowing popup.
    pub(super) fn popup_move(&mut self, m: PopupMove) {
        let Some(v) = self.popup_view() else { return };
        let half = ((v.rect.height as usize).saturating_sub(2) / 2).max(1);
        let s = v.scroll;
        self.popup_scroll = match m {
            PopupMove::Down => s + 1,
            PopupMove::Up => s.saturating_sub(1),
            PopupMove::HalfDown => s + half,
            PopupMove::HalfUp => s.saturating_sub(half),
            PopupMove::Top => 0,
            PopupMove::Bottom => v.max_scroll,
        }
        .min(v.max_scroll);
    }

    pub(super) fn popup_close(&mut self) {
        self.popup = None;
        self.popup_scroll = 0;
        if self.mode == Mode::Popup {
            self.mode = Mode::Normal;
        }
    }
}

/// The file, kind and line of diff row `row`; `None` for any other row.
fn row_line<'a>(
    diff: &'a CommitDiff,
    rows: &[DiffRow],
    row: usize,
) -> Option<(&'a FileDiff, LineKind, &'a DiffLine)> {
    let r = rows.get(row)?;
    let RowKind::Line(kind) = r.kind else {
        return None;
    };
    let fd = diff.files.get(r.file?)?;
    Some((fd, kind, fd.hunks.get(r.hunk?)?.lines.get(r.line?)?))
}

/// The paths a comment on `side` of file `fd` may name. The side's own
/// path: old-side comments match only the old path; new-side ones also the
/// display path older comments use.
fn side_paths(fd: &FileDiff, side: Side) -> [Option<&str>; 2] {
    match side {
        Side::Old => [fd.old_path.as_deref(), None],
        Side::New => [fd.new_path.as_deref(), Some(file_path(fd))],
    }
}

/// The number a `kind` line has on `side`, if it is on that side.
fn side_number(line: &DiffLine, kind: LineKind, side: Side) -> Option<u32> {
    match (side, kind) {
        (Side::New, LineKind::Added | LineKind::Context) => line.new,
        (Side::Old, LineKind::Removed | LineKind::Context) => line.old,
        _ => None,
    }
}

/// Whether diff row `row` of `rows` lies in comment `c` (its file, side and
/// line). A comment without a side is on the new one. `shown` is the side
/// `rows` are of, `None` unified.
fn row_covers(
    diff: &CommitDiff,
    rows: &[DiffRow],
    shown: Option<Side>,
    row: usize,
    c: &Comment,
) -> bool {
    let side = c.side.unwrap_or(Side::New);
    if shown.is_some_and(|s| s != side) {
        return false;
    }
    let Some((fd, kind, line)) = row_line(diff, rows, row) else {
        return false;
    };
    side_paths(fd, side).contains(&Some(c.path.as_str()))
        && side_number(line, kind, side).is_some_and(|n| (c.lines.0..=c.lines.1).contains(&n))
}

/// Up to this many comments are found by scanning the rows, one at a time,
/// rather than by building a [`LineIndex`].
const SCAN_COMMENTS: usize = 8;

/// `(line number, row)` pairs in row order with numbers that never drop.
type Run = Vec<(u32, usize)>;

/// The rows of one layout by the path, side and line number a comment
/// names, to find a comment's first row ([`row_covers`]) without a scan.
struct LineIndex<'a> {
    /// Usually one run per key; a path two files share (a copy's source)
    /// starts another.
    runs: HashMap<(&'a str, bool), Vec<Run>>,
}

impl<'a> LineIndex<'a> {
    fn new(diff: &'a CommitDiff, rows: &[DiffRow], shown: Option<Side>) -> Self {
        let mut runs: HashMap<(&str, bool), Vec<Run>> = HashMap::new();
        for row in 0..rows.len() {
            let Some((fd, kind, line)) = row_line(diff, rows, row) else {
                continue;
            };
            for side in [Side::Old, Side::New] {
                if shown.is_some_and(|s| s != side) {
                    continue;
                }
                let Some(n) = side_number(line, kind, side) else {
                    continue;
                };
                let [a, b] = side_paths(fd, side);
                for path in [a, b.filter(|&b| a != Some(b))].into_iter().flatten() {
                    let of = runs.entry((path, side == Side::Old)).or_default();
                    match of.last_mut() {
                        Some(run) if run.last().is_some_and(|&(last, _)| last <= n) => {
                            run.push((n, row));
                        }
                        _ => of.push(vec![(n, row)]),
                    }
                }
            }
        }
        LineIndex { runs }
    }

    /// The first row `c` covers: the runs are in row order, so the first
    /// with a line in its range has it.
    fn first_row(&self, c: &Comment) -> Option<usize> {
        let (a, b) = c.lines;
        let key = (c.path.as_str(), c.side == Some(Side::Old));
        self.runs.get(&key)?.iter().find_map(|run| {
            let &(n, row) = run.get(run.partition_point(|&(n, _)| n < a))?;
            (n <= b).then_some(row)
        })
    }
}

/// The status when `gK` finds no commit message.
pub const NO_MESSAGE: &str = "No commit message";

/// What the `K` popup holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupKind {
    /// The review comments on the cursor row.
    Comments,
    /// The open commit's message.
    Message,
}

/// Scrolling in the `K` popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupMove {
    Down,
    Up,
    HalfDown,
    HalfUp,
    Top,
    Bottom,
}

/// The `K` popup laid out (see [`App::popup_view`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupView {
    /// The box, borders included.
    pub rect: Rect,
    /// `text` wrapped to the inside of the box.
    pub lines: Vec<String>,
    /// The first visible line.
    pub scroll: usize,
    pub max_scroll: usize,
}

/// Word-wrap `text` to `width` columns, keeping its line breaks; a word
/// wider than `width` is split.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut cur = String::new();
        let mut w = 0;
        for word in line.split_inclusive(' ') {
            let ww: usize = word.chars().map(|c| c.width().unwrap_or(0)).sum();
            let fits = w + ww.min(width + 1) <= width + usize::from(word.ends_with(' '));
            if !fits && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
                w = 0;
            }
            for c in word.chars() {
                let cw = c.width().unwrap_or(0);
                if w + cw > width && !cur.is_empty() && c != ' ' {
                    out.push(std::mem::take(&mut cur));
                    w = 0;
                }
                cur.push(c);
                w += cw;
            }
        }
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use debrief_review::{Comment, Side};

    use super::{LineIndex, row_covers, wrap};
    use crate::app::commit::flatten_in;
    use crate::app::split::flatten_split_in;
    use crate::vcs::{CommitDiff, DiffLine, FileDiff, Hunk, LineKind};

    /// A file of three hunks from `from` on: context, changes on both
    /// sides, unequal change blocks, a missing final newline.
    fn file(old: Option<&str>, new: Option<&str>, from: u32) -> FileDiff {
        use LineKind::{Added as A, Context as C, Removed as R};
        let hunks = (0..3)
            .map(|h| {
                let (mut o, mut n) = (from + 30 * h, from + 30 * h + h);
                let kinds = [C, R, R, A, C, A, A, C, R, C];
                let lines = kinds.iter().filter(|&&k| match (old, new) {
                    (None, _) => k == A,
                    (_, None) => k == R,
                    _ => true,
                });
                let mut lines: Vec<DiffLine> = lines
                    .map(|&kind| {
                        let line = DiffLine {
                            kind,
                            old: (kind != A).then_some(o),
                            new: (kind != R).then_some(n),
                            text: "x".into(),
                            no_newline: false,
                        };
                        o += u32::from(kind != A);
                        n += u32::from(kind != R);
                        line
                    })
                    .collect();
                lines.last_mut().unwrap().no_newline = h == 2;
                Hunk {
                    header: "@@".into(),
                    old_start: from + 30 * h,
                    new_start: from + 30 * h + h,
                    lines,
                }
            })
            .collect();
        FileDiff {
            old_path: old.map(str::to_string),
            new_path: new.map(str::to_string),
            binary: false,
            hunks,
            note: None,
            mode_change: None,
            copied: false,
        }
    }

    #[test]
    fn the_line_index_finds_what_a_scan_of_every_layout_finds() {
        let diff = CommitDiff {
            message: "subject\n\nbody".into(),
            files: vec![
                file(Some("a"), Some("a"), 40),
                file(Some("old"), Some("new"), 1),
                file(Some("gone"), None, 1),
                file(None, Some("added"), 1),
                // A copy shares its source's old path with `a`'s own
                // change, at lower numbers: rows and numbers disagree.
                file(Some("a"), Some("copy"), 1),
            ],
        };
        let paths = ["a", "old", "new", "gone", "added", "copy", "?", "other"];
        // Every path and side with short ranges everywhere, some long, some
        // reversed.
        let mut comments = Vec::new();
        for path in paths {
            for side in [None, Some(Side::Old), Some(Side::New)] {
                for a in 0..=140 {
                    for len in [0, 2, 45] {
                        let mut c = Comment::on_file(path, a..=a + len, "", "b");
                        c.side = side;
                        comments.push(c);
                    }
                }
                let mut c = Comment::on_file(path, 1..=1, "", "b");
                c.lines = (50, 40);
                c.side = side;
                comments.push(c);
            }
        }
        for order in [[0, 1, 2, 3, 4], [4, 2, 0, 3, 1]] {
            let (left, right) = flatten_split_in(&diff, &order);
            let layouts = [
                (flatten_in(&diff, &order), None),
                (left, Some(Side::Old)),
                (right, Some(Side::New)),
            ];
            for (rows, shown) in &layouts {
                let index = LineIndex::new(&diff, rows, *shown);
                let mut found = 0;
                for c in &comments {
                    let scan = (0..rows.len()).find(|&r| row_covers(&diff, rows, *shown, r, c));
                    let at = (&c.path, c.side, c.lines);
                    assert_eq!(index.first_row(c), scan, "{shown:?} {order:?} {at:?}");
                    found += usize::from(scan.is_some());
                }
                assert!(found > 100, "{shown:?}: {found}");
            }
        }
    }

    #[test]
    fn wrap_breaks_between_words_and_splits_long_ones() {
        assert_eq!(wrap("aa bb cc", 5), ["aa bb ", "cc"]);
        assert_eq!(wrap("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(wrap("a\n\nb", 3), ["a", "", "b"]);
        assert_eq!(wrap("", 3), Vec::<String>::new());
    }
}
