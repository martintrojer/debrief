//! Commit-view rendering: tabs, CR and control characters,
//! full-width row backgrounds, sidebar status letters, syntax colours. A fake `Vcs`
//! serves one commit with a hand-built diff.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use debrief::app::{App, Screen, StartOptions};
use debrief::theme::MOCHA;
use debrief::vcs::{
    self, CommitDiff, CommitInfo, Context, DiffLine, FileDiff, Hunk, Kind, LineKind, OpenOptions,
    Vcs,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;

struct Fake {
    root: PathBuf,
    diff: CommitDiff,
    summary: String,
}

impl Vcs for Fake {
    fn kind(&self) -> Kind {
        Kind::Git
    }
    fn root(&self) -> &Path {
        &self.root
    }
    fn open_options(&self) -> OpenOptions {
        OpenOptions::default()
    }
    fn log(&self, _: Option<&str>, _: usize) -> anyhow::Result<Vec<CommitInfo>> {
        Ok(vec![CommitInfo {
            commit: "c0ffee0000000000000000000000000000000000".into(),
            change: None,
            author: "t".into(),
            time: 0,
            summary: self.summary.clone(),
            parents: vec![],
        }])
    }
    fn show(&self, _: &str, _: Context) -> anyhow::Result<CommitDiff> {
        Ok(self.diff.clone())
    }
    fn stat(&self, _: &str) -> anyhow::Result<vcs::CommitStat> {
        anyhow::bail!("no stat")
    }
}

fn file(old: Option<&str>, new: Option<&str>, lines: Vec<DiffLine>) -> FileDiff {
    let hunks = if lines.is_empty() {
        vec![]
    } else {
        vec![Hunk {
            header: "@@ -1 +1 @@".into(),
            old_start: 1,
            new_start: 1,
            lines,
        }]
    };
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

fn line(kind: LineKind, n: u32, text: &str) -> DiffLine {
    let (old, new) = match kind {
        LineKind::Added => (None, Some(n)),
        LineKind::Removed => (Some(n), None),
        LineKind::Context => (Some(n), Some(n)),
    };
    DiffLine {
        kind,
        old,
        new,
        text: text.into(),
        no_newline: false,
    }
}

/// The app with the fake commit open (no message, so row 0 is the first
/// file header).
fn open(files: Vec<FileDiff>) -> (tempfile::TempDir, App) {
    open_with(files, true)
}

/// [`open`] with `[render] highlight` set to `highlight`.
fn open_with(files: Vec<FileDiff>, highlight: bool) -> (tempfile::TempDir, App) {
    open_full(files, highlight, "s", false)
}

/// The fake commit with log summary `summary`, `[view] header` = `header`.
fn open_full(
    files: Vec<FileDiff>,
    highlight: bool,
    summary: &str,
    header: bool,
) -> (tempfile::TempDir, App) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let fake = Fake {
        root,
        diff: CommitDiff {
            message: String::new(),
            files,
        },
        summary: summary.into(),
    };
    let mut opts = StartOptions::new(tmp.path().join("cache"));
    opts.config.render.highlight = highlight;
    opts.config.view.header = header;
    let mut app = App::new(Box::new(fake), opts).unwrap();
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.screen(), Screen::Commit(_)));
    (tmp, app)
}

fn keys(app: &mut App, s: &str) {
    for c in s.chars() {
        app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
}

fn draw(app: &mut App, w: u16, h: u16) -> Buffer {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| app.render(f)).unwrap();
    t.backend().buffer().clone()
}

fn text(buf: &Buffer, y: u16) -> String {
    (0..buf.area.width)
        .map(|x| buf[(x, y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// The screen row whose text contains `needle`.
fn row_of(buf: &Buffer, needle: &str) -> u16 {
    (0..buf.area.height)
        .find(|&y| text(buf, y).contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not on screen"))
}

/// The first text column of the diff pane (after sidebar and gutter),
/// found from a line whose text starts with `first`.
fn text_x(buf: &Buffer, y: u16, first: &str) -> u16 {
    let s = text(buf, y);
    let byte = s.rfind(first).unwrap();
    s[..byte].chars().count() as u16
}

/// Index of the diff row whose text is `t`.
fn diff_row(app: &App, t: &str) -> usize {
    app.commit_rows().iter().position(|r| r.text == t).unwrap()
}

/// Put the cursor on diff row `r` at column 0.
fn goto(app: &mut App, r: usize) {
    keys(app, "gg");
    if r > 0 {
        keys(app, &format!("{r}j"));
    }
    keys(app, "0");
}

#[test]
fn tabs_render_at_tab_stops_with_cursor_and_search_on_the_right_cells() {
    let (_tmp, mut app) = open(vec![file(
        Some("a.go"),
        Some("a.go"),
        vec![
            line(LineKind::Context, 1, "|x"),
            line(LineKind::Added, 2, "\tfoo\tbar"),
        ],
    )]);
    let r = diff_row(&app, "\tfoo\tbar");
    assert_eq!(
        app.commit_rows()[r].text,
        "\tfoo\tbar",
        "Row.text stays raw"
    );
    let buf = draw(&mut app, 100, 12);
    // Column 0 of the text, from the context line above.
    let x0 = text_x(&buf, row_of(&buf, "|x"), "|x");
    let y = row_of(&buf, "foo");
    let at = |x: u16| buf[(x0 + x, y)].symbol().to_string();
    assert_eq!(
        (0..11).map(at).collect::<String>(),
        "    foo bar",
        "tab to column 4, then from 7 to 8"
    );
    // The cursor walks the cells: l from the tab lands on f (column 4).
    goto(&mut app, r);
    keys(&mut app, "l");
    assert_eq!(app.commit_cursor().col, 4);
    let buf = draw(&mut app, 100, 12);
    assert_eq!(buf[(x0 + 4, y)].symbol(), "f");
    assert!(
        buf[(x0 + 4, y)]
            .style()
            .add_modifier
            .contains(Modifier::REVERSED)
    );
    // w then w: foo -> tab -> bar at column 8.
    keys(&mut app, "w");
    assert_eq!(app.commit_cursor().col, 8);
    // A search for "bar" highlights columns 8..11 and jumps there.
    keys(&mut app, "0/bar");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.search_hits(), vec![(r, 8, 11)]);
    assert_eq!(app.commit_cursor(), debrief::app::Cursor { row: r, col: 8 });
    keys(&mut app, "k");
    let buf = draw(&mut app, 100, 12);
    for x in 8..11 {
        assert_eq!(buf[(x0 + x, y)].style().bg, Some(MOCHA.yellow), "{x}");
    }
    assert_ne!(buf[(x0 + 7, y)].style().bg, Some(MOCHA.yellow));
}

#[test]
fn a_tab_cut_by_the_viewport_edge_keeps_its_search_hit_and_cursor() {
    // Width 79 leaves 67 text columns; `$` scrolls to 5, inside the tab
    // at 4..8, whose three visible columns stay highlighted.
    let raw = format!("aaaa\t{}", "Z".repeat(64));
    let (_tmp, mut app) = open(vec![file(
        Some("a"),
        Some("a"),
        vec![line(LineKind::Context, 1, &raw)],
    )]);
    draw(&mut app, 79, 12);
    let r = diff_row(&app, &raw);
    goto(&mut app, r);
    keys(&mut app, "/\t");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.search_hits(), vec![(r, 4, 8)]);
    keys(&mut app, "$");
    let buf = draw(&mut app, 79, 12);
    assert_eq!(app.commit_scroll().1, 5);
    let y = row_of(&buf, "ZZZ");
    let first_z = (0..79).find(|&x| buf[(x, y)].symbol() == "Z").unwrap();
    for x in first_z - 3..first_z {
        assert_eq!(buf[(x, y)].style().bg, Some(MOCHA.yellow), "{x}");
    }
    assert_ne!(buf[(first_z - 4, y)].style().bg, Some(MOCHA.yellow));

    // A pane narrower than the tab: the cursor on it stays visible.
    for width in 13..20 {
        let (_tmp, mut app) = open(vec![file(
            Some("a"),
            Some("a"),
            vec![line(LineKind::Added, 1, "\tX")],
        )]);
        let r = diff_row(&app, "\tX");
        goto(&mut app, r);
        let buf = draw(&mut app, width, 12);
        let reversed = (0..buf.area.height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .filter(|&p| buf[p].style().add_modifier.contains(Modifier::REVERSED))
            .count();
        assert_eq!(reversed, 1, "width {width}");
    }
}

#[test]
fn counted_search_steps_once_per_display_column() {
    let raw = "日\ta\u{301}\u{301}b a\u{301}\u{301}c a\u{301}\u{301}d";
    let (_tmp, mut app) = open_with(
        vec![file(
            Some("a"),
            Some("a"),
            vec![line(LineKind::Context, 1, raw)],
        )],
        false,
    );
    let r = diff_row(&app, raw);
    goto(&mut app, r);
    keys(&mut app, "/\u{301}");
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.commit_cursor().col, 5);
    keys(&mut app, "2n");
    assert_eq!(app.commit_cursor().col, 11);
    keys(&mut app, "2N");
    assert_eq!(app.commit_cursor().col, 5);
    keys(&mut app, "N");
    assert_eq!(app.commit_cursor().col, 11);
    assert_eq!(app.status(), "search hit TOP, continuing at BOTTOM");
}

#[test]
fn cr_and_control_characters() {
    let (_tmp, mut app) = open(vec![file(
        Some("a"),
        Some("a"),
        vec![
            line(LineKind::Context, 1, "|x"),
            line(LineKind::Context, 2, "a\tb\rc"),
            line(LineKind::Context, 3, "esc\x1b!"),
            line(LineKind::Context, 4, "crlf\r"),
        ],
    )]);
    let buf = draw(&mut app, 100, 12);
    let x0 = text_x(&buf, row_of(&buf, "|x"), "|x");
    let cells = |y: u16, n: u16| {
        (0..n)
            .map(|x| buf[(x0 + x, y)].symbol())
            .collect::<String>()
    };
    let y = row_of(&buf, "a   b");
    assert_eq!(cells(y, 8), "a   b?c ");
    let q = buf[(x0 + 5, y)].style();
    assert_eq!(q.fg, Some(MOCHA.muted));
    assert!(q.add_modifier.contains(Modifier::DIM));
    let y = row_of(&buf, "esc");
    assert_eq!(cells(y, 6), "esc?! ");
    assert!(
        buf[(x0 + 3, y)]
            .style()
            .add_modifier
            .contains(Modifier::DIM)
    );
    let y = row_of(&buf, "crlf");
    assert_eq!(cells(y, 6), "crlf  ", "a trailing CR is not drawn");
    // `$` stops on the f, not on an invisible CR cell.
    let r = diff_row(&app, "crlf\r");
    goto(&mut app, r);
    keys(&mut app, "$");
    assert_eq!(app.commit_cursor().col, 3);
    // Row text stays raw for yank and comments.
    assert_eq!(app.commit_rows()[r].text, "crlf\r");
}

#[test]
fn the_cursor_shows_on_a_blank_crlf_line() {
    let (_tmp, mut app) = open(vec![file(
        Some("a"),
        Some("a"),
        vec![line(LineKind::Added, 1, "\r")],
    )]);
    let r = diff_row(&app, "\r");
    goto(&mut app, r);
    let buf = draw(&mut app, 79, 12);
    let reversed = (0..buf.area.height)
        .flat_map(|y| (0..79).map(move |x| (x, y)))
        .filter(|&p| buf[p].style().add_modifier.contains(Modifier::REVERSED))
        .count();
    assert_eq!(reversed, 1);
}

#[test]
fn backgrounds_fill_the_pane_and_the_sign_is_coloured() {
    let (_tmp, mut app) = open(vec![file(
        Some("a"),
        Some("a"),
        vec![
            line(LineKind::Removed, 1, "x"),
            line(LineKind::Added, 1, "y"),
            line(LineKind::Context, 2, "z"),
        ],
    )]);
    let w = 100;
    let buf = draw(&mut app, w, 12);
    let last = w - 1;
    let del = row_of(&buf, "- x");
    let add = row_of(&buf, "+ y");
    let hunk = row_of(&buf, "@@ -1 +1 @@");
    let ctx = row_of(&buf, "  z");
    let header = row_of(&buf, "── a ──");
    assert_eq!(buf[(last, del)].style().bg, Some(MOCHA.del_bg));
    assert_eq!(buf[(last, add)].style().bg, Some(MOCHA.add_bg));
    assert_eq!(buf[(last, hunk)].style().bg, Some(MOCHA.hunk_bg));
    assert_ne!(buf[(last, ctx)].style().bg, Some(MOCHA.add_bg));
    // The cursor row (the header at first) is surface to the edge.
    assert_eq!(app.commit_cursor().row, 0);
    assert_eq!(buf[(last, header)].style().bg, Some(MOCHA.cursor_bg));
    assert_eq!(
        buf[(last, header)].symbol(),
        "─",
        "the rule runs to the edge"
    );
    // The sign is coloured.
    let sx = |y| {
        text(&buf, y)
            .chars()
            .position(|c| c == '+' || c == '-')
            .unwrap() as u16
    };
    assert_eq!(buf[(sx(add), add)].style().fg, Some(MOCHA.green));
    assert_eq!(buf[(sx(del), del)].style().fg, Some(MOCHA.red));
    // Moving the cursor onto the short added line paints it surface to
    // the edge.
    let r = diff_row(&app, "y");
    goto(&mut app, r);
    let buf = draw(&mut app, w, 12);
    assert_eq!(buf[(last, add)].style().bg, Some(MOCHA.cursor_bg));
    assert_eq!(buf[(last, del)].style().bg, Some(MOCHA.del_bg));
}

#[test]
fn sidebar_letters_mode_changes_and_empty_files() {
    let ctx = || vec![line(LineKind::Context, 1, "x")];
    let mut copy = file(Some("orig.rs"), Some("copy.rs"), ctx());
    copy.copied = true;
    let mut mode = file(Some("run.sh"), Some("run.sh"), vec![]);
    mode.mode_change = Some(("100644".into(), "100755".into()));
    let files = vec![
        file(None, Some("added.rs"), ctx()),
        file(Some("mod.rs"), Some("mod.rs"), ctx()),
        file(Some("gone.rs"), None, ctx()),
        file(Some("old.rs"), Some("new.rs"), vec![]),
        copy,
        mode,
    ];
    let (_tmp, mut app) = open(files);
    let buf = draw(&mut app, 100, 40);
    // Top-level files: the tree lists them alphabetically.
    let want = [
        ('A', "added.rs", MOCHA.green),
        ('C', "copy.rs", MOCHA.cyan),
        ('D', "gone.rs", MOCHA.red),
        ('M', "mod.rs", MOCHA.yellow),
        ('R', "new.rs", MOCHA.pink),
        ('M', "run.sh", MOCHA.yellow),
    ];
    for (y, (letter, path, color)) in want.into_iter().enumerate() {
        let y = y as u16;
        let s = text(&buf, y);
        let after_mark: String = s.chars().skip(1).collect();
        assert!(after_mark.starts_with(&format!("{letter} {path} ")), "{s}");
        assert_eq!(buf[(1, y)].style().fg, Some(color), "{s}");
    }
    let rows: Vec<_> = app.commit_rows().iter().map(|r| r.text.as_str()).collect();
    let i = rows
        .iter()
        .position(|t| t.contains("old.rs → new.rs"))
        .unwrap();
    assert_eq!(rows[i + 1], "(no content changes)");
    let i = rows
        .iter()
        .position(|t| *t == "── run.sh (mode 100644 → 100755) ──")
        .unwrap();
    assert_eq!(rows[i + 1], "(no content changes)");
}

#[test]
fn a_real_mode_change_is_labelled() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&root)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("run.sh"), "echo\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "a"]);
    git(&["update-index", "--chmod=+x", "run.sh"]);
    git(&["commit", "-q", "-m", "b"]);
    let v = vcs::open(&root, OpenOptions::default()).unwrap();
    let id = v.log(None, 1).unwrap()[0].commit.clone();
    let f = &v.show(&id, Context::Default).unwrap().files[0];
    assert_eq!(
        f.mode_change,
        Some(("100644".to_string(), "100755".to_string()))
    );
    assert!(f.hunks.is_empty());
}

fn rust_file(path: &str) -> FileDiff {
    file(
        Some(path),
        Some(path),
        vec![
            line(LineKind::Removed, 1, "fn old() {}"),
            line(LineKind::Added, 1, "fn new() {}"),
            line(LineKind::Context, 2, "\tlet s = \"a\tb\x1b\";"),
        ],
    )
}

#[test]
fn a_rust_hunk_gets_keyword_colours_under_the_row_backgrounds() {
    let (_tmp, mut app) = open(vec![rust_file("src/a.rs")]);
    let buf = draw(&mut app, 100, 12);
    let del = row_of(&buf, "fn old");
    let add = row_of(&buf, "fn new");
    let (xd, xa) = (text_x(&buf, del, "fn old"), text_x(&buf, add, "fn new"));
    let kw = buf[(xa, add)].style().fg;
    assert!(kw.is_some());
    assert_ne!(kw, Some(MOCHA.green), "a syntax colour, not the row's");
    assert_eq!(buf[(xd, del)].style().fg, kw, "the removed side too");
    assert_ne!(buf[(xa + 3, add)].style().fg, kw, "the name differs");
    assert_eq!(buf[(xa, add)].style().bg, Some(MOCHA.add_bg));
    assert_eq!(buf[(xd, del)].style().bg, Some(MOCHA.del_bg));

    // t9's display rules stay: a tab's cells share its span's colour; a
    // control character is still a dimmed `?`.
    let y = row_of(&buf, "let s");
    let x0 = text_x(&buf, y, "let s") - 4;
    let tab = buf[(x0, y)].style().fg;
    assert!(tab.is_some());
    for x in 1..4 {
        assert_eq!(buf[(x0 + x, y)].style().fg, tab, "tab cell {x}");
    }
    let s = text(&buf, y);
    let q = s.chars().position(|c| c == '?').unwrap() as u16;
    let qs = buf[(q, y)].style();
    assert_eq!(qs.fg, Some(MOCHA.muted));
    assert!(qs.add_modifier.contains(Modifier::DIM));
    // The tab inside the string takes the string's colour.
    let chars: Vec<char> = s.chars().collect();
    let a = chars.windows(2).position(|w| w == ['"', 'a']).unwrap() as u16 + 1;
    let b = chars.iter().position(|&c| c == 'b').unwrap() as u16;
    assert!(b > a + 1, "the tab spans cells");
    let string = buf[(a, y)].style().fg;
    assert_ne!(string, tab);
    for x in a..=b {
        assert_eq!(buf[(x, y)].style().fg, string, "string cell {x}");
    }

    // The cursor row keeps its background and reversed cell.
    let r = diff_row(&app, "fn new() {}");
    goto(&mut app, r);
    let buf = draw(&mut app, 100, 12);
    assert_eq!(buf[(xa + 3, add)].style().bg, Some(MOCHA.cursor_bg));
    assert!(
        buf[(xa, add)]
            .style()
            .add_modifier
            .contains(Modifier::REVERSED)
    );
}

#[test]
fn highlight_false_and_unknown_extensions_render_plain() {
    for (path, on) in [("src/a.rs", false), ("notes.zzzz", true)] {
        let (_tmp, mut app) = open_with(vec![rust_file(path)], on);
        let buf = draw(&mut app, 100, 12);
        let add = row_of(&buf, "fn new");
        let xa = text_x(&buf, add, "fn new");
        assert_eq!(buf[(xa, add)].style().fg, Some(MOCHA.green), "{path}");
        let del = row_of(&buf, "fn old");
        let xd = text_x(&buf, del, "fn old");
        assert_eq!(buf[(xd, del)].style().fg, Some(MOCHA.red), "{path}");
    }
}

fn header_file() -> Vec<FileDiff> {
    vec![file(
        Some("a.txt"),
        Some("a.txt"),
        vec![line(LineKind::Added, 1, "x")],
    )]
}

#[test]
fn the_header_centres_a_type_badge_and_the_subject_with_the_id_right() {
    let (_tmp, mut app) = open_full(header_file(), false, "feat(ui): a header row", true);
    let buf = draw(&mut app, 80, 10);
    let top = text(&buf, 0);
    assert!(top.ends_with(" c0ffee00"), "{top:?}");
    let x = top.find("feat(ui)").expect("badge") as u16;
    assert_eq!(buf[(x, 0)].style().bg, Some(MOCHA.green), "feat is green");
    let mid = top
        .find(" feat(ui)  a header row")
        .expect("badge then subject");
    let len = " feat(ui)  a header row ".len();
    assert!(
        (mid as i64 - (80 - len as i64) / 2).abs() <= 1,
        "centred: {top:?}"
    );
    // The diff starts under it.
    assert_eq!(row_of(&buf, "a.txt"), 1);
}

#[test]
fn a_plain_subject_has_no_badge_and_a_long_one_is_cut() {
    let (_tmp, mut app) = open_full(header_file(), false, "Fix: no, this is plain", true);
    let top = text(&draw(&mut app, 80, 10), 0);
    assert!(top.contains("Fix: no, this is plain"), "{top:?}");
    let long = "x".repeat(200);
    let (_tmp, mut app) = open_full(header_file(), false, &long, true);
    let top = text(&draw(&mut app, 60, 10), 0);
    assert!(top.contains('…') && top.ends_with(" c0ffee00"), "{top:?}");
}

#[test]
fn view_header_false_hides_the_header() {
    let (_tmp, mut app) = open_full(header_file(), false, "feat: x", false);
    let buf = draw(&mut app, 80, 10);
    assert!(!text(&buf, 0).contains("c0ffee00"));
    assert_eq!(row_of(&buf, "a.txt"), 0);
}

#[test]
fn an_empty_subject_hides_the_header() {
    let (_tmp, mut app) = open_full(header_file(), false, "  ", true);
    let buf = draw(&mut app, 80, 10);
    assert!(!text(&buf, 0).contains("c0ffee00"));
    assert_eq!(row_of(&buf, "a.txt"), 0, "the diff takes the row");
}

/// Drawing marks only the rows it paints; they are the rows a scan of the
/// whole diff marks, wherever the view is scrolled, unified, wrapped and
/// side by side.
#[test]
fn painted_review_markers_match_a_full_scan() {
    use debrief_review::{Comment, Rev, Review, Side};

    // Rows 0..90 by (old, new): context, removed and added lines, each
    // text unique and long enough to wrap.
    let (mut old, mut new) = (0, 0);
    let lines: Vec<DiffLine> = (0..90)
        .map(|i| {
            let kind = match i % 6 {
                1 => LineKind::Removed,
                2 | 3 => LineKind::Added,
                _ => LineKind::Context,
            };
            old += u32::from(kind != LineKind::Added);
            new += u32::from(kind != LineKind::Removed);
            DiffLine {
                kind,
                old: (kind != LineKind::Added).then_some(old),
                new: (kind != LineKind::Removed).then_some(new),
                text: format!(
                    "<{i:02}> {}",
                    "word ".repeat(if i % 4 == 0 { 50 } else { 1 })
                ),
                no_newline: false,
            }
        })
        .collect();
    let rev = |commit: &str| Rev {
        commit: commit.into(),
        change: None,
        summary: None,
        branch: None,
    };
    let here = "c0ffee0000000000000000000000000000000000";
    let on = |path: &str, side, lines| Comment::on_diff(path, rev(here), side, lines, "", "b");
    let mut file_comment = Comment::on_file("new.rs", 40..=40, "", "no side");
    file_comment.rev = Some(rev(here));
    let mut comments = vec![
        on("new.rs", Side::New, 2..=2),
        on("new.rs", Side::New, 20..=24),
        on("old.rs", Side::Old, 5..=5),
        on("old.rs", Side::Old, 50..=55),
        // Not marked: the old side of the new name, another file, commit.
        on("new.rs", Side::Old, 70..=70),
        on("other.rs", Side::New, 60..=60),
        Comment::on_diff("new.rs", rev("beef"), Side::New, 65..=65, "", "b"),
        file_comment,
    ];
    for (i, c) in comments.iter_mut().enumerate() {
        c.id = i as u64 + 1;
    }

    for (split, wrap) in [(false, false), (false, true), (true, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let cache = tmp.path().join("cache");
        Review::open(&cache, &root)
            .unwrap()
            .restore(&comments)
            .unwrap();
        let fake = Fake {
            root,
            diff: CommitDiff {
                message: String::new(),
                files: vec![file(Some("old.rs"), Some("new.rs"), lines.clone())],
            },
            summary: "s".into(),
        };
        let mut opts = StartOptions::new(cache);
        opts.config.render.highlight = false;
        opts.config.view.header = false;
        opts.config.view.sidebar = debrief::app::config::SidebarShow::Never;
        opts.config.view.wrap = wrap;
        opts.config.view.split_min_width = 60;
        if split {
            opts.config.view.layout = debrief::app::config::Layout::Split;
        }
        let (w, h) = (120, 14);
        let mut app = App::new(Box::new(fake), opts).unwrap();
        app.event(debrief::app::AppEvent::Resize(w, h));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.commit_split(), split, "{}", app.status());

        // The marked rows of each pane, and its first column.
        let panes = if split {
            let (l, r) = app.split_panes(ratatui::layout::Rect::new(0, 0, w, h - 1));
            vec![
                (
                    l.x,
                    l.right(),
                    app.split_rows(Side::Old).to_vec(),
                    app.split_marked_rows(Side::Old),
                ),
                (
                    r.x,
                    r.right(),
                    app.split_rows(Side::New).to_vec(),
                    app.split_marked_rows(Side::New),
                ),
            ]
        } else {
            vec![(0, w, app.commit_rows().to_vec(), app.review_marked_rows())]
        };
        assert!(panes.iter().all(|p| p.3.len() > 5), "comments mark rows");

        let mut seen = vec![std::collections::BTreeSet::new(); panes.len()];
        for _ in 0..app.commit_rows().len() {
            let buf = draw(&mut app, w, h);
            for (p, (x, end, rows, marked)) in panes.iter().enumerate() {
                for y in 0..h - 1 {
                    let s: String = (*x..*end).map(|x| buf[(x, y)].symbol()).collect();
                    let row = s.find('<').map(|at| {
                        let tag = &s[at..at + 4];
                        rows.iter().position(|r| r.text.starts_with(tag)).unwrap()
                    });
                    // Only a row's first screen line has its tag.
                    let want = row.is_some_and(|r| marked.contains(&r));
                    assert_eq!(
                        s.starts_with('●'),
                        want,
                        "split {split} wrap {wrap} pane {p} screen row {y}: {s}"
                    );
                    if want {
                        seen[p].extend(row);
                    }
                }
            }
            keys(&mut app, "j");
        }
        for (p, (.., marked)) in panes.iter().enumerate() {
            assert_eq!(seen[p].iter().copied().collect::<Vec<_>>(), *marked);
        }
    }
}

/// `]r` / `[r` stop on the first marked row of each comment, as a scan of
/// the rows finds it, with a batch large enough to be indexed: a renamed, a
/// deleted and an added file, unified, wrapped and on each side.
#[test]
fn jumps_stop_where_a_full_scan_finds_each_comment_first() {
    use debrief::app::review::NO_MORE_REVIEW;
    use debrief_review::{Comment, Rev, Review, Side};

    let long = "word ".repeat(40);
    let changed = |from: u32| {
        (from..from + 8)
            .flat_map(|n| {
                [
                    line(LineKind::Removed, n, "gone"),
                    line(LineKind::Added, n, &long),
                    line(LineKind::Context, n + 8, "same"),
                ]
            })
            .collect::<Vec<_>>()
    };
    let only = |kind| (1..9).map(|n| line(kind, n, "x")).collect::<Vec<_>>();
    let files = vec![
        file(Some("old.rs"), Some("new.rs"), changed(1)),
        file(Some("gone.rs"), None, only(LineKind::Removed)),
        file(None, Some("added.rs"), only(LineKind::Added)),
        // No line of it is marked: `[r` from the end starts off a target.
        file(Some("zz"), Some("zz"), vec![]),
    ];
    let here = "c0ffee0000000000000000000000000000000000";
    let sides = [
        ("new.rs", Some(Side::New)),
        ("new.rs", Some(Side::Old)), // marks nothing: not the old name
        ("new.rs", None),
        ("old.rs", Some(Side::Old)),
        ("old.rs", Some(Side::New)), // marks nothing: not the new name
        ("gone.rs", Some(Side::Old)),
        ("added.rs", Some(Side::New)),
    ];
    let comments: Vec<Comment> = (0..42)
        .map(|i| {
            let (path, side) = sides[i % sides.len()];
            let a = (i as u32 * 5) % 17 + 1;
            let mut c = Comment::on_file(path, a..=a + i as u32 % 3, "", "b");
            c.rev = Some(Rev {
                commit: here.into(),
                change: None,
                summary: None,
                branch: None,
            });
            c.side = side;
            c.id = i as u64 + 1;
            c
        })
        .collect();

    for (split, wrap) in [(false, false), (false, true), (true, false)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let cache = tmp.path().join("cache");
        Review::open(&cache, &root)
            .unwrap()
            .restore(&comments)
            .unwrap();
        let fake = Fake {
            root,
            diff: CommitDiff {
                message: String::new(),
                files: files.clone(),
            },
            summary: "s".into(),
        };
        let mut opts = StartOptions::new(cache);
        opts.config.view.wrap = wrap;
        opts.config.view.split_min_width = 60;
        if split {
            opts.config.view.layout = debrief::app::config::Layout::Split;
        }
        let mut app = App::new(Box::new(fake), opts).unwrap();
        app.event(debrief::app::AppEvent::Resize(120, 30));
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.commit_split(), split, "{}", app.status());

        for _ in 0..if split { 2 } else { 1 } {
            let mut want = std::collections::BTreeSet::new();
            for c in &comments {
                let first = (0..app.commit_rows().len())
                    .find(|&r| app.comments_at(r).iter().any(|x| x.id == c.id));
                want.extend(first);
            }
            let want: Vec<usize> = want.into_iter().collect();
            let at = (split, wrap, app.split_side());
            assert!(want.len() > 4, "{at:?}: {want:?}");

            for (start, jump) in [("gg", "]r"), ("G", "[r")] {
                keys(&mut app, start);
                let mut got = Vec::new();
                loop {
                    keys(&mut app, jump);
                    if app.status() == NO_MORE_REVIEW {
                        break;
                    }
                    got.push(app.commit_cursor().row);
                    assert!(got.len() <= want.len(), "{at:?} {jump}: {got:?}");
                }
                if jump == "[r" {
                    got.reverse();
                }
                assert_eq!(got, want, "{at:?} {jump}");
            }
            keys(&mut app, "gg3]r");
            assert_eq!(app.commit_cursor().row, want[2], "{at:?}");
            if split {
                app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            }
        }
    }
}

#[test]
fn minified_cjk_tabs_and_lazy_motions_across_unified_wrap_and_split() {
    let minified = format!("HEAD_{}_TAIL", "function a(b,c){return b+c;}".repeat(3600));
    assert!(minified.len() > 100_000);
    let files = vec![file(
        Some("mix.txt"),
        Some("mix.txt"),
        vec![
            line(LineKind::Removed, 1, "\tab日cd e\u{0301}x\r"),
            line(LineKind::Added, 1, &minified),
            line(LineKind::Context, 2, "   "),
            line(LineKind::Context, 3, "foo_bar baz+1"),
        ],
    )];
    let (_tmp, mut app) = open_with(files, false);

    // Unified render + horizontal scroll into the 100KB minified line.
    let min_row = diff_row(&app, &minified);
    goto(&mut app, min_row);
    let buf = draw(&mut app, 100, 14);
    assert!(text(&buf, row_of(&buf, "HEAD_")).contains("HEAD_function"));
    keys(&mut app, "$");
    assert_eq!(app.commit_cursor().col, minified.len() - 1);
    let buf = draw(&mut app, 100, 14);
    assert!(text(&buf, row_of(&buf, "_TAIL")).ends_with("_TAIL"));
    keys(&mut app, "0");
    assert_eq!(app.commit_cursor().col, 0);

    // Word and paragraph motions over lazy cells (blank row + word/punct classes).
    let tab_row = diff_row(&app, "\tab日cd e\u{0301}x\r");
    goto(&mut app, tab_row);
    keys(&mut app, "l");
    assert_eq!(app.commit_cursor().col, 4, "step past tab stop");
    keys(&mut app, "ll");
    assert_eq!(app.commit_cursor().col, 6, "land on CJK char");
    keys(&mut app, "l");
    assert_eq!(app.commit_cursor().col, 8, "step past 2-col CJK char");
    keys(&mut app, "}");
    assert_eq!(
        app.commit_rows()[app.commit_cursor().row].text,
        "   ",
        "paragraph forward lands on whitespace-only row"
    );
    keys(&mut app, "jw");
    assert_eq!(app.commit_cursor().col, 8, "word forward onto baz");
    keys(&mut app, "e");
    assert_eq!(app.commit_cursor().col, 10, "word end at z");
    keys(&mut app, "b");
    assert_eq!(app.commit_cursor().col, 8, "word back to b");

    // Wrap mode on the 100KB minified line.
    keys(&mut app, " w");
    assert!(app.commit_wraps());
    goto(&mut app, min_row);
    let buf = draw(&mut app, 80, 14);
    assert!(text(&buf, row_of(&buf, "HEAD_")).contains("HEAD_"));
    keys(&mut app, " w");
    assert!(!app.commit_wraps());

    // Split mode toggle + Tab side switch + motions on both sides.
    let buf_wide = draw(&mut app, 180, 14);
    assert!(buf_wide.area.width == 180);
    keys(&mut app, "t");
    assert!(app.commit_split());
    let buf = draw(&mut app, 180, 14);
    let y = row_of(&buf, "HEAD_");
    assert!(text(&buf, y).contains("ab日 cd"));
    assert!(text(&buf, y).contains("HEAD_"));
    app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    keys(&mut app, "$");
    assert_eq!(
        app.commit_cursor().col,
        12,
        "end of left side tab+CJK+combining line"
    );
    keys(&mut app, "t");
    assert!(!app.commit_split());
}
