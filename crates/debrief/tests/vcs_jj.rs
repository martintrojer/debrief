mod common;

use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use common::{
    JjEnv as Env, assert_same, bubbles_by_summary, bubbles_repo, check_bubbles_groups,
    check_bubbles_path, check_bubbles_sizes, check_bubbles_spine, graph_repo, have_jj, keys, press,
    rm, snapshot, summaries, summaries_of, w,
};
use crossterm::event::KeyCode;
use debrief::app::{App, AppEvent, Mode, RowKind, Screen, StartOptions};
use debrief::seen::{Seen, Status};
use debrief::vcs::{self, Context, Kind, LineKind, OpenOptions, Vcs};
use debrief_review::Side;

/// The strict read-only tests open without snapshots.
const NO_SNAPSHOT: OpenOptions = OpenOptions { snapshot: false };

/// first (a.txt), second (a.txt edit, new b.txt), then an empty `@`.
fn sample() -> Env {
    Env::with_history(
        &[
            ("first\n\nbody", vec![w("a.txt", "one\ntwo\n")]),
            ("second", vec![w("a.txt", "one\nTWO\n"), w("b.txt", "b\n")]),
        ],
        &[],
        2,
    )
}

#[test]
fn log_has_change_ids_and_parents() {
    if !have_jj() {
        return;
    }
    let e = sample();
    assert!(!e.root.join(".git").exists(), "not colocated");
    let v = vcs::open(&e.root.join("a.txt"), NO_SNAPSHOT).unwrap();
    assert_eq!(v.kind(), Kind::Jj);
    assert_eq!(v.root(), e.root);
    let log = v.log(Some("::@ ~ root()"), 200).unwrap();
    let summaries: Vec<_> = log.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, ["", "second", "first"]);
    for c in &log {
        assert_eq!(c.commit.len(), 40);
        let change = c.change.as_deref().unwrap();
        assert_eq!(change.len(), 32);
        assert!(change.bytes().all(|b| (b'k'..=b'z').contains(&b)));
        assert!(c.time > 1_600_000_000);
        assert_eq!(c.parents.len(), 1);
    }
    assert_eq!(log[0].parents[0], log[1].commit);
    assert_eq!(log[1].parents[0], log[2].commit);
    assert_eq!(v.log(Some("::@ ~ root()"), 1).unwrap().len(), 1);
}

/// Set in the child process [`default_log_is_every_ancestor_of_at`] runs.
const CHILD_REPO: &str = "DEBRIEF_TEST_JJ_REPO";

#[test]
fn default_log_is_every_ancestor_of_at() {
    if !have_jj() {
        return;
    }
    // The child: debrief's jj runs with the narrow config set below.
    if let Some(root) = std::env::var_os(CHILD_REPO) {
        let v = vcs::open(std::path::Path::new(&root), NO_SNAPSHOT).unwrap();
        let log = v.log(None, 200).unwrap();
        let summaries: Vec<_> = log.iter().map(|c| c.summary.as_str()).collect();
        // @, its five ancestors, then jj's root commit.
        assert_eq!(summaries, ["", "c5", "c4", "c3", "c2", "c1", ""]);
        assert!(log[6].commit.bytes().all(|b| b == b'0'), "{:?}", log[6]);
        return;
    }
    let msgs: Vec<_> = (1..=5).map(|i| format!("c{i}")).collect();
    let commits: Vec<_> = (1..=5)
        .map(|i| (msgs[i - 1].as_str(), vec![w("a.txt", format!("{i}\n"))]))
        .collect();
    let e = Env::with_history(&commits, &[("old", 2)], 5);
    // jj's own default log, with this config, is @ alone. Passed through
    // the environment: a repo-level jj config would live in the user's
    // config dir.
    let dir = e.root.parent().unwrap();
    let narrow = dir.join("narrow.toml");
    let cfg = std::fs::read_to_string(&e.cfg).unwrap();
    std::fs::write(&narrow, format!("{cfg}[revsets]\nlog = \"@\"\n")).unwrap();
    let narrow = narrow.to_str().unwrap();
    let xdg = dir.join("xdg");
    let env = [
        ("JJ_CONFIG", narrow),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
    ];
    let jj_default = common::sh_env(
        &e.root,
        "jj",
        &["log", "--no-graph", "-T", r#"description ++ "|""#],
        &env,
    );
    assert_eq!(jj_default, "|", "the fixture hides the ancestors");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "default_log_is_every_ancestor_of_at",
            "--nocapture",
        ])
        .env(CHILD_REPO, &e.root)
        .envs(env)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the child ran the test: {text}");
}

#[test]
fn show_parses_message_and_diff() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let log = v.log(Some("::@ ~ root()"), 200).unwrap();
    let second = v.show(&log[1].commit, Context::Default).unwrap();
    assert_eq!(second.message, "second");
    let names: Vec<_> = second
        .files
        .iter()
        .map(|f| (f.old_path.as_deref(), f.new_path.as_deref()))
        .collect();
    assert_eq!(
        names,
        [(Some("a.txt"), Some("a.txt")), (None, Some("b.txt"))]
    );
    let l = &second.files[0].hunks[0].lines;
    assert!(
        l.iter()
            .any(|l| l.kind == LineKind::Added && l.text == "TWO")
    );
    let first = v.show(&log[2].commit, Context::Default).unwrap();
    assert_eq!(first.message, "first\n\nbody");
    // The empty working-copy commit has no files.
    assert!(
        v.show(&log[0].commit, Context::Default)
            .unwrap()
            .files
            .is_empty()
    );
}

#[test]
fn colocated_repo_opens_as_jj() {
    if !have_jj() {
        return;
    }
    assert!(!Env::new(false).root.join(".git").exists());
    let e = Env::new(true);
    assert!(e.root.join(".git").exists());
    e.write("a.txt", "a\n");
    e.jj(&["--quiet", "commit", "-m", "one"]);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    assert_eq!(v.kind(), Kind::Jj);
    assert_eq!(v.root(), e.root);
    let log = v.log(Some("::@ ~ root()"), 10).unwrap();
    assert_eq!(log[1].summary, "one");
}

#[test]
fn log_and_show_do_not_write() {
    if !have_jj() {
        return;
    }
    let e = sample();
    // Leave a working-copy edit jj has not snapshotted yet.
    e.write("dirty.txt", "dirty\n");
    let ops = e.op_count();
    let before = snapshot(&e.root.join(".jj"));
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    for c in v.log(None, 200).unwrap() {
        v.show(&c.commit, Context::Default).unwrap();
    }
    v.log(Some("::@"), 200).unwrap();
    assert_same(&before, &snapshot(&e.root.join(".jj")));
    assert_eq!(e.op_count(), ops);
}

fn diverge_op_heads(e: &Env) {
    let op = e
        .jj(&[
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-n1",
            "-T",
            "id",
        ])
        .trim()
        .to_string();
    let at = format!("--at-op={op}");
    for m in ["x1", "x2"] {
        e.jj(&[
            "--ignore-working-copy",
            &at,
            "--quiet",
            "describe",
            "-r",
            "@-",
            "-m",
            m,
        ]);
    }
    assert_eq!(e.op_heads().len(), 2, "expected divergent op heads");
}

#[test]
fn divergent_op_heads_are_left_alone() {
    if !have_jj() {
        return;
    }
    let e = sample();
    diverge_op_heads(&e);
    let heads = e.op_heads();
    let before = snapshot(&e.root.join(".jj"));
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    // We refuse rather than let jj merge (or lock) the op heads.
    let err = format!("{:#}", v.log(None, 10).err().unwrap());
    assert!(err.contains("divergent jj operation heads"), "{err}");
    assert!(
        v.show("0000000000000000000000000000000000000000", Context::Default)
            .is_err()
    );
    assert_eq!(e.op_heads(), heads);
    assert_same(&before, &snapshot(&e.root.join(".jj")));
}

#[test]
fn interactive_startup_loads_the_log_after_reconciling_op_heads() {
    if !have_jj() {
        return;
    }
    let e = sample();
    diverge_op_heads(&e);
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let opts = StartOptions::new(e.root.parent().unwrap().join("cache"));
    let mut app = App::new_with_sender(v, opts, tx).expect("startup while the heads diverge");
    assert!(app.rows().is_empty(), "no readable pin at startup");
    app.event(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
    assert_eq!(e.op_heads().len(), 1);
    assert_eq!(app.working_row_index(), Some(0));
    assert!(app.rows().iter().any(|r| r.info.summary == "first"));
}

fn interactive(e: &Env, path: Option<&str>) -> (App, Receiver<AppEvent>) {
    let mut opts = StartOptions::new(e.root.parent().unwrap().join("cache"));
    opts.path = path.map(str::to_string);
    opts.config.render.highlight = false;
    opts.config.view.stats = false;
    let (tx, rx) = mpsc::channel();
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    (App::new_with_sender(v, opts, tx).unwrap(), rx)
}

fn receive(rx: &Receiver<AppEvent>) -> AppEvent {
    let event = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    match &event {
        AppEvent::JjSnapshotFinished(Ok(())) | AppEvent::Loaded { result: Ok(_), .. } => event,
        _ => panic!("unexpected worker event: {event:?}"),
    }
}

fn snapshot_finished(rx: &Receiver<AppEvent>) -> AppEvent {
    let event = receive(rx);
    assert!(
        matches!(event, AppEvent::JjSnapshotFinished(_)),
        "{event:?}"
    );
    event
}

fn open_at(app: &mut App, rx: &Receiver<AppEvent>) {
    keys(app, "gg");
    assert_eq!(app.working_row_index(), Some(app.cursor()));
    press(app, KeyCode::Enter);
    // Enter queues one snapshot and one diff load. Neither changes this clean pin.
    for _ in 0..2 {
        app.event(receive(rx));
    }
    assert!(!app.commit_loading());
}

#[test]
fn jj_external_new_keeps_the_open_commit_on_reload() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "old working diff\n");
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    let opened = app.commit_id().unwrap().to_string();
    // The snapshot finished, but a newer external op lands first.
    keys(&mut app, "r");
    let snapshot = snapshot_finished(&rx);
    e.jj(&["--quiet", "new", "-m", "new working change"]);
    app.event(AppEvent::Reload);
    let at = app.working_row_index().unwrap();
    assert_eq!(app.rows()[at].info.summary, "new working change");
    assert!(!app.commit_loading(), "the open diff stays in place");
    app.event(snapshot);
    assert!(
        !app.commit_loading(),
        "the snapshot cannot follow another change"
    );
    assert_eq!(app.commit_id(), Some(opened.as_str()));
    assert_eq!(app.commit_header().unwrap().1.text, "open change");
    assert!(
        app.commit_rows()
            .iter()
            .any(|r| r.text == "old working diff")
    );
    assert_eq!(app.rows()[at].status, Status::New);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.rows()[app.cursor()].info.commit, opened);
}

fn goto_line(app: &mut App, text: &str, kind: LineKind) {
    let row = app
        .commit_rows()
        .iter()
        .position(|r| r.text == text && r.kind == RowKind::Line(kind))
        .unwrap_or_else(|| panic!("missing {kind:?} line {text:?}"));
    keys(app, &format!("{}G", row + 1));
}

fn apply_updated_diff(app: &mut App, rx: &Receiver<AppEvent>) {
    let event = receive(rx);
    assert!(matches!(event, AppEvent::Loaded { .. }), "{event:?}");
    app.event(event);
    assert!(!app.commit_loading());
}

#[test]
fn jj_snapshot_keeps_cursor_on_the_same_line_and_screen_row() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let original = format!("first\nsecond\nTARGET\n{}", "tail\n".repeat(30));
    e.write("a.txt", &original);
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    goto_line(&mut app, "TARGET", LineKind::Added);
    let old_row = app.commit_cursor().row;
    let offset = old_row - app.commit_scroll().0;
    assert!(offset > 0);

    e.write(
        "a.txt",
        &format!("insert 1\ninsert 2\ninsert 3\n{original}"),
    );
    keys(&mut app, "r");
    app.event(snapshot_finished(&rx));
    apply_updated_diff(&mut app, &rx);

    let row = app.commit_cursor().row;
    assert_eq!(app.commit_rows()[row].text, "TARGET");
    assert_eq!(row, old_row + 3);
    assert_eq!(row - app.commit_scroll().0, offset);
    assert_eq!(
        app.rows()[app.working_row_index().unwrap()].status,
        Status::Seen
    );
}

#[test]
fn jj_snapshot_preserves_cursor_moved_while_diff_loads() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "first target\nsecond target\n");
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    goto_line(&mut app, "first target", LineKind::Added);

    e.write("a.txt", "inserted\nfirst target\nsecond target\n");
    keys(&mut app, "r");
    app.event(snapshot_finished(&rx));
    assert!(app.commit_loading());
    goto_line(&mut app, "second target", LineKind::Added);

    apply_updated_diff(&mut app, &rx);
    assert_eq!(
        app.commit_rows()[app.commit_cursor().row].text,
        "second target"
    );
}

#[test]
fn jj_snapshot_does_not_jump_to_distant_repeated_text() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let rest = format!("{}TARGET\n", "tail\n".repeat(30));
    e.write("a.txt", &format!("TARGET\n{rest}"));
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    goto_line(&mut app, "TARGET", LineKind::Added);

    e.write("a.txt", &format!("EDITED\n{rest}"));
    keys(&mut app, "r");
    app.event(snapshot_finished(&rx));
    apply_updated_diff(&mut app, &rx);

    assert_eq!(app.commit_rows()[app.commit_cursor().row].text, "EDITED");
}

#[test]
fn jj_snapshot_reports_when_the_working_commit_leaves_the_path_filter() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "edited a\n");
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, Some("a.txt"));
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);

    e.write("a.txt", "one\nTWO\n");
    e.write("b.txt", "updated b\n");
    keys(&mut app, "r");
    app.event(snapshot_finished(&rx));

    assert_eq!(app.working_row_index(), None);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let at = v.log(Some("@"), 1).unwrap().remove(0);
    let cache = e.root.parent().unwrap().join("cache");
    let status = Seen::open(&cache, &e.root).unwrap().status(&at);
    assert_eq!(
        (app.status(), status),
        ("@ is not in the log", Status::Updated)
    );
}

#[test]
fn jj_snapshot_marks_the_new_working_commit_seen_on_first_run() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("dirty.txt", "new contents\n");
    let (mut app, rx) = interactive(&e, None);
    let at = app.working_row_index().unwrap();
    let old = app.rows()[at].info.commit.clone();
    assert_eq!(app.rows()[at].status, Status::Seen);

    app.event(snapshot_finished(&rx));
    let row = &app.rows()[app.working_row_index().unwrap()];
    assert_ne!(row.info.commit, old);
    assert_eq!(row.status, Status::Seen);
    let cache = e.root.parent().unwrap().join("cache");
    assert_eq!(
        Seen::open(&cache, &e.root).unwrap().status(&row.info),
        Status::Seen
    );

    // On a later run, a rewrite of an unopened working copy stays updated.
    e.write("dirty.txt", "another edit\n");
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    assert_eq!(
        app.rows()[app.working_row_index().unwrap()].status,
        Status::Updated
    );
}

#[test]
fn jj_snapshot_marks_working_commit_outside_the_path_filter_seen_on_first_run() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let old = v.log(Some("@"), 1).unwrap().remove(0);
    e.write("b.txt", "updated b\n");

    let (mut app, rx) = interactive(&e, Some("a.txt"));
    app.event(snapshot_finished(&rx));

    assert_eq!(app.working_row_index(), None);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let at = v.log(Some("@"), 1).unwrap().remove(0);
    assert_ne!(at.commit, old.commit);
    let cache = e.root.parent().unwrap().join("cache");
    assert_eq!(
        Seen::open(&cache, &e.root).unwrap().status(&at),
        Status::Seen
    );
}

#[test]
fn jj_enter_during_startup_snapshot_does_not_mark_post_startup_filtered_edit_seen() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "filtered edit\n");
    e.jj(&["status"]);
    let (mut app, rx) = interactive(&e, Some("a.txt"));
    let first = snapshot_finished(&rx);

    // Press Enter while the startup snapshot event is still queued, then
    // revert the filtered path and edit outside the filter before delivery.
    keys(&mut app, "gg");
    press(&mut app, KeyCode::Enter);
    app.event(receive(&rx));
    e.jj(&["restore", "a.txt"]);
    e.write("b.txt", "post-startup outside filter\n");

    app.event(first);
    app.event(snapshot_finished(&rx));

    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let at = v.log(Some("@"), 1).unwrap().remove(0);
    let cache = e.root.parent().unwrap().join("cache");
    assert_eq!(
        Seen::open(&cache, &e.root).unwrap().status(&at),
        Status::Updated
    );
}

#[test]
fn jj_enter_marks_the_rewritten_commit_seen_after_closing_the_view() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let cache = e.root.parent().unwrap().join("cache");
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let parent = v.log(Some("@-"), 1).unwrap().remove(0);
    Seen::open(&cache, &e.root).unwrap().mark(&parent).unwrap();
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    let at = app.working_row_index().unwrap();
    let old = app.rows()[at].info.commit.clone();
    assert_eq!(app.rows()[at].status, Status::New);

    e.write("dirty.txt", "after Enter\n");
    keys(&mut app, "gg");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.rows()[at].status, Status::Seen);
    keys(&mut app, "q");
    assert_eq!(app.screen(), Screen::Log);
    // One snapshot and one diff load. The view is closed before either.
    for _ in 0..2 {
        app.event(receive(&rx));
    }
    let row = &app.rows()[app.working_row_index().unwrap()];
    assert_ne!(row.info.commit, old);
    assert_eq!(row.status, Status::Seen);
    assert_eq!(
        Seen::open(&cache, &e.root).unwrap().status(&row.info),
        Status::Seen
    );
}

#[test]
fn jj_snapshot_during_selection_keeps_removed_line_commentable() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "one\n");
    e.jj(&["--quiet", "describe", "-m", "remove line"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    let old = app.commit_id().unwrap().to_string();
    let base = app.rows()[app.working_row_index().unwrap()].info.parents[0].clone();
    goto_line(&mut app, "TWO", LineKind::Removed);

    e.write("b.txt", "rewritten\n");
    keys(&mut app, "rV");
    assert_eq!(app.mode(), Mode::Visual);
    app.event(snapshot_finished(&rx));
    let new = app.rows()[app.working_row_index().unwrap()]
        .info
        .commit
        .clone();
    assert_ne!(new, old);
    assert_eq!(app.commit_id(), Some(old.as_str()));

    keys(&mut app, "c");
    assert_eq!(app.mode(), Mode::Comment, "{}", app.status());
    keys(&mut app, "Keep the old line");
    press(&mut app, KeyCode::Enter);
    let comment = &app.review().unwrap().comments()[0];
    assert_eq!(comment.path, "a.txt");
    assert_eq!(comment.excerpt, "-TWO");
    assert_eq!(comment.side, Some(Side::Old));
    assert_eq!(comment.rev.as_ref().unwrap().commit, base);
    apply_updated_diff(&mut app, &rx);
    assert_eq!(app.commit_id(), Some(new.as_str()));
}

#[test]
fn jj_snapshot_follows_latest_rewrite_after_selection() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "original\n");
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let (mut app, rx) = interactive(&e, None);
    app.event(snapshot_finished(&rx));
    open_at(&mut app, &rx);
    goto_line(&mut app, "original", LineKind::Added);

    e.write("a.txt", "snapshotted\n");
    keys(&mut app, "rV");
    app.event(snapshot_finished(&rx));
    assert_eq!(app.mode(), Mode::Visual);
    assert!(!app.commit_loading());

    e.write("a.txt", "externally rewritten\n");
    e.jj(&["--quiet", "describe", "-m", "rewritten change"]);
    app.event(AppEvent::Reload);
    let latest = app.rows()[app.working_row_index().unwrap()]
        .info
        .commit
        .clone();
    assert_eq!(app.commit_rows()[app.commit_cursor().row].text, "original");
    press(&mut app, KeyCode::Esc);
    assert!(
        app.commit_loading(),
        "the held view should follow the latest @"
    );
    apply_updated_diff(&mut app, &rx);
    assert_eq!(app.commit_id(), Some(latest.as_str()));
    assert_eq!(
        app.commit_rows()[app.commit_cursor().row].text,
        "externally rewritten"
    );
}

#[test]
fn jj_snapshot_dropped_during_selection_keeps_the_old_syntax_colours() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let original = "fn original() {}";
    e.write("code.rs", &format!("{original}\n"));
    e.jj(&["--quiet", "describe", "-m", "open change"]);
    let mut opts = StartOptions::new(e.root.parent().unwrap().join("cache"));
    opts.config.render.highlight = true;
    opts.config.view.stats = false;
    let (tx, rx) = mpsc::channel();
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    let mut app = App::new_with_sender(v, opts, tx).unwrap();
    app.event(snapshot_finished(&rx));

    keys(&mut app, "gg");
    press(&mut app, KeyCode::Enter);
    // Enter queues a snapshot, the original diff, and its syntax colours.
    for _ in 0..3 {
        app.event(rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }
    goto_line(&mut app, original, LineKind::Added);
    let row = app.commit_cursor().row;
    let original_spans = app.commit_spans(&app.commit_rows()[row]).unwrap().clone();

    e.write("code.rs", "// The edited line is now a comment.\n");
    keys(&mut app, "r");
    app.event(snapshot_finished(&rx));
    assert!(app.commit_loading());
    keys(&mut app, "V");
    assert_eq!(app.mode(), Mode::Visual);
    apply_updated_diff(&mut app, &rx);
    let colours = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(colours, AppEvent::Highlighted { .. }));
    app.event(colours);

    assert_eq!(app.commit_rows()[row].text, original);
    assert_eq!(
        app.commit_spans(&app.commit_rows()[row]),
        Some(&original_spans)
    );
}

#[test]
fn jj_snapshot_before_the_first_diff_keeps_path_landing() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "edited a\n");
    e.write("b.txt", "edited b\n");
    e.jj(&["--quiet", "describe", "-m", "both files"]);
    let (mut app, rx) = interactive(&e, Some("b.txt"));
    app.event(snapshot_finished(&rx));
    let at = app.working_row_index().unwrap();
    let old = app.rows()[at].info.commit.clone();

    e.write("b.txt", "edited again\n");
    keys(&mut app, "gg");
    assert_eq!(app.cursor(), at);
    press(&mut app, KeyCode::Enter);
    let first = receive(&rx);
    let second = receive(&rx);
    // Apply the snapshot before delivering the original diff result.
    let (snapshot, original) = if matches!(first, AppEvent::JjSnapshotFinished(_)) {
        (first, second)
    } else {
        (second, first)
    };
    assert!(matches!(snapshot, AppEvent::JjSnapshotFinished(_)));
    assert!(matches!(original, AppEvent::Loaded { .. }));
    assert!(app.commit_loading());
    app.event(snapshot);
    app.event(original);
    apply_updated_diff(&mut app, &rx);

    assert_ne!(app.commit_id(), Some(old.as_str()));
    let row = &app.commit_rows()[app.commit_cursor().row];
    assert_eq!(row.kind, RowKind::FileHeader);
    assert!(row.text.contains("b.txt"), "{row:?}");
}

#[test]
fn secondary_workspace_reads_the_shared_repo() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let ws = e.root.parent().unwrap().join("ws2");
    e.jj(&["--quiet", "workspace", "add", ws.to_str().unwrap()]);
    let v = vcs::open(&ws, NO_SNAPSHOT).unwrap();
    assert_eq!(v.kind(), Kind::Jj);
    assert_eq!(v.root(), ws.canonicalize().unwrap());
    let log = v.log(Some("all() ~ root()"), 200).unwrap();
    assert!(log.iter().any(|c| c.summary == "second"));
}

#[test]
fn option_like_revsets_are_rejected() {
    if !have_jj() {
        return;
    }
    let e = Env::new(false);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let out = e.root.parent().unwrap().join("x");
    let flag = format!("--output={}", out.display());
    assert!(v.log(Some(&flag), 10).is_err());
    assert!(v.show(&flag, Context::Default).is_err());
    assert!(
        v.show("@-", Context::Default).is_err(),
        "show takes IDs, not revsets"
    );
    assert!(v.log_in(Some(&flag), None, 10, true).is_err());
    assert!(v.fold(&flag, "zzzzzzzz", None, 10).is_err());
    assert!(
        v.fold("zzzzzzzz", "@-", None, 10).is_err(),
        "fold takes IDs"
    );
    assert!(v.merge_size(&flag).is_err());
    assert!(v.bubble("@-", 10).is_err(), "bubble takes IDs");
    assert!(!out.exists());
}

/// [`bubbles_repo`] under jj, `@` an empty commit on the octopus.
fn bubbles() -> (Env, Box<dyn vcs::Vcs>) {
    let e = Env::over_git(bubbles_repo);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    (e, v)
}

/// The fixture's history, without `@` and the root.
const BUBBLES: &str = "::@- ~ root()";

#[test]
fn spine_lists_first_parents() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    check_bubbles_spine(&*v, Some(BUBBLES), &[]);
    // The default `::@`: `@` on top, jj's root commit below.
    let all = v.log_in(None, None, 200, true).unwrap();
    let got: Vec<_> = all.iter().map(|c| c.summary.as_str()).collect();
    let mut want = vec![""];
    want.extend(common::BUBBLES_SPINE);
    want.push("");
    assert_eq!(got, want);
}

#[test]
fn spine_of_a_revset_with_several_heads_is_flat() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    let all = bubbles_by_summary(&*v, BUBBLES);
    let r = format!("{} | {}", all["x1"].commit, all["y1"].commit);
    let flat = v.log_in(Some(&r), None, 10, false).unwrap();
    assert_eq!(flat.len(), 2);
    assert_eq!(v.log_in(Some(&r), None, 10, true).unwrap(), flat);
}

#[test]
fn fold_lists_each_group_of_a_merge() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    check_bubbles_groups(&*v, &bubbles_by_summary(&*v, BUBBLES));
}

#[test]
fn merge_size_and_bubble_count_nested_commits() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    check_bubbles_sizes(&*v, &bubbles_by_summary(&*v, BUBBLES));
}

/// Spine merges, all or a path's, take one jj call for all their sizes
/// and one for their bubbles; nested ones are right too.
#[test]
fn batched_sizes_and_bubbles_match_each_merge_read_alone() {
    if !have_jj() {
        return;
    }
    let (e, [v, git]) = jj_and_git(&common::tangled(6, 14));
    let spine = v.log_in(Some(BUBBLES), None, 1000, true).unwrap();
    let merges = common::merge_ids(&spine);
    let some = common::merge_ids(&v.log_in(Some(BUBBLES), Some("p"), 1000, true).unwrap());
    let all = common::merge_ids(&v.log(Some(BUBBLES), 1000).unwrap());
    assert!(1 < some.len() && some.len() < merges.len() && merges.len() < all.len());
    for ids in [&merges, &some, &all] {
        common::check_batched(&*v, ids);
        assert_eq!(v.merge_sizes(ids).unwrap(), git.merge_sizes(ids).unwrap());
    }
    let jj = vcs::Jj::new(e.root.clone(), NO_SNAPSHOT);
    for ids in [&merges, &some] {
        let before = jj.jj_calls();
        jj.merge_sizes(ids).unwrap();
        jj.bubbles(ids, 10_000, &mut |m, b| assert!(b.is_ok(), "{m}"));
        assert_eq!(jj.jj_calls() - before, 2);
    }
    let bad = [merges[0].clone(), "@-".into()];
    assert!(jj.merge_sizes(&bad).is_err(), "takes IDs");
}

#[test]
fn spine_with_a_path_lists_merges_whose_bubble_touched_it() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    check_bubbles_path(&*v, Some(BUBBLES), &bubbles_by_summary(&*v, BUBBLES));
}

/// jj over a git repo `graph_repo` builds from `commits`, and git on
/// that repo: the same commit IDs.
fn jj_and_git(
    commits: &[(impl AsRef<str>, Vec<usize>, Vec<common::Change>)],
) -> (Env, [Box<dyn vcs::Vcs>; 2]) {
    let e = Env::over_git(|root| graph_repo(root, commits));
    let jj = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let git = vcs::open(&e._tmp.path().join("git"), OpenOptions::default()).unwrap();
    (e, [jj, git])
}

/// A spine of 60 steps mixing direct commits to `p/direct` and `q/d`
/// with merges of one side commit touching `p/` or `q/`: spine + path
/// pages match git's at every limit, including limits whose page ends
/// inside a merge batch and ones that walk several. Run at merge batch
/// sizes 1 and 3 (about 36 merges, so the early stop between batches
/// decides the page) and at the default 100 (one batch). The jj call
/// count pins the work too: the bubble checks stop at the first merge at
/// or below the page's last entry, and never pass the `limit`-th direct
/// hit (dropping that cut leaves the page alone but costs a call).
#[test]
fn spine_path_pages_match_git() {
    if !have_jj() {
        return;
    }
    // A merge writes its side's change again: a clean merge.
    let mut commits = vec![("base".to_string(), vec![], vec![w("base", "0\n")])];
    for i in 0..60 {
        let tip = commits.len();
        let change = |f: &str| vec![w(f, format!("{i}\n"))];
        match i * 7 % 5 {
            0 => commits.push((format!("direct p {i}"), vec![tip], change("p/direct"))),
            1 => commits.push((format!("direct q {i}"), vec![tip], change("q/d"))),
            k => {
                let file = format!("{}/s{i}", if k == 4 { "q" } else { "p" });
                commits.push((format!("side {i}"), vec![tip], change(&file)));
                commits.push((format!("merge {i}"), vec![tip, tip + 1], change(&file)));
            }
        }
    }
    let (e, [_, git]) = jj_and_git(&commits);
    let root = e.root.canonicalize().unwrap();
    let ids = |log: Vec<vcs::CommitInfo>| log.into_iter().map(|c| c.commit).collect::<Vec<_>>();
    let spine = git.log_in(None, None, 1000, true).unwrap();
    // Small batches (1 and 3) cross batch boundaries; a reduced limit
    // list there still fails every known stop-rule mutation and keeps
    // the test fast. The production batch (100) runs the full list.
    let grid: [(usize, &[usize]); 3] = [
        (1, &[1, 2, 3, 5, 7, 200]),
        (3, &[1, 2, 3, 5, 7, 200]),
        (100, &[1, 2, 3, 5, 7, 10, 15, 30, 200]),
    ];
    for (batch, limits) in grid {
        let jj = vcs::Jj::new(root.clone(), NO_SNAPSHOT).with_merge_batch(batch);
        for path in ["p", "q", "p/direct"] {
            let hits = ids(git.log_in(None, Some(path), 1000, true).unwrap());
            for &limit in limits {
                let want = ids(git.log_in(None, Some(path), limit, true).unwrap());
                let before = jj.jj_calls();
                let got = ids(jj.log_in(Some(BUBBLES), Some(path), limit, true).unwrap());
                assert_eq!(got, want, "{path} at {limit}, batch {batch}");
                let checked = merges_checked(&spine, &hits, &want, limit);
                let calls = 4 + checked.div_ceil(batch);
                assert_eq!(
                    jj.jj_calls() - before,
                    calls,
                    "{path} at {limit}, batch {batch} calls"
                );
            }
        }
    }
}

/// The spine merges `Jj::spine_log` checks one at a time for a page
/// `page` of `limit` from the path's first-parent `hits` (newest first):
/// the merges down to the `limit`-th direct hit, stopping at the first
/// merge at or below the page's last entry once the page is full.
fn merges_checked(
    spine: &[vcs::CommitInfo],
    hits: &[String],
    page: &[String],
    limit: usize,
) -> usize {
    let is_merge = |c: &vcs::CommitInfo| c.parents.len() > 1;
    let pos = |id: &String| spine.iter().position(|c| &c.commit == id).unwrap();
    let direct: Vec<usize> = hits
        .iter()
        .map(pos)
        .filter(|&i| !is_merge(&spine[i]))
        .collect();
    let cut = if direct.len() >= limit {
        direct[limit - 1] + 1
    } else {
        spine.len()
    };
    let merges: Vec<usize> = (0..cut).filter(|&i| is_merge(&spine[i])).collect();
    if page.len() < limit {
        return merges.len();
    }
    let last = pos(&page[page.len() - 1]);
    let newer = merges.iter().filter(|&&i| i < last).count();
    newer + usize::from(merges.iter().any(|&i| i >= last))
}

/// A bubble that changes `p` and changes it back: git's first-parent
/// diff of the merge is empty for `p`, so git omits the merge; jj lists
/// it, as its bubble touched `p` (see `Vcs::log_in`).
#[test]
fn spine_path_lists_a_bubble_that_reverts_its_change() {
    if !have_jj() {
        return;
    }
    let commits = vec![
        ("base", vec![], vec![w("p", "0\n")]),
        ("s1", vec![1], vec![w("p", "1\n")]),
        ("s2", vec![2], vec![w("p", "0\n"), w("o", "1\n")]),
        ("M revert", vec![1, 3], vec![w("o", "1\n")]),
    ];
    let (_e, [jj, git]) = jj_and_git(&commits);
    let git = git.log_in(None, Some("p"), 10, true).unwrap();
    assert_eq!(summaries(&git), ["base"]);
    let jj = jj.log_in(Some(BUBBLES), Some("p"), 10, true).unwrap();
    assert_eq!(summaries(&jj), ["M revert", "base"]);
}

#[test]
fn merge_diffs_from_its_first_parent() {
    if !have_jj() {
        return;
    }
    let (_e, v) = bubbles();
    let all = bubbles_by_summary(&*v, BUBBLES);
    // jj's own `diff -r` of a clean merge is empty; git shows the bubble.
    for merge in ["Merge b", "Octopus x y z"] {
        let id = &all[merge].commit;
        let want = common::BUBBLES_FILES
            .iter()
            .find(|(m, _)| *m == merge)
            .unwrap()
            .1;
        let d = v.show(id, Context::Default).unwrap();
        let mut got: Vec<_> = d.files.iter().filter_map(|f| f.new_path.clone()).collect();
        got.sort();
        assert_eq!(got, want, "{merge} show");
        let s = v.stat(id).unwrap();
        let mut got: Vec<_> = s.files.iter().map(|f| f.path.clone()).collect();
        got.sort();
        assert_eq!(got, want, "{merge} stat");
    }
    // Merge b's first parent already had notes.txt's "a".
    let s = v.stat(&all["Merge b"].commit).unwrap();
    let notes = s.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert_eq!((notes.added, notes.removed), (Some(1), Some(0)));
    // The root commit has no first parent: an empty diff, not an error.
    let root = v.log(Some("root()"), 1).unwrap().remove(0);
    assert!(
        v.show(&root.commit, Context::Default)
            .unwrap()
            .files
            .is_empty()
    );
    assert!(v.stat(&root.commit).unwrap().files.is_empty());
}

#[test]
fn linear_history_is_the_same_spine_or_not() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    for (r, p) in [(None, None), (Some("::@ ~ root()"), Some("a.txt"))] {
        let flat = v.log_in(r, p, 10, false).unwrap();
        assert!(!flat.is_empty());
        assert_eq!(v.log_in(r, p, 10, true).unwrap(), flat);
    }
}

#[test]
fn failed_command_carries_stderr() {
    if !have_jj() {
        return;
    }
    let e = Env::new(false);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let err = format!("{:#}", v.log(Some("nosuchbookmark"), 10).err().unwrap());
    assert!(err.contains("nosuchbookmark"), "{err}");
}

// Snapshots.

/// The text of `a.txt`'s added lines in `@`'s diff.
fn at_added(v: &dyn vcs::Vcs) -> Vec<String> {
    let at = v.working_copy_commit().unwrap().unwrap();
    v.show(&at, Context::Default)
        .unwrap()
        .files
        .iter()
        .flat_map(|f| f.hunks.iter().flat_map(|h| &h.lines))
        .filter(|l| l.kind == LineKind::Added)
        .map(|l| l.text.clone())
        .collect()
}

#[test]
fn snapshot_makes_an_edit_visible_in_at() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "one\nTWO\nedited\n");
    let ops = e.op_count();
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    // Before the snapshot, reads are as of the last jj command.
    assert!(at_added(v.as_ref()).is_empty());
    v.refresh(true).unwrap();
    assert_eq!(at_added(v.as_ref()), ["edited"]);
    assert_eq!(e.op_count(), ops + 1, "one snapshot operation");
    // Nothing new to record: no further operation.
    v.refresh(true).unwrap();
    assert_eq!(e.op_count(), ops + 1);
    // The edit is on disk untouched.
    let text = std::fs::read_to_string(e.root.join("a.txt")).unwrap();
    assert_eq!(text, "one\nTWO\nedited\n");
}

#[test]
fn no_snapshot_leaves_the_repo_alone() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "one\nTWO\nedited\n");
    let ops = e.op_count();
    let before = snapshot(&e.root.join(".jj"));
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    v.refresh(true).unwrap();
    assert!(at_added(v.as_ref()).is_empty());
    assert_eq!(e.op_count(), ops);
    assert_same(&before, &snapshot(&e.root.join(".jj")));
}

/// Make jj unable to write operations (as if another process held it).
fn lock_op_store(e: &Env, locked: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if locked { 0o555 } else { 0o755 };
    for d in ["op_store", "op_store/operations"] {
        let p = e.root.join(".jj/repo").join(d);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[test]
fn a_failed_snapshot_keeps_the_last_pin() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "one\nTWO\nfirst edit\n");
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    v.refresh(true).unwrap();
    assert_eq!(at_added(v.as_ref()), ["first edit"]);
    e.write("a.txt", "one\nTWO\nsecond edit\n");
    lock_op_store(&e, true);
    let err = format!("{:#}", v.refresh(true).unwrap_err());
    lock_op_store(&e, false);
    assert!(
        err.contains("jj snapshot failed; showing the last snapshot"),
        "{err}"
    );
    assert_eq!(at_added(v.as_ref()), ["first edit"], "still on the pin");
    assert!(!v.log(None, 10).unwrap().is_empty());
}

#[test]
fn a_failed_first_snapshot_reports_and_reads_the_op_head() {
    if !have_jj() {
        return;
    }
    let e = sample();
    e.write("a.txt", "one\nTWO\nedit\n");
    let v = vcs::open(&e.root, OpenOptions::default()).unwrap();
    lock_op_store(&e, true);
    let err = format!("{:#}", v.refresh(true).unwrap_err());
    lock_op_store(&e, false);
    assert!(err.starts_with("jj snapshot failed: "), "{err}");
    assert!(!err.contains("last snapshot"), "{err}");
    // Reads still work, as of the last jj command.
    assert!(at_added(v.as_ref()).is_empty());
}

#[test]
fn working_copy_commit_is_this_workspaces_at() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let at = e.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        "@",
        "-T",
        "commit_id",
    ]);
    assert_eq!(v.working_copy_commit().unwrap().as_deref(), Some(at.trim()));
    assert_eq!(
        v.working_copy(Context::Default).unwrap(),
        None,
        "jj has no extra row"
    );
}

#[test]
fn stat_counts_lines_per_file() {
    if !have_jj() {
        return;
    }
    let e = sample();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let log = v.log(Some("::@ ~ root()"), 200).unwrap();
    let s = v.stat(&log[1].commit).unwrap();
    assert_eq!(s.message, "second");
    assert_eq!(s.author, "t");
    assert_eq!(s.email, "t@t");
    assert_eq!(s.time, log[1].time);
    let rows: Vec<_> = s
        .files
        .iter()
        .map(|f| (f.old_path.as_deref(), f.path.as_str(), f.added, f.removed))
        .collect();
    assert_eq!(
        rows,
        [
            (None, "a.txt", Some(1), Some(1)),
            (None, "b.txt", Some(1), Some(0))
        ]
    );
    let first = v.stat(&log[2].commit).unwrap();
    assert_eq!(first.message, "first\n\nbody");
    // A change ID works as in show; the empty @ has no files.
    assert!(
        v.stat(log[0].change.as_deref().unwrap())
            .unwrap()
            .files
            .is_empty()
    );
}

#[test]
fn stat_rename_and_binary() {
    if !have_jj() {
        return;
    }
    let e = Env::with_history(
        &[
            ("one", vec![w("a.txt", "a\nb\nc\nd\n"), w("bin", b"\0\x01")]),
            (
                "two",
                vec![rm("a.txt"), w("z.txt", "a\nb\nc\nd\n"), w("bin", b"\0\x02")],
            ),
        ],
        &[],
        2,
    );
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let log = v.log(Some("::@ ~ root()"), 200).unwrap();
    let s = v.stat(&log[1].commit).unwrap();
    let rows: Vec<_> = s
        .files
        .iter()
        .map(|f| (f.old_path.as_deref(), f.path.as_str(), f.added, f.removed))
        .collect();
    assert_eq!(
        rows,
        [
            (None, "bin", None, None),
            (Some("a.txt"), "z.txt", Some(0), Some(0))
        ]
    );
}

#[test]
fn full_context_shows_the_whole_file() {
    if !have_jj() {
        return;
    }
    let mut lines: Vec<String> = (1..=40).map(|i| format!("line {i}")).collect();
    let base = w("f.txt", lines.join("\n") + "\n");
    lines[19] = "line twenty".into();
    let change = w("f.txt", lines.join("\n") + "\n");
    let e = Env::with_history(&[("base", vec![base]), ("change", vec![change])], &[], 2);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let id = v.log(Some("@-"), 1).unwrap()[0].commit.clone();
    let new = |d: &vcs::CommitDiff| -> Vec<u32> {
        d.files[0]
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter_map(|l| l.new)
            .collect()
    };
    let hunks = v.show(&id, Context::Default).unwrap();
    assert_eq!(new(&hunks), (17..=23).collect::<Vec<_>>());
    let full = v.show(&id, Context::Full).unwrap();
    assert_eq!(full.message, hunks.message);
    assert_eq!(full.files[0].hunks.len(), 1);
    assert_eq!(new(&full), (1..=40).collect::<Vec<_>>());
}

/// `main` on second; `feat/x` on f2 (f1, f2 off second); `@` empty on
/// top of `main`.
fn branchy() -> Env {
    Env::with_history(
        &[
            ("first", vec![w("a.txt", "1\n")]),
            ("second", vec![w("a.txt", "2\n")]),
            ("f1", vec![w("f.txt", "1\n")]),
            ("f2", vec![w("f.txt", "2\n")]),
        ],
        &[("main", 2), ("feat/x", 4)],
        2,
    )
}

#[test]
fn bookmarks_and_the_current_one() {
    if !have_jj() {
        return;
    }
    let e = branchy();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let mut b = v.branches().unwrap();
    b.sort();
    assert_eq!(b, ["feat/x", "main"]);
    // `@` is empty on `main`: the bookmark on `@-`.
    assert_eq!(v.current_branch().unwrap().as_deref(), Some("main"));
    // One on `@` wins over `@-`.
    e.jj(&["--quiet", "bookmark", "create", "here", "-r", "@"]);
    assert_eq!(v.current_branch().unwrap().as_deref(), Some("here"));
    // Two on `@`: no guess.
    e.jj(&["--quiet", "bookmark", "create", "there", "-r", "@"]);
    assert_eq!(v.current_branch().unwrap(), None);
}

#[test]
fn a_bookmark_lists_what_trunk_lacks_and_trunk_its_whole_history() {
    if !have_jj() {
        return;
    }
    let e = branchy();
    let ops = e.op_count();
    let before = snapshot(&e.root.join(".jj"));
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    // No remote: `trunk()` is the root, so the `main` bookmark is trunk.
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
    let main = v.branch_revset("main", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &format!("{main} ~ root()")),
        ["second", "first"]
    );
    // `@` on the bookmark's line comes along.
    let with_at = v.branch_revset("main", None, true).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &format!("{with_at} ~ root()")),
        ["", "second", "first"]
    );
    let over = v.branch_revset("feat/x", Some("main-"), false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &over), ["f2", "f1", "second"]);
    assert!(v.branch_revset("nope", None, false).is_err());
    assert_same(&before, &snapshot(&e.root.join(".jj")));
    assert_eq!(e.op_count(), ops);
}

#[test]
fn odd_bookmark_names_are_literals() {
    if !have_jj() {
        return;
    }
    let e = branchy();
    // jj takes an odd name quoted, as a revset string literal.
    e.jj(&[
        "--quiet",
        "bookmark",
        "create",
        "\"a\\\"b|c\"",
        "-r",
        "main",
    ]);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    assert!(
        v.branches().unwrap().iter().any(|b| b == "a\"b|c"),
        "raw name listed"
    );
    let odd = v.branch_revset("a\"b|c", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &format!("{odd} ~ root()")),
        ["second", "first"]
    );
    assert!(v.branch_revset("main | all()", None, false).is_err());
}

/// `branchy` with an `origin` remote whose `main` sits on `first`:
/// `trunk()` is `main@origin`, one behind the local `main`.
fn branchy_with_remote() -> (Env, tempfile::TempDir) {
    let e = branchy();
    let remote = tempfile::tempdir().unwrap();
    let origin = remote.path().join("origin.git");
    common::sh(
        remote.path(),
        "git",
        &["init", "-q", "--bare", "origin.git"],
    );
    e.jj(&[
        "--quiet",
        "git",
        "remote",
        "add",
        "origin",
        origin.to_str().unwrap(),
    ]);
    e.jj(&[
        "--quiet",
        "bookmark",
        "set",
        "main",
        "-r",
        "main-",
        "--allow-backwards",
    ]);
    e.jj(&["--quiet", "git", "push", "-b", "main"]);
    e.jj(&["--quiet", "bookmark", "set", "main", "-r", "feat/x--"]);
    (e, remote)
}

#[test]
fn a_remote_trunk_bounds_bookmarks_and_trunks_own_bookmark_shows_whole() {
    if !have_jj() {
        return;
    }
    let (e, _remote) = branchy_with_remote();
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    // trunk() is main@origin (first): feat/x lacks second, f1, f2.
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1", "second"]);
    // main is trunk's own bookmark, one ahead of it: its whole history.
    let main = v.branch_revset("main", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &format!("{main} ~ root()")),
        ["second", "first"]
    );
}

#[test]
fn without_a_remote_a_master_bookmark_is_trunk_and_without_one_the_whole_history() {
    if !have_jj() {
        return;
    }
    let e = branchy();
    e.jj(&["--quiet", "bookmark", "rename", "main", "master"]);
    let v = vcs::open(&e.root, NO_SNAPSHOT).unwrap();
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
    e.jj(&["--quiet", "bookmark", "rename", "master", "trunkless"]);
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &format!("{feat} ~ root()")),
        ["f2", "f1", "second", "first"]
    );
}

#[test]
fn startup_reads_take_few_jj_calls() {
    if !have_jj() {
        return;
    }
    let e = branchy();
    let jj = vcs::Jj::new(e.root.clone(), OpenOptions { snapshot: true });
    jj.refresh(false).unwrap();
    let at = e.jj(&[
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        "@",
        "-T",
        "commit_id",
    ]);
    let before = jj.jj_calls();
    // `@` is empty on `main`: the bookmark comes from `@-`, in one call.
    assert_eq!(jj.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(jj.jj_calls() - before, 1, "current_branch");
    // `@` was read with it.
    assert_eq!(
        jj.working_copy_commit().unwrap().as_deref(),
        Some(at.trim())
    );
    assert_eq!(jj.jj_calls() - before, 1, "working_copy_commit is cached");
    // Tip, trunk candidates in one call; the merged-into-trunk check in one.
    jj.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(jj.jj_calls() - before, 3, "branch_revset");
    // Unknown, and trunk-less whole history, are one call each.
    let b = jj.jj_calls();
    assert!(jj.branch_revset("nope", None, false).is_err());
    assert_eq!(jj.jj_calls() - b, 1, "unknown branch");
    let b = jj.jj_calls();
    jj.branch_revset("main", None, false).unwrap();
    assert_eq!(jj.jj_calls() - b, 1, "main is its own trunk");
}
