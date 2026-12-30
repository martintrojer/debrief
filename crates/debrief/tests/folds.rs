//! Merge folds in the log, at the App level: with folding on the log
//! lists the first-parent spine, each merge row a fold whose groups splice
//! in when it opens (loaded lazily: off the UI thread with an event
//! sender, inline without), over `common::bubbles_repo`; and how the log
//! and the commit list draw them (marker, size, indent, octopus glyphs).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use common::{
    BUBBLES_GROUPS, BUBBLES_SHARED, BUBBLES_SPINE, JjEnv, bubbles_repo, ctrl, graph_repo, have_jj,
    keys, press, w,
};
use crossterm::event::KeyCode;
use debrief::app::config::Config;
use debrief::app::{App, AppEvent, Group, Screen, StartOptions, is_fold_more, short_id};
use debrief::seen::{Seen, Status};
use debrief::vcs::{self, CommitInfo};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    cache: PathBuf,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    bubbles_repo(&root);
    Fixture {
        root: root.canonicalize().unwrap(),
        cache: tmp.path().join("cache"),
        _tmp: tmp,
    }
}

impl Fixture {
    fn opts(&self) -> StartOptions {
        let mut o = StartOptions::new(self.cache.clone());
        o.config.view.stats = false;
        o
    }

    fn app_with(&self, opts: StartOptions) -> App {
        open(&self.root, opts)
    }

    fn app(&self) -> App {
        self.app_with(self.opts())
    }
}

fn open(root: &Path, opts: StartOptions) -> App {
    App::new(vcs::open(root, vcs::OpenOptions::default()).unwrap(), opts).unwrap()
}

fn summaries(app: &App) -> Vec<String> {
    app.rows().iter().map(|r| r.info.summary.clone()).collect()
}

fn row(app: &App, summary: &str) -> usize {
    app.rows()
        .iter()
        .position(|r| r.info.summary == summary)
        .unwrap_or_else(|| panic!("no row {summary}: {:?}", summaries(app)))
}

fn id(app: &App, summary: &str) -> String {
    app.rows()[row(app, summary)].info.commit.clone()
}

fn open_fold(app: &mut App, summary: &str) {
    let i = row(app, summary);
    app.fold_open(i);
}

fn cursor_summary(app: &App) -> &str {
    &app.rows()[app.cursor()].info.summary
}

/// Feed the app the next `n` events the workers send: the count the step
/// is known to cause. Each has 20s to arrive.
#[track_caller]
fn settle_events(app: &mut App, rx: &mpsc::Receiver<AppEvent>, n: usize) -> Vec<&'static str> {
    let mut kinds = Vec::new();
    for i in 1..=n {
        let ev = rx
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|e| panic!("event {i} of {n}: {e}"));
        kinds.push(match &ev {
            AppEvent::FoldLoaded { .. } => "FoldLoaded",
            AppEvent::FoldPage { .. } => "FoldPage",
            AppEvent::MergeSizes { .. } => "MergeSizes",
            AppEvent::BubblesLoaded(_) => "BubblesLoaded",
            _ => "other",
        });
        app.event(ev);
    }
    kinds
}

/// Give `app` an event sender and feed it a first run's bubble marks:
/// one [`AppEvent::BubblesLoaded`] for all the listed merges (none when
/// the seen file existed).
#[track_caller]
fn with_sender(app: &mut App, first_run: bool) -> mpsc::Receiver<AppEvent> {
    let (tx, rx) = mpsc::channel();
    app.set_sender(tx);
    let n = usize::from(first_run);
    assert_eq!(settle_events(app, &rx, n), vec!["BubblesLoaded"; n]);
    rx
}

#[test]
fn the_log_lists_the_spine_with_merges_as_closed_folds_and_their_sizes() {
    let f = fixture();
    let app = f.app();
    assert!(app.folding());
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    let sizes = [
        ("Octopus x y z", 3),
        ("Merge n", 4),
        ("Merge b", 2),
        ("Merge a", 2),
    ];
    for r in app.rows() {
        assert_eq!(r.depth, 0);
        assert_eq!(
            (r.group, r.groups.is_empty(), &r.merge),
            (None, true, &None)
        );
        let want = sizes.iter().find(|(s, _)| *s == r.info.summary);
        match want {
            Some((_, n)) => {
                let fold = r.fold.unwrap();
                assert!(!fold.open, "{}", r.info.summary);
                assert_eq!(fold.size, Some(*n), "{}", r.info.summary);
            }
            None => assert_eq!(r.fold, None, "{}", r.info.summary),
        }
    }
    assert_eq!(app.bubble(0), None, "not loaded");
}

#[test]
fn opening_the_octopus_splices_three_marked_groups() {
    let f = fixture();
    let mut app = f.app();
    let octopus = id(&app, "Octopus x y z");
    app.fold_open(0);
    assert_eq!(
        summaries(&app)[..5],
        ["Octopus x y z", "x1", "y1", "z1", "Merge n"]
    );
    assert!(app.rows()[0].fold.unwrap().open);
    let marks: Vec<_> = app.rows()[1..4].iter().map(|r| r.group).collect();
    assert_eq!(
        marks,
        [Some(Group::Mid), Some(Group::Mid), Some(Group::Last)]
    );
    for r in &app.rows()[1..4] {
        assert_eq!(r.depth, 1);
        assert_eq!(r.groups, [r.group.unwrap()]);
        assert_eq!(r.merge.as_deref(), Some(octopus.as_str()));
        assert_eq!(r.fold, None);
    }
    let bubble = app.bubble(0).unwrap();
    let got: Vec<_> = bubble.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(got, ["x1", "y1", "z1"]);
}

#[test]
fn a_nested_merge_is_a_closed_fold_that_opens_one_level_deeper() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    let groups = BUBBLES_GROUPS
        .iter()
        .find(|(m, _)| *m == "Merge n")
        .unwrap()
        .1;
    let at = row(&app, "Merge n");
    assert_eq!(summaries(&app)[at + 1..at + 4], *groups[0]);
    let s = &app.rows()[at + 1];
    assert_eq!(
        (s.depth, s.group),
        (1, None),
        "a 2-parent fold has no marker"
    );
    assert_eq!(s.fold.map(|f| (f.open, f.size)), Some((false, Some(1))));
    // Merge n's bubble: its own group, Merge s's not loaded yet.
    assert_eq!(app.bubble(at).unwrap().len(), 3);
    open_fold(&mut app, "Merge s");
    assert_eq!(
        summaries(&app)[at..at + 5],
        ["Merge n", "Merge s", "s1", "n2", "n1"]
    );
    let s1 = &app.rows()[at + 2];
    assert_eq!(s1.depth, 2);
    assert_eq!(s1.merge.as_deref(), Some(id(&app, "Merge s").as_str()));
    assert_eq!(app.bubble(at).unwrap().len(), 4, "nested where loaded");
}

#[test]
fn closing_from_inside_a_fold_moves_the_cursor_to_its_merge() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    open_fold(&mut app, "Merge s");
    let i = row(&app, "s1");
    app.fold_close(i);
    assert_eq!(cursor_summary(&app), "Merge s");
    assert!(!app.rows()[app.cursor()].fold.unwrap().open);
    let i = row(&app, "n2");
    app.fold_close(i);
    assert_eq!(cursor_summary(&app), "Merge n");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    // Reopened, Merge s is still loaded and remembered closed.
    open_fold(&mut app, "Merge n");
    assert!(!app.rows()[row(&app, "Merge s")].fold.unwrap().open);
}

#[test]
fn open_folds_survive_a_reload() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Octopus x y z");
    open_fold(&mut app, "Merge n");
    app.goto_summary("n2");
    let before = summaries(&app);
    app.reload(false);
    assert_eq!(summaries(&app), before);
    assert_eq!(cursor_summary(&app), "n2");
}

#[test]
fn open_and_close_all() {
    let f = fixture();
    let mut app = f.app();
    app.folds_open_all();
    let all: Vec<String> = summaries(&app);
    assert_eq!(all.len(), BUBBLES_SPINE.len() + 11, "{all:?}");
    assert!(all.contains(&"s1".to_string()), "nested opened too");
    app.goto_summary("s1");
    app.folds_close_all();
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "Merge n", "the outermost merge");
}

#[test]
fn turning_folding_off_lists_flat_and_keeps_the_cursor_commit() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge b");
    app.goto_summary("b1");
    app.set_folding(false);
    assert!(!app.folding());
    let flat = vcs::open(&f.root, vcs::OpenOptions::default())
        .unwrap()
        .log(None, 200)
        .unwrap();
    let want: Vec<_> = flat.iter().map(|c| c.summary.clone()).collect();
    assert_eq!(summaries(&app), want);
    assert!(app.rows().iter().all(|r| r.fold.is_none() && r.depth == 0));
    assert_eq!(cursor_summary(&app), "b1");
    // Back on, on a side commit: the nearest spine row above it in the
    // flat list (the merge that landed it); every fold closed.
    app.set_folding(true);
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "Merge b");
    assert!(app.rows().iter().all(|r| r.fold.is_none_or(|f| !f.open)));
}

#[test]
fn fold_merges_off_starts_flat() {
    let f = fixture();
    let mut opts = f.opts();
    opts.config = debrief::app::config::Config::parse("[view]\nfold_merges = false\n").unwrap();
    let app = f.app_with(opts);
    assert!(!app.folding());
    assert_eq!(app.rows().len(), BUBBLES_SPINE.len() + 11);
    assert!(app.rows().iter().all(|r| r.fold.is_none()));
}

#[test]
fn set_folding_on_the_commit_screen_keeps_the_open_commit() {
    let f = fixture();
    let mut app = f.app();
    app.goto_summary("Merge n");
    press(&mut app, KeyCode::Enter);
    assert!(matches!(app.screen(), Screen::Commit(_)));
    let open = app.commit_id().unwrap().to_string();
    app.set_folding(false);
    let Screen::Commit(i) = app.screen() else {
        panic!("closed the view")
    };
    assert_eq!(app.rows()[i].info.commit, open);
    assert_eq!(app.commit_id(), Some(open.as_str()));
}

#[test]
fn a_filter_hit_inside_an_open_fold_keeps_its_merges() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    open_fold(&mut app, "Merge s");
    keys(&mut app, "fs1");
    press(&mut app, KeyCode::Enter);
    assert_eq!(summaries(&app), ["Merge n", "Merge s", "s1"]);
    // An unloaded fold is not searched (`x` is never in a hex ID).
    keys(&mut app, "f");
    press(&mut app, KeyCode::Esc);
    keys(&mut app, "fx1");
    press(&mut app, KeyCode::Enter);
    assert!(summaries(&app).is_empty(), "{:?}", summaries(&app));
}

#[test]
fn a_full_group_ends_with_a_more_row_that_loads_the_next_page() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    assert_eq!(summaries(&app), ["Octopus x y z", "Merge n"]);
    open_fold(&mut app, "Merge n");
    let merge = id(&app, "Merge n");
    assert_eq!(
        summaries(&app),
        ["Octopus x y z", "Merge n", "Merge s", "n2", "… more"]
    );
    let more = app.rows()[4].clone();
    assert!(is_fold_more(&more.info.commit), "{}", more.info.commit);
    assert_eq!((more.depth, more.group, more.fold), (1, None, None));
    assert_eq!((more.status, more.working), (Status::Seen, false));
    assert_eq!(more.merge.as_deref(), Some(merge.as_str()));
    // A filter never matches it, and hides it without a hit in its group.
    keys(&mut app, "fmore");
    assert!(summaries(&app).is_empty(), "{:?}", summaries(&app));
    press(&mut app, KeyCode::Esc);
    keys(&mut app, "/more");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.status(), "pattern not found: more  … more not loaded");
    keys(&mut app, "/n2");
    press(&mut app, KeyCode::Enter);
    assert_eq!(cursor_summary(&app), "n2");
    keys(&mut app, "n");
    assert_eq!(cursor_summary(&app), "n2");
    assert_eq!(app.status(), "search hit BOTTOM, continuing at TOP");
    keys(&mut app, "3N");
    assert_eq!(cursor_summary(&app), "n2");
    assert_eq!(app.status(), "search hit TOP, continuing at BOTTOM");
    // m and w skip it; Enter on it loads the group's next page and opens
    // nothing.
    app.goto_summary("… more");
    keys(&mut app, "m");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen(), Screen::Log);
    assert_eq!(
        summaries(&app),
        ["Octopus x y z", "Merge n", "Merge s", "n2", "n1"]
    );
    assert_eq!(cursor_summary(&app), "n1", "the first new commit");
}

#[test]
fn a_commit_two_groups_list_shows_once_in_the_first() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    // y1 builds on x1: the octopus's y1 group reaches x1 too.
    graph_repo(
        &root,
        &[
            ("base", vec![], vec![w("b.txt", "b\n")]),
            ("x1", vec![1], vec![w("x.txt", "x\n")]),
            ("y1", vec![2], vec![w("y.txt", "y\n")]),
            ("z1", vec![1], vec![w("z.txt", "z\n")]),
            ("Octopus", vec![1, 2, 3, 4], vec![w("x.txt", "x\n")]),
        ],
    );
    let mut app = open(&root, StartOptions::new(tmp.path().join("cache")));
    assert_eq!(summaries(&app), ["Octopus", "base"]);
    app.fold_open(0);
    assert_eq!(summaries(&app), ["Octopus", "x1", "y1", "z1", "base"]);
    let marks: Vec<_> = app.rows()[1..4].iter().map(|r| r.group).collect();
    assert_eq!(
        marks,
        [Some(Group::Mid), Some(Group::Mid), Some(Group::Last)]
    );
}

#[test]
fn m_and_w_act_on_loaded_fold_commits_split_by_the_spine() {
    let f = fixture();
    let mut app = f.app();
    // The first run marked the spine seen; the bubbles are new.
    open_fold(&mut app, "Octopus x y z");
    assert_eq!(app.rows()[row(&app, "x1")].status, Status::New);
    keys(&mut app, "m");
    assert_eq!(app.rows()[row(&app, "x1")].status, Status::Seen);
    // w inside Merge n's fold splits at Merge n: the octopus and its
    // bubble are newer, Merge n's bubble goes with Merge n.
    open_fold(&mut app, "Merge n");
    let i = row(&app, "n2");
    app.set_watermark(i);
    let status = |s| app.rows()[row(&app, s)].status;
    assert_eq!(status("Octopus x y z"), Status::New);
    assert_eq!(status("y1"), Status::New);
    assert_eq!(status("Merge n"), Status::Seen);
    assert_eq!(status("Merge s"), Status::Seen);
    assert_eq!(status("n1"), Status::Seen);
}

#[test]
fn a_path_filter_narrows_the_spine_and_the_fold() {
    let f = fixture();
    let mut opts = f.opts();
    opts.path = Some(BUBBLES_SHARED.to_string());
    let mut app = f.app_with(opts);
    assert_eq!(summaries(&app), ["m1", "Merge b", "Merge a"]);
    open_fold(&mut app, "Merge a");
    assert_eq!(summaries(&app), ["m1", "Merge b", "Merge a", "a2"]);
}

#[test]
fn with_a_sender_folds_and_sizes_load_off_the_ui_thread() {
    let f = fixture();
    let mut app = f.app();
    let rx = with_sender(&mut app, true);
    app.fold_open(0);
    assert_eq!(
        summaries(&app),
        BUBBLES_SPINE,
        "nothing spliced before the event"
    );
    assert!(app.rows()[0].fold.unwrap().open);
    assert_eq!(settle_events(&mut app, &rx, 1), ["FoldLoaded"]);
    assert_eq!(summaries(&app)[1..4], ["x1", "y1", "z1"]);
    // Merge n's fold lists Merge s, whose size then loads.
    open_fold(&mut app, "Merge n");
    assert_eq!(
        settle_events(&mut app, &rx, 2),
        ["FoldLoaded", "MergeSizes"]
    );
    let s = &app.rows()[row(&app, "Merge s")];
    assert_eq!(s.fold.unwrap().size, Some(1));
    // A reload re-reads nothing loaded: no event.
    app.reload(false);
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_group_page_arrives_as_a_fold_page_event() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    // The first page of 2: the octopus and Merge n.
    let rx = with_sender(&mut app, true);
    open_fold(&mut app, "Merge n");
    assert_eq!(
        settle_events(&mut app, &rx, 2),
        ["FoldLoaded", "MergeSizes"]
    );
    let i = row(&app, "… more");
    app.fold_open(i);
    assert_eq!(settle_events(&mut app, &rx, 1), ["FoldPage"]);
    assert_eq!(summaries(&app)[2..], ["Merge s", "n2", "n1"]);
}

#[test]
fn a_stale_fold_loaded_leaves_the_live_request_pending() {
    let f = fixture();
    let mut app = f.app();
    let rx = with_sender(&mut app, true);
    app.fold_open(0);
    let merge = app.rows()[0].info.commit.clone();
    // An answer to an older request (0: requests count from 1) is dropped
    // and the live one still lands.
    app.event(AppEvent::FoldLoaded {
        request: 0,
        merge,
        result: Ok(Vec::new()),
    });
    assert_eq!(settle_events(&mut app, &rx, 1), ["FoldLoaded"]);
    assert!(app.rows()[0].fold.unwrap().open);
    assert_eq!(summaries(&app)[1..4], ["x1", "y1", "z1"]);
}

#[test]
fn a_stale_fold_page_leaves_the_live_request_pending() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    // The first page of 2: the octopus and Merge n.
    let rx = with_sender(&mut app, true);
    open_fold(&mut app, "Merge n");
    assert_eq!(
        settle_events(&mut app, &rx, 2),
        ["FoldLoaded", "MergeSizes"]
    );
    let merge = id(&app, "Merge n");
    let parent = app.rows()[row(&app, "Merge n")].info.parents[1].clone();
    let i = row(&app, "… more");
    app.fold_open(i);
    app.event(AppEvent::FoldPage {
        request: 0,
        merge,
        parent,
        result: Ok(Vec::new()),
    });
    assert_eq!(settle_events(&mut app, &rx, 1), ["FoldPage"]);
    assert_eq!(summaries(&app)[2..], ["Merge s", "n2", "n1"]);
}

/// jj: no working-row event re-triggers the fold load, so the fold
/// reloads under the new path only if the requery's own request survives
/// the stale answer to the first.
#[test]
fn a_path_requery_during_a_fold_load_ends_with_the_fold_loaded() {
    if !have_jj() {
        return;
    }
    let env = JjEnv::over_git(bubbles_repo);
    let tmp = tempfile::tempdir().unwrap();
    let mut opts = StartOptions::new(tmp.path().join("cache"));
    opts.config.view.stats = false;
    let mut app = open(&env.root, opts);
    let rx = with_sender(&mut app, true);
    open_fold(&mut app, "Merge a");
    // The load's answer stays queued while the path changes.
    keys(&mut app, &format!("F{BUBBLES_SHARED}"));
    press(&mut app, KeyCode::Enter);
    assert_eq!(summaries(&app), ["m1", "Merge b", "Merge a"]);
    // The first load (stale), the requery's reload of the open fold.
    assert_eq!(
        settle_events(&mut app, &rx, 2),
        ["FoldLoaded", "FoldLoaded"]
    );
    let a = &app.rows()[row(&app, "Merge a")];
    assert!(a.fold.unwrap().open);
    assert_eq!(summaries(&app), ["m1", "Merge b", "Merge a", "a2"]);
}

#[test]
fn a_revset_with_several_heads_is_listed_flat_without_folds() {
    if !have_jj() {
        return;
    }
    let env = JjEnv::over_git(bubbles_repo);
    let v = vcs::open(&env.root, vcs::OpenOptions::default()).unwrap();
    let by = common::bubbles_by_summary(&*v, "::@- ~ root()");
    let tmp = tempfile::tempdir().unwrap();
    let mut opts = StartOptions::new(tmp.path().join("cache"));
    opts.revset = Some(format!("::({} | {})", by["x1"].commit, by["y1"].commit));
    let app = App::new(v, opts).unwrap();
    assert!(app.folding());
    assert!(
        app.rows().len() > BUBBLES_SPINE.len(),
        "{:?}",
        summaries(&app)
    );
    assert!(app.rows().iter().all(|r| r.fold.is_none()));
    assert!(
        app.status().contains("merges flat: several heads"),
        "{}",
        app.status()
    );
}

#[test]
fn a_one_head_revset_that_skips_spine_commits_keeps_its_folds() {
    if !have_jj() {
        return;
    }
    let env = JjEnv::over_git(bubbles_repo);
    let tmp = tempfile::tempdir().unwrap();
    let mut opts = StartOptions::new(tmp.path().join("cache"));
    opts.config.view.stats = false;
    opts.revset = Some(r#"::@- ~ root() ~ description(exact:"m1\n")"#.to_string());
    let app = open(&env.root, opts);
    let want: Vec<&str> = BUBBLES_SPINE
        .iter()
        .copied()
        .filter(|s| *s != "m1")
        .collect();
    assert_eq!(summaries(&app), want);
    assert!(app.rows()[0].fold.is_some(), "the octopus folds");
    assert_eq!(app.status(), "");
}

trait GotoSummary {
    fn goto_summary(&mut self, s: &str);
}

impl GotoSummary for App {
    /// Move the log cursor to the row `s` with `j` / `k`.
    fn goto_summary(&mut self, s: &str) {
        let to = row(self, s);
        while self.cursor() < to {
            keys(self, "j");
        }
        while self.cursor() > to {
            keys(self, "k");
        }
    }
}

// --- seen ----------------------------------------------------------------

/// Every commit of the fixture at `root`, by summary.
fn by_summary(root: &Path, revset: &str) -> BTreeMap<String, CommitInfo> {
    let v = vcs::open(root, vcs::OpenOptions::default()).unwrap();
    common::bubbles_by_summary(&*v, revset)
}

/// Mark only `commits` seen in `cache` before the app starts, so its run
/// is not a first one (which marks everything listed).
fn seen_before(cache: &Path, root: &Path, commits: &[CommitInfo]) {
    Seen::open(cache, root).unwrap().mark_all(commits).unwrap();
}

/// The fixture's spine commits.
fn spine(root: &Path) -> Vec<CommitInfo> {
    let v = vcs::open(root, vcs::OpenOptions::default()).unwrap();
    v.log_in(None, None, 200, true).unwrap()
}

/// The summaries among `want` whose seen status in `app` is not `status`.
fn not_status(
    app: &App,
    by: &BTreeMap<String, CommitInfo>,
    want: &[&str],
    status: Status,
) -> Vec<String> {
    want.iter()
        .filter(|s| app.seen().status(&by[**s]) != status)
        .map(|s| s.to_string())
        .collect()
}

/// Feed the app every worker event until `n` [`AppEvent::BubblesLoaded`]
/// have landed (a diff's `Loaded` / `Highlighted` race them); each event
/// has 20s to arrive.
#[track_caller]
fn settle_bubbles(app: &mut App, rx: &mpsc::Receiver<AppEvent>, n: usize) {
    let mut got = 0;
    while got < n {
        let ev = rx
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|e| panic!("bubble {} of {n}: {e}", got + 1));
        got += usize::from(matches!(ev, AppEvent::BubblesLoaded(_)));
        app.event(ev);
    }
}

/// No summaries: every one checked has the status.
const NONE: [&str; 0] = [];
const OCTOPUS_BUBBLE: &[&str] = &["x1", "y1", "z1"];
const MERGE_N_BUBBLE: &[&str] = &["Merge s", "n2", "n1", "s1"];

#[test]
fn opening_the_octopus_marks_its_bubble_seen_inline_and_off_the_ui_thread() {
    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    assert_eq!(not_status(&app, &by, OCTOPUS_BUBBLE, Status::New), NONE);
    app.goto_summary("Octopus x y z");
    press(&mut app, KeyCode::Enter);
    assert_eq!(not_status(&app, &by, OCTOPUS_BUBBLE, Status::Seen), NONE);
    assert_eq!(not_status(&app, &by, MERGE_N_BUBBLE, Status::New), NONE);

    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    let rx = with_sender(&mut app, false);
    app.goto_summary("Octopus x y z");
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        not_status(&app, &by, OCTOPUS_BUBBLE, Status::New),
        NONE,
        "nothing marked before the event"
    );
    settle_bubbles(&mut app, &rx, 1);
    assert_eq!(not_status(&app, &by, OCTOPUS_BUBBLE, Status::Seen), NONE);
}

#[test]
fn opening_a_merge_with_a_nested_bubble_marks_it_all_without_its_fold() {
    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    app.goto_summary("Merge n");
    press(&mut app, KeyCode::Enter);
    assert!(!app.rows()[row(&app, "Merge n")].fold.unwrap().open);
    assert_eq!(not_status(&app, &by, MERGE_N_BUBBLE, Status::Seen), NONE);
    assert_eq!(not_status(&app, &by, OCTOPUS_BUBBLE, Status::New), NONE);
}

#[test]
fn a_closed_fold_shows_new_inside_until_its_merge_is_opened() {
    let f = fixture();
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    let marker = |app: &mut App| line_of(&screen(app, 100), "Octopus x y z").remove(0);
    assert_eq!(cursor_summary(&app), "Octopus x y z");
    assert_eq!(app.rows()[0].status, Status::Seen);
    keys(&mut app, "lh");
    assert_eq!(marker(&mut app), '●', "loaded and closed: x1 y1 z1 new");
    press(&mut app, KeyCode::Enter);
    keys(&mut app, "q");
    assert_eq!(app.screen(), Screen::Log);
    assert_eq!(marker(&mut app), ' ', "opened: the bubble is seen");
}

#[test]
fn a_first_run_marks_every_listed_merges_bubble_once_it_has_a_sender() {
    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    let mut app = f.app();
    let all: Vec<&str> = by.keys().map(String::as_str).collect();
    assert!(
        app.seen().status(&by["x1"]) == Status::New,
        "start reads no bubble"
    );
    // One event for the octopus, Merge n, b and a.
    with_sender(&mut app, true);
    assert_eq!(not_status(&app, &by, &all, Status::Seen), NONE);
}

#[test]
fn a_bubble_that_cannot_be_read_is_named_and_the_others_are_marked() {
    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    app.event(AppEvent::BubblesLoaded(vec![
        ("a".repeat(40), Ok(vec![by["x1"].clone().into()])),
        ("b".repeat(40), Err("gone".into())),
        ("c".repeat(40), Ok(vec![by["n1"].clone().into()])),
    ]));
    assert_eq!(not_status(&app, &by, &["x1", "n1"], Status::Seen), NONE);
    assert_eq!(app.status(), "cannot mark bbbbbbbb's commits seen: gone");
}

#[test]
fn a_bubble_that_cannot_be_read_does_not_hide_a_failed_seen_write() {
    let f = fixture();
    let by = by_summary(&f.root, "HEAD");
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    // A directory in the temporary file's place fails the write.
    let block = PathBuf::from(format!("{}.tmp", app.seen().path().display()));
    std::fs::create_dir(&block).unwrap();
    let unread = || ("b".repeat(40), Err("gone".to_string()));
    let write_failed = |app: &App| app.status().starts_with("cannot write seen state: ");
    app.event(AppEvent::BubblesLoaded(vec![
        ("a".repeat(40), Ok(vec![by["x1"].clone().into()])),
        unread(),
    ]));
    assert!(write_failed(&app), "{}", app.status());
    // Nor does one in a later event, while the write still fails.
    app.event(AppEvent::BubblesLoaded(vec![unread()]));
    assert!(write_failed(&app), "{}", app.status());

    std::fs::remove_dir(&block).unwrap();
    app.event(AppEvent::BubblesLoaded(vec![unread()]));
    assert_eq!(app.status(), "cannot mark bbbbbbbb's commits seen: gone");
    let saved = Seen::open(&f.cache, &f.root).unwrap();
    assert_eq!(saved.status(&by["x1"]), Status::Seen, "written after all");
}

#[test]
fn a_path_filtered_log_and_a_nested_fold_count_each_merge_as_it_is() {
    let f = fixture();
    let v = vcs::open(&f.root, vcs::OpenOptions::default()).unwrap();
    let check = |app: &App, want: &[&str]| {
        let merges = app.rows().iter().filter(|r| r.fold.is_some());
        let mut listed = Vec::new();
        for r in merges {
            let size = v.merge_size(&r.info.commit).unwrap();
            assert_eq!(r.fold.unwrap().size, Some(size), "{}", r.info.summary);
            listed.push(r.info.summary.as_str());
        }
        assert_eq!(listed, want);
    };
    let mut opts = f.opts();
    opts.path = Some(common::BUBBLES_SHARED.into());
    check(&f.app_with(opts), &["Merge b", "Merge a"]);
    let mut app = f.app();
    app.folds_open_all();
    let all = ["Octopus x y z", "Merge n", "Merge s", "Merge b", "Merge a"];
    check(&app, &all);
}

#[test]
fn jj_opening_a_merge_at_marks_its_bubble_seen() {
    if !have_jj() {
        return;
    }
    let env = JjEnv::over_git(bubbles_repo);
    let by = by_summary(&env.root, "::@ ~ root()");
    // @ merges Merge b and n2: its bubble is m1, n1, n2.
    env.jj(&["--quiet", "new", &by["Merge b"].commit, &by["n2"].commit]);
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    seen_before(&cache, &env.root, &[by["base"].clone()]);
    let mut opts = StartOptions::new(cache);
    opts.config.view.stats = false;
    let mut app = open(&env.root, opts);
    let at = app.working_row_index().unwrap();
    assert_eq!(app.rows()[at].info.parents.len(), 2);
    let bubble = ["m1", "n1", "n2"];
    assert_eq!(not_status(&app, &by, &bubble, Status::New), NONE);
    keys(&mut app, &format!("{}G", at + 1));
    press(&mut app, KeyCode::Enter);
    assert!(app.viewing_working_copy());
    assert_eq!(not_status(&app, &by, &bubble, Status::Seen), NONE);
    assert_eq!(not_status(&app, &by, &["Merge a"], Status::New), NONE);
}

// --- drawing -------------------------------------------------------------

/// Render at `cols` x 30 (or `rows`) and return the screen's lines, trimmed.
fn screen(app: &mut App, cols: u16) -> Vec<String> {
    screen_at(app, cols, 30)
}

fn screen_at(app: &mut App, cols: u16, rows: u16) -> Vec<String> {
    let mut t = Terminal::new(TestBackend::new(cols, rows)).unwrap();
    t.draw(|f| app.render(f)).unwrap();
    let buf = t.backend().buffer().clone();
    (0..buf.area.height)
        .map(|y| {
            let l: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            l.trim_end().to_string()
        })
        .collect()
}

/// The screen line ending with `summary`.
#[track_caller]
fn line_of(lines: &[String], summary: &str) -> String {
    lines
        .iter()
        .find(|l| l.ends_with(summary))
        .unwrap_or_else(|| panic!("no line {summary}: {lines:#?}"))
        .clone()
}

/// A log line after its status marker and space, up to its ID: the glyph
/// and indent columns.
fn lead(line: &str) -> String {
    let body: String = line.chars().skip(2).collect();
    body.split(|c: char| c.is_ascii_hexdigit())
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn a_merge_row_draws_its_fold_marker_and_size_before_the_summary() {
    let f = fixture();
    let mut app = f.app();
    let lines = screen(&mut app, 100);
    assert!(line_of(&lines, "Octopus x y z").ends_with(" ▸ +3 Octopus x y z"));
    assert!(line_of(&lines, "Merge n").ends_with(" ▸ +4 Merge n"));
    let m1 = line_of(&lines, "m1");
    assert!(!m1.contains('▸'), "{m1}");
    assert_eq!(lead(&m1), "", "spine rows keep their columns");
    app.fold_open(0);
    let lines = screen(&mut app, 100);
    assert!(line_of(&lines, "Octopus x y z").ends_with(" ▾ +3 Octopus x y z"));
    let leads: Vec<String> = ["x1", "y1", "z1"]
        .iter()
        .map(|s| lead(&line_of(&lines, s)))
        .collect();
    assert_eq!(leads, ["├ ", "├ ", "╰ "]);
}

#[test]
fn a_nested_open_fold_indents_twice_and_a_fold_more_row_sits_at_its_lead() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 3;
    let mut app = f.app_with(opts);
    open_fold(&mut app, "Merge n");
    open_fold(&mut app, "Merge s");
    let lines = screen(&mut app, 100);
    assert!(line_of(&lines, "Merge s").ends_with(" ▾ +1 Merge s"));
    assert_eq!(lead(&line_of(&lines, "Merge s")), "  ");
    assert_eq!(lead(&line_of(&lines, "s1")), "    ");
    assert_eq!(lead(&line_of(&lines, "n2")), "  ");
    // Merge n's group (Merge s, n2, n1) fills the page of 3: `… more`.
    let i = lines.iter().position(|l| l.ends_with("n1")).unwrap();
    assert_eq!(lines[i + 1], "    … more");
}

#[test]
fn a_closed_fold_shows_its_bubbles_marker_once_loaded() {
    let f = fixture();
    // Seen: the spine only (a seen file, so the first run marks nothing).
    let v = vcs::open(&f.root, vcs::OpenOptions::default()).unwrap();
    let spine = v.log_in(None, None, 200, true).unwrap();
    Seen::open(&f.cache, &f.root)
        .unwrap()
        .mark_all(&spine)
        .unwrap();
    let mut app = f.app();
    let marker = |app: &mut App| line_of(&screen(app, 100), "Octopus x y z").remove(0);
    assert_eq!(marker(&mut app), ' ', "not loaded: the merge's own");
    app.fold_open(0);
    assert_eq!(marker(&mut app), ' ', "open: the merge's own");
    app.fold_close(0);
    assert_eq!(app.rows()[0].status, Status::Seen);
    assert_eq!(marker(&mut app), '●', "closed: a new commit inside");
    app.fold_open(0);
    keys(&mut app, "m");
    app.fold_close(0);
    assert_eq!(marker(&mut app), ' ', "all seen: the merge's own");
}

#[test]
fn a_closed_fold_with_an_updated_commit_shows_updated_unless_one_is_new() {
    if !have_jj() {
        return;
    }
    let env = JjEnv::over_git(bubbles_repo);
    let v = vcs::open(&env.root, vcs::OpenOptions::default()).unwrap();
    let by = common::bubbles_by_summary(&*v, "::@ ~ root()");
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    // Everything seen but z1; x1 seen only as its change (rewritten since).
    let mut seen: Vec<CommitInfo> = by
        .iter()
        .filter(|(s, _)| !["x1", "z1"].contains(&s.as_str()))
        .map(|(_, c)| c.clone())
        .collect();
    seen.push(CommitInfo {
        commit: "f".repeat(40),
        ..by["x1"].clone()
    });
    Seen::open(&cache, &env.root)
        .unwrap()
        .mark_all(&seen)
        .unwrap();
    let mut opts = StartOptions::new(cache);
    opts.config.view.stats = false;
    let mut app = App::new(v, opts).unwrap();
    let at = row(&app, "Octopus x y z");
    app.fold_open(at);
    assert_eq!(app.rows()[row(&app, "x1")].status, Status::Updated);
    app.fold_close(at);
    let marker = |app: &mut App| line_of(&screen(app, 100), "Octopus x y z").remove(0);
    assert_eq!(marker(&mut app), '●', "z1 is new: new wins");
    app.fold_open(at);
    app.mark_row(row(&app, "z1"));
    app.fold_close(at);
    assert_eq!(marker(&mut app), '◐');
}

// The closed marker and the log's fit are kept between frames: each change
// below is made without the rebuild an open or a close does.

#[test]
fn a_closed_folds_marker_follows_marks_and_the_watermark_made_while_closed() {
    let f = fixture();
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut app = f.app();
    app.fold_open(0);
    app.fold_close(0);
    assert_eq!(app.row_status(0), Status::New, "x1 y1 z1 new");
    keys(&mut app, "m");
    assert_eq!(app.row_status(0), Status::Seen, "marked with the merge");
    app.set_watermark(1);
    assert_eq!(app.row_status(0), Status::New);
    app.mark_row(0);
    assert_eq!(app.rows()[0].status, Status::Seen);
    assert_eq!(app.row_status(0), Status::New, "the bubble is unseen again");
}

#[test]
fn a_closed_folds_marker_follows_a_page_that_lands_after_it_closed() {
    let f = fixture();
    seen_before(&f.cache, &f.root, &spine(&f.root));
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    open_fold(&mut app, "Merge n");
    keys(&mut app, "m");
    let rx = with_sender(&mut app, false);
    let more = row(&app, "… more");
    app.fold_open(more);
    let at = row(&app, "Merge n");
    app.fold_close(at);
    assert_eq!(app.row_status(at), Status::Seen, "the loaded page is seen");
    assert_eq!(settle_events(&mut app, &rx, 1), ["FoldPage"]);
    assert_eq!(app.row_status(at), Status::New, "n1 landed unseen");
}

#[test]
fn the_logs_fit_follows_a_fold_opening_and_closing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let long = "a side commit whose summary is much longer than any on the spine";
    let commits: Vec<_> = vec![
        ("base", vec![], vec![w("a", "a\n")]),
        (long, vec![1], vec![w("b", "b\n")]),
        ("m1", vec![1], vec![w("c", "c\n")]),
        ("Merge side", vec![3, 2], vec![w("b", "b\n")]),
    ];
    graph_repo(&root, &commits);
    let mut app = open(&root, StartOptions::new(tmp.path().join("cache")));
    let closed = app.log_fit();
    app.fold_open(0);
    let opened = app.log_fit();
    assert!(
        opened > closed + 30,
        "the side row is measured: {closed} {opened}"
    );
    app.fold_close(0);
    assert_eq!(app.log_fit(), closed);
}

#[test]
fn the_commit_list_draws_the_fold_marker_and_glyphs() {
    let f = fixture();
    let mut opts = f.opts();
    opts.config =
        Config::parse("[view]\nsidebar_commits = true\nheader = false\nsidebar_width = 40\n")
            .unwrap();
    let mut app = f.app_with(opts);
    app.event(AppEvent::Resize(160, 40));
    app.fold_open(0);
    open_fold(&mut app, "Merge n");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.screen(), Screen::Commit(0));
    let l = app.commit_layout(Rect::new(0, 0, 160, 39));
    let c = l.commits.expect("the commit list is shown");
    let lines = screen_at(&mut app, 160, 40);
    let list: Vec<String> = (c.y + 1..c.y + c.height)
        .map(|y| {
            let l = &lines[y as usize];
            l.chars()
                .skip(c.x as usize)
                .take(c.width as usize - 1)
                .collect::<String>()
        })
        .map(|l| l.trim_end().to_string())
        .collect();
    let row = |s: &str| line_of(&list, s);
    assert!(
        row("Octopus x y z").ends_with(" ▾ +3 Octopus x y z"),
        "{list:#?}"
    );
    assert!(row("Merge s").ends_with(" ▸ +1 Merge s"), "{list:#?}");
    let leads: Vec<String> = ["x1", "y1", "z1", "Merge s"]
        .iter()
        .map(|s| lead(&row(s)))
        .collect();
    assert_eq!(leads, ["├ ", "├ ", "╰ ", "  "]);
}

/// `lines` with the age field of each log row blanked: the 6 columns
/// (` {:>4} `) after the first 8-hex-digit id at column 2. Ages come from
/// the clock at draw time, so two renders can straddle a second.
fn mask_ages(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            let c: Vec<char> = l.chars().collect();
            let id = c.len() >= 16 && c[2..10].iter().all(|ch| ch.is_ascii_hexdigit());
            if !id {
                return l.clone();
            }
            c[..10].iter().chain(&['#'; 6]).chain(&c[16..]).collect()
        })
        .collect()
}

/// Every commit row of a linear log draws at the spine: its short id at
/// column 2, no fold glyph or label anywhere on the screen.
#[track_caller]
fn assert_spine_layout(app: &App, lines: &[String]) {
    for r in app.rows() {
        let id = short_id(&r.info);
        let line = lines
            .iter()
            .find(|l| l.contains(id))
            .unwrap_or_else(|| panic!("no line for {id}: {lines:#?}"));
        let at: String = line.chars().skip(2).take(8).collect();
        assert_eq!(at, id, "id not at column 2: {line:?}");
    }
    for l in lines {
        assert!(!l.contains(['▸', '▾', '├', '╰', '│']), "fold glyph: {l:?}");
    }
}

#[test]
fn a_linear_log_draws_the_same_with_folding_on_and_off() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let names = ["c1", "c2", "c3", "c4", "c5", "c6"];
    let commits: Vec<_> = names.iter().map(|m| (*m, vec![w(m, "x\n")])).collect();
    common::git_repo(&root, &commits);
    let mut app = open(&root, StartOptions::new(tmp.path().join("cache")));
    assert!(app.folding());
    keys(&mut app, "jj");
    let on = screen(&mut app, 100);
    assert_spine_layout(&app, &on);
    let fit = app.log_fit();
    app.set_folding(false);
    assert!(!app.folding());
    let off = screen(&mut app, 100);
    assert_spine_layout(&app, &off);
    assert_eq!(mask_ages(&off), mask_ages(&on));
    assert_eq!(app.log_fit(), fit);
}

// --- keys ------------------------------------------------------------------

#[test]
fn l_opens_a_merge_fold_and_h_closes_it_or_the_one_the_row_is_in() {
    let f = fixture();
    let mut app = f.app();
    // Off a merge, outside a fold: nothing.
    app.goto_summary("m1");
    keys(&mut app, "l");
    keys(&mut app, "h");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "m1");
    // l / Right on a merge opens it; again does nothing.
    app.goto_summary("Merge n");
    keys(&mut app, "l");
    assert!(app.rows()[app.cursor()].fold.unwrap().open);
    press(&mut app, KeyCode::Right);
    assert_eq!(
        summaries(&app)[1..6],
        ["Merge n", "Merge s", "n2", "n1", "m1"]
    );
    // l on a commit inside: nothing; h: closes the fold, onto its merge.
    app.goto_summary("n2");
    keys(&mut app, "l");
    assert_eq!(cursor_summary(&app), "n2");
    keys(&mut app, "h");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "Merge n");
    // A nested merge: Left inside it closes it; h on it (closed, inside
    // Merge n's fold) closes Merge n.
    keys(&mut app, "l");
    app.goto_summary("Merge s");
    keys(&mut app, "l");
    app.goto_summary("s1");
    press(&mut app, KeyCode::Left);
    assert_eq!(cursor_summary(&app), "Merge s");
    assert!(!app.rows()[app.cursor()].fold.unwrap().open);
    keys(&mut app, "h");
    assert_eq!(cursor_summary(&app), "Merge n");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    // h on an open merge closes it, the cursor kept.
    keys(&mut app, "lh");
    assert_eq!(cursor_summary(&app), "Merge n");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
}

#[test]
fn l_on_a_fold_more_row_loads_its_page_and_h_closes_its_fold() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    open_fold(&mut app, "Merge n");
    app.goto_summary("… more");
    keys(&mut app, "l");
    assert_eq!(app.screen(), Screen::Log);
    assert_eq!(
        summaries(&app),
        ["Octopus x y z", "Merge n", "Merge s", "n2", "n1"]
    );
    // h on the `… more` row closes its fold.
    let mut opts = f.opts();
    opts.limit = 2;
    let mut app = f.app_with(opts);
    open_fold(&mut app, "Merge n");
    app.goto_summary("… more");
    keys(&mut app, "h");
    assert_eq!(cursor_summary(&app), "Merge n");
    assert_eq!(summaries(&app), ["Octopus x y z", "Merge n"]);
}

#[test]
fn z_r_opens_every_fold_and_z_m_closes_them() {
    let f = fixture();
    let mut app = f.app();
    keys(&mut app, "zR");
    let all = summaries(&app);
    assert_eq!(all.len(), BUBBLES_SPINE.len() + 11, "{all:?}");
    assert!(all.contains(&"s1".to_string()), "nested opened too");
    app.goto_summary("s1");
    keys(&mut app, "zM");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "Merge n");
}

#[test]
fn bracket_steps_walk_open_folds_skip_closed_ones_and_fold_more_rows() {
    let f = fixture();
    let mut opts = f.opts();
    opts.limit = 3;
    let mut app = f.app_with(opts);
    open_fold(&mut app, "Merge n");
    assert_eq!(
        summaries(&app),
        [
            "Octopus x y z",
            "Merge n",
            "Merge s",
            "n2",
            "n1",
            "… more",
            "m1"
        ]
    );
    let title = |app: &App| {
        let Screen::Commit(i) = app.screen() else {
            panic!("not on the commit screen")
        };
        assert_eq!(app.commit_id(), Some(app.rows()[i].info.commit.as_str()));
        app.rows()[i].info.summary.clone()
    };
    app.goto_summary("Merge n");
    press(&mut app, KeyCode::Enter);
    keys(&mut app, "]]");
    assert_eq!(title(&app), "Merge s", "an open fold is walked");
    keys(&mut app, "]]");
    assert_eq!(title(&app), "n2", "a closed one (Merge s) is skipped");
    keys(&mut app, "]]]]");
    assert_eq!(title(&app), "m1", "past the fold's `… more` row");
    keys(&mut app, "[[");
    assert_eq!(title(&app), "n1", "back over it too");
}

#[test]
fn leader_m_flips_folding_and_keeps_a_spine_commit() {
    let f = fixture();
    let mut app = f.app();
    app.goto_summary("m1");
    keys(&mut app, " m");
    assert!(!app.folding());
    assert_eq!(app.status(), "merges flat");
    assert_eq!(app.rows().len(), BUBBLES_SPINE.len() + 11);
    assert_eq!(cursor_summary(&app), "m1");
    keys(&mut app, " m");
    assert!(app.folding());
    assert_eq!(app.status(), "merges folded");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "m1");
}

#[test]
fn leader_m_from_inside_an_open_fold_comes_back_on_its_merge() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    app.goto_summary("n2");
    keys(&mut app, " m");
    assert_eq!(cursor_summary(&app), "n2");
    // Open folds are not kept through folding off.
    keys(&mut app, " m");
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert_eq!(cursor_summary(&app), "Merge n");
}

#[test]
fn leader_m_on_the_commit_screen_keeps_the_open_commit() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    app.goto_summary("n2");
    press(&mut app, KeyCode::Enter);
    let open = app.commit_id().unwrap().to_string();
    keys(&mut app, " m");
    assert!(!app.folding());
    let Screen::Commit(i) = app.screen() else {
        panic!("closed the view")
    };
    assert_eq!(app.rows()[i].info.commit, open, "re-pointed at it");
    // Back on, n2 is inside a closed fold: still open, no row marked.
    keys(&mut app, " m");
    assert!(app.folding());
    assert!(matches!(app.screen(), Screen::Commit(_)));
    assert_eq!(app.commit_id(), Some(open.as_str()));
    assert_eq!(app.commit_list_open_row(), None);
}

/// The open commit's row summary, on the commit screen.
fn open_title(app: &App) -> String {
    let Screen::Commit(i) = app.screen() else {
        panic!("not on the commit screen")
    };
    assert_eq!(app.commit_id(), Some(app.rows()[i].info.commit.as_str()));
    app.rows()[i].info.summary.clone()
}

#[test]
fn leader_m_with_the_open_commit_in_a_closed_fold_steps_from_its_old_place() {
    let f = fixture();
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    app.goto_summary("n2");
    press(&mut app, KeyCode::Enter);
    keys(&mut app, " m");
    // Back on, n2 is hidden in the closed Merge n.
    keys(&mut app, " m");
    keys(&mut app, "]]");
    assert_eq!(open_title(&app), "m1");
    let mut app = f.app();
    open_fold(&mut app, "Merge n");
    app.goto_summary("n2");
    press(&mut app, KeyCode::Enter);
    keys(&mut app, " m");
    keys(&mut app, " m");
    keys(&mut app, "[[");
    assert_eq!(open_title(&app), "Merge n");
}

#[test]
fn leader_m_keeps_a_path_change_s_hidden_open_commit() {
    let f = fixture();
    let mut app = f.app();
    keys(&mut app, " m");
    app.goto_summary("n2");
    press(&mut app, KeyCode::Enter);
    // From the commit list, a path that drops n2.
    keys(&mut app, " E");
    ctrl(&mut app, 'h');
    ctrl(&mut app, 'j');
    keys(&mut app, "F");
    ctrl(&mut app, 'u');
    keys(&mut app, "b/");
    press(&mut app, KeyCode::Enter);
    assert_eq!(summaries(&app), ["b2", "b1"]);
    keys(&mut app, " m");
    keys(&mut app, " m");
    keys(&mut app, "]]");
    assert_eq!(open_title(&app), "b2");
}

/// A [`vcs::Vcs`] counting the reads startup must not make on the UI
/// thread (`merge_size`, `working_status_in`); the rest goes through.
struct StartReads {
    inner: Box<dyn vcs::Vcs>,
    reads: std::rc::Rc<std::cell::Cell<usize>>,
}

impl vcs::Vcs for StartReads {
    fn kind(&self) -> vcs::Kind {
        self.inner.kind()
    }
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn open_options(&self) -> vcs::OpenOptions {
        self.inner.open_options()
    }
    fn log(&self, revset: Option<&str>, limit: usize) -> anyhow::Result<Vec<CommitInfo>> {
        self.inner.log(revset, limit)
    }
    fn log_in(
        &self,
        revset: Option<&str>,
        path: Option<&str>,
        limit: usize,
        spine: bool,
    ) -> anyhow::Result<Vec<CommitInfo>> {
        self.inner.log_in(revset, path, limit, spine)
    }
    fn spine_flat(&self, revset: Option<&str>) -> anyhow::Result<bool> {
        self.inner.spine_flat(revset)
    }
    fn current_branch(&self) -> anyhow::Result<Option<String>> {
        self.inner.current_branch()
    }
    fn branch_revset(
        &self,
        branch: &str,
        trunk: Option<&str>,
        with_working_copy: bool,
    ) -> anyhow::Result<String> {
        self.inner.branch_revset(branch, trunk, with_working_copy)
    }
    fn merge_size(&self, merge: &str) -> anyhow::Result<usize> {
        self.reads.set(self.reads.get() + 1);
        self.inner.merge_size(merge)
    }
    fn working_status_in(&self, path: Option<&str>) -> anyhow::Result<Option<vcs::WorkingStatus>> {
        self.reads.set(self.reads.get() + 1);
        self.inner.working_status_in(path)
    }
    fn show(&self, commit: &str, context: vcs::Context) -> anyhow::Result<vcs::CommitDiff> {
        self.inner.show(commit, context)
    }
    fn stat(&self, commit: &str) -> anyhow::Result<vcs::CommitStat> {
        self.inner.stat(commit)
    }
}

#[test]
fn new_with_sender_reads_sizes_and_working_row_on_workers() {
    let f = fixture();
    std::fs::write(f.root.join("scratch.txt"), "x\n").unwrap();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let v = StartReads {
        inner: vcs::open(&f.root, vcs::OpenOptions::default()).unwrap(),
        reads: reads.clone(),
    };
    let (tx, rx) = mpsc::channel();
    let mut app = App::new_with_sender(Box::new(v), f.opts(), tx).unwrap();
    assert_eq!(
        reads.get(),
        0,
        "start read sizes or status on the UI thread"
    );
    assert_eq!(summaries(&app), BUBBLES_SPINE);
    assert!(
        app.rows()
            .iter()
            .all(|r| r.fold.is_none_or(|f| f.size.is_none()))
    );
    assert_eq!(app.working_row_index(), None);
    // One MergeSizes, one WorkingRow, and a first run's bubble marks.
    let mut kinds = settle_events(&mut app, &rx, 3);
    kinds.sort_unstable();
    assert_eq!(kinds, ["BubblesLoaded", "MergeSizes", "other"]);
    assert_eq!(reads.get(), 0);
    let size = |s: &str| app.rows()[row(&app, s)].fold.unwrap().size;
    assert_eq!(size("Octopus x y z"), Some(3));
    assert_eq!(size("Merge n"), Some(4));
    // Untouched on a checked-out branch, the cursor starts on the working
    // row as it would have synchronously (all seen: row 0).
    assert_eq!(app.branch_name(), Some("main"));
    assert_eq!(app.working_row_index(), Some(0), "{:?}", summaries(&app));
    assert_eq!(app.cursor(), 0);
}
