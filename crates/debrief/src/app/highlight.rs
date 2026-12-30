//! Syntax highlighting of diff lines, per hunk as tuicr does it.
//!
//! Each hunk is highlighted on its own, from a fresh parser state, as two
//! runs: the old side (context and removed lines) and the new side
//! (context and added lines). Removed lines take their colours from the
//! old run, added and context lines from the new one, so a removed `/*`
//! never turns the added lines into a comment. A context line's old-run
//! colours are kept too, for the left side of side by side. A hunk that starts inside a
//! multi-line string or comment is coloured wrongly; tuicr accepts that.
//!
//! The result is foreground colours only, as byte ranges into
//! `DiffLine::text`; the add/remove row backgrounds stay the renderer's.
//! The syntect setup is ramble's (`render.rs`): two-face's syntax set and
//! the theme's `syntax` colours (`[theme] syntax`), passed in by the caller.
//!
//! A large diff takes seconds, so [`highlight_diff`] works on several
//! files at once and hands each over as it is ready, the file under the
//! cursor and those after it first, and the head of a long file before the
//! rest. A [`Job`] is its remote control; [`Cache`] keeps finished diffs.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ratatui::style::{Color, Modifier, Style};
use syntect::highlighting::{
    FontStyle, HighlightIterator, HighlightState, Highlighter, Theme as SyntaxTheme,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::vcs::{CommitDiff, Context, FileDiff, Hunk, LineKind};

/// A file with more diff lines than this is not highlighted.
pub const MAX_FILE_LINES: usize = 10_000;
/// A line longer than this (in bytes; minified code) is not highlighted.
pub const MAX_LINE_BYTES: usize = 2_000;
/// Only this much of a file's first line is searched for a shebang or a
/// mode line.
const MAX_FIRST_LINE_BYTES: usize = 256;
/// Most files highlighted at once.
const MAX_THREADS: usize = 8;
/// A file with more lines than this is first handed over up to here, then
/// again each time [`PARTIAL_GROWTH`] times as many lines are done.
const FIRST_PARTIAL: usize = 32;
const PARTIAL_GROWTH: usize = 4;

/// One line's colours: styles over byte ranges of its text, in order.
/// Shared: a context line's are mostly the same on both sides.
pub type Spans = Arc<[(Style, Range<usize>)]>;

/// Colours of one hunk, indexed like `Hunk::lines`; `None` is a plain
/// line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HunkSpans {
    /// Each line's colours: removed lines the old run's, the rest the new.
    pub lines: Vec<Option<Spans>>,
    /// A context line's colours in the old run (`None` on other lines).
    pub old: Vec<Option<Spans>>,
}

/// Colours of one file, indexed like `FileDiff::hunks`. Hunks, and lines
/// at the end of the last one, may be missing: plain, or not done yet.
pub type FileSpans = Arc<Vec<HunkSpans>>;

/// Colours of a whole diff, indexed like `CommitDiff::files`.
pub type DiffSpans = Vec<FileSpans>;

/// Files that got their colours, by index into `CommitDiff::files`. Each
/// replaces what came before for that file.
#[derive(Debug, Clone, Default)]
pub struct Batch {
    pub files: Vec<(usize, FileSpans)>,
    /// Nothing follows: the diff has all its colours.
    pub done: bool,
}

/// A running [`highlight_diff`], steered from another thread.
#[derive(Debug)]
pub struct Job {
    cancelled: AtomicBool,
    /// The file to go on from; out of range for none.
    focus: AtomicUsize,
}

impl Default for Job {
    fn default() -> Self {
        Job {
            cancelled: AtomicBool::new(false),
            focus: AtomicUsize::new(usize::MAX),
        }
    }
}

// Relaxed: both are hints on their own, no other data hangs on them.
impl Job {
    /// Stop within a line's work, without a further [`Batch`].
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Take `file` and those after it next.
    pub fn focus(&self, file: Option<usize>) {
        self.focus
            .store(file.unwrap_or(usize::MAX), Ordering::Relaxed);
    }
}

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(two_face::syntax::extra_newlines)
}

fn syntect_style(st: syntect::highlighting::Style) -> Style {
    let fg = st.foreground;
    let mut style = Style::new().fg(Color::Rgb(fg.r, fg.g, fg.b));
    if st.font_style.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if st.font_style.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if st.font_style.contains(FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

/// The syntax for `path`: by extension (as is, then lowercased), by file
/// name (`Makefile`), else by `first_line` (a shebang). `None` for plain
/// text.
fn syntax_for(path: &str, first_line: Option<&str>) -> Option<&'static SyntaxReference> {
    let ss = syntaxes();
    let p = Path::new(path);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let found = [ext.to_string(), ext.to_lowercase()]
        .iter()
        .filter(|e| !e.is_empty())
        .find_map(|e| ss.find_syntax_by_extension(e))
        .or_else(|| {
            (!name.is_empty())
                .then(|| ss.find_syntax_by_token(name))
                .flatten()
        })
        .or_else(|| first_line.and_then(|l| ss.find_syntax_by_first_line(head(l))));
    found.filter(|s| s.name != ss.find_syntax_plain_text().name)
}

/// The first [`MAX_FIRST_LINE_BYTES`] of `line`, cut between characters.
fn head(line: &str) -> &str {
    let mut end = line.len().min(MAX_FIRST_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    &line[..end]
}

/// The file's first line: the new side's line 1, else (a deleted or
/// emptied file, or an empty new line 1) the old side's. `None` when the
/// first hunk does not start at line 1 on either side.
fn first_line(f: &FileDiff) -> Option<&str> {
    let h = f.hunks.first()?;
    let line1 = |start: u32, side: LineKind| {
        (start == 1)
            .then(|| {
                h.lines
                    .iter()
                    .find(|l| l.kind == side || l.kind == LineKind::Context)
            })
            .flatten()
            .map(|l| l.text.as_str())
            .filter(|t| !t.is_empty())
    };
    line1(h.new_start, LineKind::Added).or_else(|| line1(h.old_start, LineKind::Removed))
}

/// Highlight the files of `diff`, several at once, and hand each to `emit`
/// as it is ready: in `order` (indices into `diff.files`), but from the
/// job's focus on first. A long file comes in growing parts. The last
/// batch, and only that, is `done`. Nothing is emitted when no line gets
/// colours (all plain text, or too large), nor once the job is cancelled.
///
/// Blocks until all is done; `emit` runs on any of the threads, one call
/// at a time.
pub fn highlight_diff(
    diff: &CommitDiff,
    order: &[usize],
    theme: &SyntaxTheme,
    job: &Job,
    emit: impl FnMut(Batch) + Send,
) {
    // The files that get colours, and for each file of the diff the first
    // of them at or after it.
    let mut todo = Vec::new();
    let mut from = vec![0; diff.files.len()];
    for &i in order {
        if job.cancelled() {
            return;
        }
        let Some(f) = diff.files.get(i) else { continue };
        from[i] = todo.len();
        if let Some(syntax) = file_syntax(f) {
            todo.push((i, f, syntax));
        }
    }
    let pending: Mutex<BTreeSet<usize>> = Mutex::new((0..todo.len()).collect());
    let next = || {
        let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
        let focus = job.focus.load(Ordering::Relaxed);
        let start = from.get(focus).copied().unwrap_or(0);
        let at = pending
            .range(start..)
            .next()
            .or_else(|| pending.first())
            .copied()?;
        pending.remove(&at);
        Some(todo[at])
    };
    // Counted and emitted under one lock, so `done` comes last.
    let out = Mutex::new((todo.len(), emit));
    let send = |i: usize, spans: Vec<HunkSpans>, whole: bool| {
        let mut out = out.lock().unwrap_or_else(PoisonError::into_inner);
        if job.cancelled() {
            return;
        }
        out.0 -= usize::from(whole);
        let done = out.0 == 0;
        (out.1)(Batch {
            files: vec![(i, Arc::new(spans))],
            done,
        });
    };
    let work = || {
        while !job.cancelled()
            && let Some((i, f, syntax)) = next()
        {
            let part = |spans: &[HunkSpans]| send(i, spans.to_vec(), false);
            if let Some(spans) = highlight_hunks(&f.hunks, syntax, theme, job, part) {
                send(i, spans, true);
            }
        }
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
        .min(todo.len());
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(work);
        }
        work();
    });
}

/// The syntax to highlight `f` with; `None` when all of it stays plain:
/// plain text, over [`MAX_FILE_LINES`], or no line within
/// [`MAX_LINE_BYTES`].
fn file_syntax(f: &FileDiff) -> Option<&'static SyntaxReference> {
    let total: usize = f.hunks.iter().map(|h| h.lines.len()).sum();
    let mut lines = f.hunks.iter().flat_map(|h| &h.lines);
    if total > MAX_FILE_LINES || !lines.any(|l| l.text.len() <= MAX_LINE_BYTES) {
        return None;
    }
    syntax_for(super::commit::file_path(f), first_line(f))
}

/// One side's parser and style state between lines.
#[derive(Clone, PartialEq, Eq)]
struct SideState {
    parse: ParseState,
    style: HighlightState,
}

impl SideState {
    /// The colours of the side's next line. A line that is too long is
    /// skipped: plain, and the state stays.
    fn line(&mut self, text: &str, highlighter: &Highlighter) -> Option<Spans> {
        if text.len() > MAX_LINE_BYTES {
            return None;
        }
        // The syntax set expects each line with its newline.
        let line = format!("{text}\n");
        let ops = self.parse.parse_line(&line, syntaxes()).ok()?;
        let mut out = Vec::new();
        let mut at = 0;
        for (st, piece) in HighlightIterator::new(&mut self.style, &ops, &line, highlighter) {
            let end = (at + piece.len()).min(text.len());
            if at < end {
                out.push((syntect_style(st), at..end));
            }
            at += piece.len();
        }
        Some(out.into())
    }
}

/// A file's hunks, each from a fresh state, the old side and the new side
/// apart. `part` gets what is done so far now and then (see
/// [`FIRST_PARTIAL`]). `None` when the job was cancelled.
fn highlight_hunks(
    hunks: &[Hunk],
    syntax: &SyntaxReference,
    theme: &SyntaxTheme,
    job: &Job,
    part: impl Fn(&[HunkSpans]),
) -> Option<Vec<HunkSpans>> {
    let highlighter = Highlighter::new(theme);
    let fresh = SideState {
        parse: ParseState::new(syntax),
        style: HighlightState::new(&highlighter, ScopeStack::new()),
    };
    let mut out: Vec<HunkSpans> = Vec::with_capacity(hunks.len());
    let mut done = 0;
    let mut next_part = FIRST_PARTIAL;
    for h in hunks {
        out.push(HunkSpans::default());
        let mut new = fresh.clone();
        // The old side's state; `None` while it is the same as the new
        // side's, so a context line is parsed once for both.
        let mut old: Option<SideState> = None;
        for l in &h.lines {
            if job.cancelled() {
                return None;
            }
            if done == next_part {
                part(&out);
                next_part *= PARTIAL_GROWTH;
            }
            let (line, old_ctx) = match l.kind {
                LineKind::Removed => {
                    let old = old.get_or_insert_with(|| new.clone());
                    (old.line(&l.text, &highlighter), None)
                }
                LineKind::Added => {
                    old.get_or_insert_with(|| new.clone());
                    (new.line(&l.text, &highlighter), None)
                }
                LineKind::Context => {
                    old.take_if(|o| *o == new);
                    let o = old.as_mut().map(|o| o.line(&l.text, &highlighter));
                    let n = new.line(&l.text, &highlighter);
                    let o = o.unwrap_or_else(|| n.clone());
                    (n, o)
                }
            };
            let hunk = out.last_mut()?;
            hunk.lines.push(line);
            hunk.old.push(old_ctx);
            done += 1;
        }
    }
    Some(out)
}

/// Whether `spans` can be the colours of `diff`: the same files, hunks and
/// line lengths.
pub fn fits(diff: &CommitDiff, spans: &DiffSpans) -> bool {
    let line = |l: &crate::vcs::DiffLine, s: &Option<Spans>| {
        s.as_ref()
            .is_none_or(|s| s.last().map_or(0, |(_, r)| r.end) == l.text.len())
    };
    let hunk = |h: &Hunk, s: &HunkSpans| {
        h.lines.len() == s.lines.len() && h.lines.iter().zip(&s.lines).all(|(l, s)| line(l, s))
    };
    diff.files.len() == spans.len()
        && diff.files.iter().zip(spans).all(|(f, s)| {
            // A file without colours has no hunks here.
            s.is_empty()
                || f.hunks.len() == s.len() && f.hunks.iter().zip(&**s).all(|(h, s)| hunk(h, s))
        })
}

/// What a cached diff is the colours of. Only for a commit: its ID stands
/// for its content, unlike the working copy's. The theme is not part of
/// it, as it is fixed for the life of the app (and its cache).
pub type CacheKey = (String, Context);

/// The colours of the last few commits shown, so going back to one costs
/// nothing.
#[derive(Debug, Default)]
pub struct Cache {
    /// With each one's size; the most recently used last.
    entries: VecDeque<(CacheKey, DiffSpans, usize)>,
}

impl Cache {
    /// Most commits kept.
    const MAX_ENTRIES: usize = 16;
    /// Most memory kept, for all of them.
    const MAX_BYTES: usize = 128 << 20;

    pub fn get(&mut self, key: &CacheKey) -> Option<DiffSpans> {
        let at = self.entries.iter().position(|(k, ..)| k == key)?;
        let entry = self.entries.remove(at)?;
        let spans = entry.1.clone();
        self.entries.push_back(entry);
        Some(spans)
    }

    /// Keep `spans`, dropping the least recently used to make room. One
    /// that is too large on its own is not kept.
    pub fn put(&mut self, key: CacheKey, spans: DiffSpans) {
        self.put_within(key, spans, Self::MAX_BYTES);
    }

    fn put_within(&mut self, key: CacheKey, spans: DiffSpans, max_bytes: usize) {
        self.entries.retain(|(k, ..)| *k != key);
        let size = heap_bytes(&spans);
        if size > max_bytes {
            return;
        }
        self.entries.push_back((key, spans, size));
        while self.entries.len() > Self::MAX_ENTRIES
            || self.entries.iter().map(|e| e.2).sum::<usize>() > max_bytes
        {
            self.entries.pop_front();
        }
    }
}

/// About how much memory `spans` hold.
fn heap_bytes(spans: &DiffSpans) -> usize {
    let line = |s: &Option<Spans>| s.as_ref().map_or(0, |s| 16 + size_of_val::<[_]>(s));
    let hunk = |h: &HunkSpans| {
        let slots = (h.lines.capacity() + h.old.capacity()) * size_of::<Option<Spans>>();
        // Colours shared by both sides count once.
        let old = h.old.iter().zip(&h.lines).filter(|(o, n)| match (o, n) {
            (Some(o), Some(n)) => !Arc::ptr_eq(o, n),
            _ => true,
        });
        slots + h.lines.iter().map(line).sum::<usize>() + old.map(|(o, _)| line(o)).sum::<usize>()
    };
    spans
        .iter()
        .map(|f| f.capacity() * size_of::<HunkSpans>() + f.iter().map(hunk).sum::<usize>())
        .sum::<usize>()
        + spans.capacity() * size_of::<FileSpans>()
}

/// The style `spans` give byte `b`, if any.
pub fn style_at(spans: &[(Style, Range<usize>)], b: usize) -> Option<Style> {
    let i = spans.partition_point(|(_, r)| r.end <= b);
    spans
        .get(i)
        .filter(|(_, r)| r.contains(&b))
        .map(|&(s, _)| s)
}

#[cfg(test)]
mod tests {
    fn theme() -> syntect::highlighting::Theme {
        crate::theme::Theme::default().syntax
    }

    use super::*;
    use crate::vcs::DiffLine;

    /// One file's colours; empty for a plain one.
    fn highlight_file(f: &FileDiff, theme: &SyntaxTheme) -> Vec<HunkSpans> {
        let diff = diff_of(vec![f.clone()]);
        let spans = colours(&diff, theme).pop().unwrap();
        Arc::unwrap_or_clone(spans)
    }

    fn diff_of(files: Vec<FileDiff>) -> CommitDiff {
        CommitDiff {
            message: String::new(),
            files,
        }
    }

    /// The batches of `diff`, its files in their own order.
    fn batches(diff: &CommitDiff, theme: &SyntaxTheme, job: &Job) -> Vec<Batch> {
        let order: Vec<usize> = (0..diff.files.len()).collect();
        let mut out = Vec::new();
        highlight_diff(diff, &order, theme, job, |b| out.push(b));
        out
    }

    fn colours(diff: &CommitDiff, theme: &SyntaxTheme) -> DiffSpans {
        let mut out = vec![FileSpans::default(); diff.files.len()];
        for (i, s) in batches(diff, theme, &Job::default())
            .into_iter()
            .flat_map(|b| b.files)
        {
            out[i] = s;
        }
        out
    }

    /// What the colours must be: syntect's own line highlighter, each side
    /// parsed in full on its own.
    fn reference(f: &FileDiff, theme: &SyntaxTheme) -> Vec<HunkSpans> {
        use syntect::easy::HighlightLines;
        let Some(syntax) = syntax_for(crate::app::commit::file_path(f), first_line(f)) else {
            return Vec::new();
        };
        let run = |hl: &mut HighlightLines, text: &str| -> Option<Spans> {
            if text.len() > MAX_LINE_BYTES {
                return None;
            }
            let line = format!("{text}\n");
            let mut at = 0;
            let mut out = Vec::new();
            for (st, piece) in hl.highlight_line(&line, syntaxes()).ok()? {
                let end = (at + piece.len()).min(text.len());
                if at < end {
                    out.push((syntect_style(st), at..end));
                }
                at += piece.len();
            }
            Some(out.into())
        };
        let hunk = |h: &Hunk| {
            let mut old = HighlightLines::new(syntax, theme);
            let mut new = HighlightLines::new(syntax, theme);
            let mut out = HunkSpans::default();
            for l in &h.lines {
                let o = (l.kind != LineKind::Added).then(|| run(&mut old, &l.text));
                let n = (l.kind != LineKind::Removed).then(|| run(&mut new, &l.text));
                let context = l.kind == LineKind::Context;
                out.old.push(o.clone().filter(|_| context).flatten());
                out.lines.push(n.or(o).flatten());
            }
            out
        };
        f.hunks.iter().map(hunk).collect()
    }

    fn line(kind: LineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old: None,
            new: None,
            text: text.into(),
            no_newline: false,
        }
    }

    fn file(path: &str, start: u32, lines: Vec<DiffLine>) -> FileDiff {
        FileDiff {
            old_path: Some(path.into()),
            new_path: Some(path.into()),
            binary: false,
            note: None,
            mode_change: None,
            copied: false,
            hunks: vec![Hunk {
                header: "@@".into(),
                old_start: start,
                new_start: start,
                lines,
            }],
        }
    }

    /// The colour of the first byte of `word` in line `l`.
    fn fg_of(spans: &[Option<Spans>], l: usize, text: &str, word: &str) -> Option<Color> {
        let b = text.find(word).unwrap();
        style_at(spans[l].as_ref()?, b)?.fg
    }

    #[test]
    fn rust_keywords_coloured_on_both_sides() {
        let lines = vec![
            line(LineKind::Removed, "fn old() -> u32 { 1 }"),
            line(LineKind::Added, "fn new() -> u32 { 2 }"),
            line(LineKind::Context, "let x = 3;"),
        ];
        let f = file("src/a.rs", 1, lines);
        let s = &highlight_file(&f, &theme())[0].lines;
        let rem = fg_of(s, 0, "fn old", "fn").unwrap();
        let add = fg_of(s, 1, "fn new", "fn").unwrap();
        let name = fg_of(s, 1, "fn new", "new").unwrap();
        assert_eq!(rem, add, "the keyword gets one colour on both sides");
        assert_ne!(add, name, "keyword and name differ");
        assert_eq!(fg_of(s, 2, "let x", "let"), Some(add));
    }

    #[test]
    fn a_hunk_starting_mid_function_still_highlights() {
        let lines = vec![
            line(LineKind::Context, "        let y = x + 1;"),
            line(LineKind::Context, "    }"),
            line(LineKind::Added, "    return y;"),
        ];
        let f = file("lib.rs", 40, lines);
        let s = &highlight_file(&f, &theme())[0].lines;
        let kw = fg_of(s, 2, "    return y;", "return").unwrap();
        let var = fg_of(s, 2, "    return y;", "y").unwrap();
        assert_ne!(kw, var);
        assert!(fg_of(s, 0, "        let y = x + 1;", "let").is_some());
    }

    #[test]
    fn the_sides_do_not_leak_into_each_other() {
        let lines = vec![
            line(LineKind::Removed, "/* opened"),
            line(LineKind::Added, "fn ok() {}"),
        ];
        let s = &highlight_file(&file("a.rs", 1, lines), &theme())[0].lines;
        let comment = fg_of(s, 0, "/* opened", "opened").unwrap();
        assert_ne!(fg_of(s, 1, "fn ok() {}", "fn"), Some(comment));
    }

    #[test]
    fn a_context_line_keeps_its_old_side_colours_too() {
        let lines = vec![
            line(LineKind::Removed, "/*"),
            line(LineKind::Added, "// head"),
            line(LineKind::Context, "int shared = 1;"),
        ];
        let h = &highlight_file(&file("x.c", 1, lines), &theme())[0];
        let t = "int shared = 1;";
        let new = fg_of(&h.lines, 2, t, "int").unwrap();
        let old = fg_of(&h.old, 2, t, "int").unwrap();
        let comment = fg_of(&h.lines, 1, "// head", "head").unwrap();
        assert_eq!(old, comment, "inside the old side's comment");
        assert_ne!(new, old, "the new side's keyword");
        assert!(h.old[0].is_none() && h.old[1].is_none(), "context only");
    }

    #[test]
    fn unknown_extension_and_shebang() {
        let f = file("notes.zzzz", 1, vec![line(LineKind::Added, "fn x() {}")]);
        assert!(highlight_file(&f, &theme()).is_empty());
        let f = file(
            "run",
            1,
            vec![
                line(LineKind::Added, "#!/bin/sh"),
                line(LineKind::Added, "echo hi"),
            ],
        );
        assert!(
            highlight_file(&f, &theme())[0].lines[1].is_some(),
            "shebang picks sh"
        );
        let f = file("Makefile", 5, vec![line(LineKind::Added, "all: x")]);
        assert!(highlight_file(&f, &theme())[0].lines[0].is_some());
    }

    #[test]
    fn a_deleted_or_emptied_script_uses_its_old_first_line() {
        let gone = vec![
            line(LineKind::Removed, "#!/bin/sh"),
            line(LineKind::Removed, "echo hello"),
        ];
        // `git rm run`: `@@ -1,2 +0,0 @@`.
        let mut f = file("run", 1, gone);
        f.hunks[0].new_start = 0;
        f.new_path = None;
        let s = &highlight_file(&f, &theme())[0].lines;
        assert!(s.iter().all(Option::is_some), "shell colours: {s:?}");
        let echo = fg_of(s, 1, "echo hello", "echo").unwrap();
        assert_ne!(fg_of(s, 1, "echo hello", "hello"), Some(echo));
        // The new line 1 is empty: the old one still decides.
        let f = file(
            "run",
            1,
            vec![
                line(LineKind::Removed, "#!/bin/sh"),
                line(LineKind::Added, ""),
                line(LineKind::Removed, "echo hello"),
            ],
        );
        assert!(highlight_file(&f, &theme())[0].lines[2].is_some());
    }

    #[test]
    fn caps_leave_lines_plain() {
        let long = "x".repeat(MAX_LINE_BYTES + 1);
        let f = file(
            "a.rs",
            1,
            vec![
                line(LineKind::Added, &long),
                line(LineKind::Added, "fn a() {}"),
            ],
        );
        let s = &highlight_file(&f, &theme())[0].lines;
        assert!(s[0].is_none());
        assert!(s[1].is_some());
        let many = (0..=MAX_FILE_LINES)
            .map(|_| line(LineKind::Added, "fn a() {}"))
            .collect();
        let s = highlight_file(&file("a.rs", 1, many), &theme());
        assert!(s.is_empty());
    }

    #[test]
    fn spans_cover_the_text_without_its_newline() {
        let text = "let s = \"hi\";\r";
        let s = &highlight_file(
            &file("a.rs", 1, vec![line(LineKind::Added, text)]),
            &theme(),
        )[0]
        .lines;
        let spans = s[0].as_ref().unwrap();
        assert_eq!(spans.first().unwrap().1.start, 0);
        assert_eq!(spans.last().unwrap().1.end, text.len());
        assert!(style_at(spans, text.len()).is_none());
    }

    /// Lines `kinds` (` `, `+`, `-`) over `text`, cycled `n` times.
    fn mixed(text: &str, kinds: &str, n: usize) -> Vec<DiffLine> {
        let texts: Vec<&str> = text.lines().collect();
        kinds
            .chars()
            .cycle()
            .zip(texts.iter().cycle())
            .take(n)
            .map(|(k, t)| {
                let kind = match k {
                    '+' => LineKind::Added,
                    '-' => LineKind::Removed,
                    _ => LineKind::Context,
                };
                line(kind, t)
            })
            .collect()
    }

    #[test]
    fn colours_are_those_of_each_side_parsed_alone() {
        let rust = include_str!("highlight.rs");
        let ts = "/* a\n * b */\nexport class A<T> {\n  f = `x ${y /* z */}\n  t`;\n\
                  \x20 g(): Promise<T> { return /re/g; }\n}\n// c\nconst s = 'q";
        // Sides that part at an opened comment or string, and meet again.
        let part = "a();\n/*\nb();\n*/\nc();\n\"\nd();\n\"\ne();";
        let mut files = Vec::new();
        for kinds in [" ", "+", "-", "  -+  ", " + -   ", "-- ++    ", "      +"] {
            files.push(file("a.rs", 1, mixed(rust, kinds, 120)));
            files.push(file("a.ts", 7, mixed(ts, kinds, 60)));
            files.push(file("a.c", 7, mixed(part, kinds, 90)));
        }
        // Several hunks: each starts afresh.
        let mut f = file("b.ts", 3, mixed(ts, " -+ ", 31));
        let more = file("b.ts", 90, mixed(part, "+  ", 40)).hunks;
        f.hunks.extend(more);
        files.push(f);
        // Deleted, renamed, a shebang, a line that is too long, plain.
        let mut f = file("gone.rs", 1, mixed(rust, "-", 40));
        f.new_path = None;
        files.push(f);
        let mut f = file("new.ts", 1, mixed(ts, "  -+", 40));
        f.old_path = Some("old.txt".into());
        files.push(f);
        files.push(file(
            "run",
            1,
            mixed("#!/bin/sh\nx=\"a\nb\"; echo $x", " +-", 30),
        ));
        let mut lines = mixed(part, " -+", 9);
        lines.insert(4, line(LineKind::Context, &"x ".repeat(MAX_LINE_BYTES)));
        files.push(file("long.c", 1, lines));
        files.push(file("notes.zzzz", 1, mixed(part, " +", 9)));
        let diff = diff_of(files);
        let got = colours(&diff, &theme());
        for (i, f) in diff.files.iter().enumerate() {
            assert!(
                *got[i] == reference(f, &theme()),
                "file {i} {:?}",
                f.new_path
            );
        }
        assert!(fits(&diff, &got));
    }

    #[test]
    fn a_context_line_is_shared_while_the_sides_agree() {
        let lines = mixed("a();\nb();\n/*\nc();\n*/\nd();", "  -   ", 6);
        let h = &highlight_file(&file("x.c", 1, lines), &theme())[0];
        let same = |i: usize| match (&h.old[i], &h.lines[i]) {
            (Some(o), Some(n)) => Arc::ptr_eq(o, n),
            _ => false,
        };
        assert!(same(0) && same(1), "before the change");
        assert!(!same(3), "inside the old side's comment");
    }

    #[test]
    fn a_long_file_comes_in_growing_parts_and_done_is_last() {
        let long = file("a.rs", 1, mixed("fn a() {}", "+", 600));
        let files = vec![
            long,
            file("b.zzzz", 1, mixed("x", "+", 3)),
            file("c.rs", 1, mixed("fn c() {}", "+", FIRST_PARTIAL)),
        ];
        let diff = diff_of(files);
        let got = batches(&diff, &theme(), &Job::default());
        let sizes = |file: usize| -> Vec<usize> {
            let of = got.iter().flat_map(|b| &b.files).filter(|f| f.0 == file);
            of.map(|(_, s)| s[0].lines.len()).collect()
        };
        assert_eq!(sizes(0), [32, 128, 512, 600]);
        assert_eq!(sizes(1), [0; 0], "plain: nothing to send");
        assert_eq!(sizes(2), [32], "no part that is all of it");
        let done: Vec<usize> = (0..got.len()).filter(|&i| got[i].done).collect();
        assert_eq!(done, [got.len() - 1]);
        let plain = diff_of(diff.files[1..2].to_vec());
        assert!(batches(&plain, &theme(), &Job::default()).is_empty());
    }

    #[test]
    fn a_cancelled_job_emits_nothing_more() {
        let files = (0..40).map(|_| file("a.rs", 1, mixed("fn a() {}", "+", 200)));
        let diff = diff_of(files.collect());
        let order: Vec<usize> = (0..40).collect();
        let job = Job::default();
        let mut n = 0;
        highlight_diff(&diff, &order, &theme(), &job, |b| {
            n += 1;
            assert!(!b.done);
            if n == 3 {
                job.cancel();
            }
        });
        assert_eq!(n, 3);
        assert!(batches(&diff, &theme(), &job).is_empty(), "nor starts");
    }

    #[test]
    fn the_focused_file_and_those_after_it_come_first() {
        let files = (0..60).map(|_| file("a.rs", 1, mixed("fn a() {}", "+", 20)));
        let diff = diff_of(files.collect());
        // Shown last to first.
        let order: Vec<usize> = (0..60).rev().collect();
        let first = |focus: Option<usize>| {
            let job = Job::default();
            job.focus(focus);
            let mut got = Vec::new();
            highlight_diff(&diff, &order, &theme(), &job, |b| got.push(b.files[0].0));
            assert_eq!(got.len(), 60, "all of them once");
            got[0]
        };
        // The threads race for the very first place.
        assert!(first(None) >= 60 - MAX_THREADS);
        assert!((30 - MAX_THREADS..=30).contains(&first(Some(30))));
        assert!(first(Some(99)) >= 60 - MAX_THREADS, "out of range: none");
    }

    #[test]
    fn the_first_line_is_searched_only_at_its_head() {
        assert_eq!(head("#!/bin/sh"), "#!/bin/sh");
        assert_eq!(head(&"x".repeat(1000)).len(), 256);
        // Two bytes each after the first: 256 falls inside one.
        assert_eq!(head(&format!("x{}", "é".repeat(500))).len(), 255);
        let sh = format!("#!/bin/sh {}", "é".repeat(50_000));
        let lines = vec![line(LineKind::Added, &sh), line(LineKind::Added, "echo hi")];
        let s = highlight_file(&file("run", 1, lines), &theme());
        assert!(s[0].lines[0].is_none(), "too long itself");
        assert!(s[0].lines[1].is_some());
    }

    #[test]
    fn the_cache_keeps_the_last_used_within_its_bounds() {
        let spans = |n: usize| {
            let diff = diff_of(vec![file("a.rs", 1, mixed("fn a() {}", "+", n))]);
            colours(&diff, &theme())
        };
        let key = |i: usize| (format!("c{i}"), Context::Default);
        let mut c = Cache::default();
        for i in 0..Cache::MAX_ENTRIES {
            c.put(key(i), spans(1));
        }
        assert!(c.get(&key(0)).is_some());
        assert!(c.get(&("c0".into(), Context::Full)).is_none());
        c.put(key(99), spans(1));
        assert!(c.get(&key(1)).is_none(), "the least recently used");
        assert!(c.get(&key(0)).is_some() && c.get(&key(99)).is_some());
        // By size: room for two of these, not three, nor for a large one.
        let max = heap_bytes(&spans(100)) * 5 / 2;
        let mut c = Cache::default();
        for i in 0..3 {
            c.put_within(key(i), spans(100), max);
        }
        assert!(c.get(&key(0)).is_none());
        assert!(c.get(&key(1)).is_some() && c.get(&key(2)).is_some());
        c.put_within(key(3), spans(1000), max);
        assert!(c.get(&key(3)).is_none() && c.get(&key(2)).is_some());
    }

    #[test]
    fn colours_of_another_diff_do_not_fit() {
        let diff = |text| diff_of(vec![file("a.rs", 1, mixed(text, " +", 4))]);
        let spans = colours(&diff("fn a() {}"), &theme());
        assert!(fits(&diff("fn a() {}"), &spans));
        assert!(!fits(&diff("fn ab() {}"), &spans));
        assert!(!fits(&diff_of(Vec::new()), &spans));
    }
}
