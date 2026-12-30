mod common;

use std::path::{Path, PathBuf};

use common::{
    assert_same, bubbles_by_summary, bubbles_repo, check_bubbles_groups, check_bubbles_path,
    check_bubbles_sizes, check_bubbles_spine, commit, git, git_branch_repo, git_dir_snapshot,
    git_repo, rm, sh, snapshot, summaries_of, w,
};
use debrief::vcs::{self, Context, Kind, LineKind};

/// A repo with three commits: add, modify + add, rename with edit.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    git_repo(
        &root,
        &[
            (
                "first\n\nbody line",
                vec![w("a.txt", "one\ntwo\nthree\n"), w("sub/keep.txt", "keep\n")],
            ),
            (
                "second",
                vec![
                    w("a.txt", "one\nTWO\nthree\n"),
                    w("b.txt", "b1\nb2\nb3\nb4\nb5\n"),
                ],
            ),
            (
                "third: rename",
                vec![rm("b.txt"), w("c d.txt", "b1\nb2\nb3\nb4\nB5\n")],
            ),
        ],
    );
    let root = root.canonicalize().unwrap();
    (tmp, root)
}

fn git_snapshot(root: &Path) -> (common::Snapshot, String) {
    (
        git_dir_snapshot(&root.join(".git")),
        sh(
            root,
            "git",
            &["--no-optional-locks", "status", "--porcelain"],
        ),
    )
}

#[test]
fn log_lists_newest_first_with_fields() {
    let (_t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    assert_eq!(v.kind(), Kind::Git);
    assert_eq!(v.root(), root);
    let log = v.log(None, 200).unwrap();
    let summaries: Vec<_> = log.iter().map(|c| c.summary.as_str()).collect();
    assert_eq!(summaries, ["third: rename", "second", "first"]);
    for c in &log {
        assert_eq!(c.commit.len(), 40);
        assert_eq!(c.change, None);
        assert_eq!(c.author, "t");
        assert!(c.time > 1_600_000_000);
    }
    assert_eq!(log[0].parents, vec![log[1].commit.clone()]);
    assert_eq!(log[1].parents, vec![log[2].commit.clone()]);
    assert!(log[2].parents.is_empty());
    assert_eq!(v.log(None, 2).unwrap().len(), 2);
    let ranged = v.log(Some("HEAD~2..HEAD"), 200).unwrap();
    assert_eq!(ranged.len(), 2);
}

#[test]
fn show_parses_files() {
    let (_t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let log = v.log(None, 10).unwrap();

    let third = v.show(&log[0].commit, Context::Default).unwrap();
    assert_eq!(third.message, "third: rename");
    assert_eq!(third.files.len(), 1);
    let f = &third.files[0];
    assert_eq!(f.old_path.as_deref(), Some("b.txt"));
    assert_eq!(f.new_path.as_deref(), Some("c d.txt"));
    let l = &f.hunks[0].lines;
    assert!(
        l.iter()
            .any(|l| l.kind == LineKind::Added && l.text == "B5")
    );

    let second = v.show(&log[1].commit, Context::Default).unwrap();
    let names: Vec<_> = second
        .files
        .iter()
        .map(|f| (f.old_path.as_deref(), f.new_path.as_deref()))
        .collect();
    assert_eq!(
        names,
        [(Some("a.txt"), Some("a.txt")), (None, Some("b.txt"))]
    );
    // Short and symbolic revisions resolve too.
    assert_eq!(v.show("HEAD~1", Context::Default).unwrap(), second);
}

#[test]
fn root_commit_shows_added_files() {
    let (_t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let first = v.log(None, 10).unwrap().pop().unwrap();
    let d = v.show(&first.commit, Context::Default).unwrap();
    assert_eq!(d.message, "first\n\nbody line");
    let added: Vec<_> = d.files.iter().map(|f| f.new_path.as_deref()).collect();
    assert_eq!(added, [Some("a.txt"), Some("sub/keep.txt")]);
    assert!(d.files.iter().all(|f| f.old_path.is_none()));
}

#[test]
fn root_commit_shows_files_despite_show_root_false() {
    let (_t, root) = repo();
    git(&root, &["config", "log.showRoot", "false"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let first = v.log(None, 10).unwrap().pop().unwrap();
    let d = v.show(&first.commit, Context::Default).unwrap();
    let added: Vec<_> = d.files.iter().map(|f| f.new_path.as_deref()).collect();
    assert_eq!(added, [Some("a.txt"), Some("sub/keep.txt")]);
}

#[test]
fn merge_shows_first_parent_diff() {
    let (_t, root) = repo();
    git(&root, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    std::fs::write(root.join("side.txt"), "side\n").unwrap();
    commit(&root, "side");
    git(&root, &["checkout", "-q", "-"]);
    git(&root, &["merge", "-q", "--no-edit", "side"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let head = &v.log(None, 1).unwrap()[0];
    assert_eq!(head.parents.len(), 2);
    let d = v.show(&head.commit, Context::Default).unwrap();
    let names: Vec<_> = d.files.iter().map(|f| f.new_path.as_deref()).collect();
    assert_eq!(names, [Some("side.txt")]);
}

#[test]
fn open_finds_root_from_subdir_file_symlink_and_relative_path() {
    let (t, root) = repo();
    assert_eq!(
        vcs::open(&root.join("sub"), vcs::OpenOptions::default())
            .unwrap()
            .root(),
        root
    );
    assert_eq!(
        vcs::open(&root.join("sub/keep.txt"), vcs::OpenOptions::default())
            .unwrap()
            .root(),
        root
    );
    let link = t.path().join("link");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    assert_eq!(
        vcs::open(&link.join("sub"), vcs::OpenOptions::default())
            .unwrap()
            .root(),
        root
    );
    // A relative path, resolved against the test process's cwd.
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let ups = cwd.components().count() - 1;
    let rel: PathBuf = std::iter::repeat_n("..", ups)
        .collect::<PathBuf>()
        .join(root.strip_prefix("/").unwrap());
    assert_eq!(
        vcs::open(&rel, vcs::OpenOptions::default()).unwrap().root(),
        root
    );
}

#[test]
fn open_keeps_trailing_newline_in_root_name() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ends\n");
    if std::fs::create_dir(&root).is_err() {
        eprintln!("skipped: filesystem refuses a newline in a directory name");
        return;
    }
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    commit(&root, "first");
    let root = root.canonicalize().unwrap();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    assert_eq!(v.root(), root);
    assert_eq!(v.log(None, 10).unwrap().len(), 1);
}

#[test]
fn open_outside_a_repo_errors() {
    let t = tempfile::tempdir().unwrap();
    let err = vcs::open(t.path(), vcs::OpenOptions::default())
        .err()
        .unwrap()
        .to_string();
    assert!(err.starts_with("not a git or jj repository: "), "{err}");
}

#[test]
fn log_and_show_do_not_write() {
    let (_t, root) = repo();
    let before = git_snapshot(&root);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    for c in v.log(None, 200).unwrap() {
        v.show(&c.commit, Context::Default).unwrap();
    }
    v.log(Some("HEAD~1"), 5).unwrap();
    let after = git_snapshot(&root);
    assert_same(&before.0, &after.0);
    assert_eq!(before.1, after.1);
}

#[test]
fn hostile_config_still_parses_and_writes_nothing() {
    let (_t, root) = repo();
    git(&root, &["config", "diff.noprefix", "true"]);
    git(&root, &["config", "diff.mnemonicPrefix", "true"]);
    git(&root, &["config", "core.quotePath", "false"]);
    git(
        &root,
        &[
            "config",
            "diff.up.textconv",
            r#"sh -c "tr a-z A-Z < \"$0\"""#,
        ],
    );
    git(&root, &["config", "diff.up.cachetextconv", "true"]);
    git(&root, &["config", "diff.external", "false"]);
    std::fs::write(root.join(".gitattributes"), "*.txt diff=up\n").unwrap();
    std::fs::write(root.join("é.txt"), "lower\n").unwrap();
    commit(&root, "attrs");

    let before = git_snapshot(&root);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let head = &v.log(None, 1).unwrap()[0];
    let d = v.show(&head.commit, Context::Default).unwrap();
    let names: Vec<_> = d.files.iter().map(|f| f.new_path.as_deref()).collect();
    assert_eq!(names, [Some(".gitattributes"), Some("é.txt")]);
    // No textconv: the original text, not upper-cased.
    assert_eq!(d.files[1].hunks[0].lines[0].text, "lower");
    let after = git_snapshot(&root);
    assert_same(&before.0, &after.0);
    let refs = sh(&root, "git", &["for-each-ref", "--format=%(refname)"]);
    assert!(!refs.contains("refs/notes/textconv"), "{refs}");
}

#[test]
fn show_and_log_shape_ignore_output_config() {
    let (t, root) = repo();
    let sub = t.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "s"]);
    let url = sub.to_str().unwrap();
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            url,
            "sm",
        ],
    );
    std::fs::write(root.join("z.txt"), "z\n").unwrap();
    commit(&root, "é sub");
    let order = t.path().join("order");
    std::fs::write(&order, "z.txt\nsm\n").unwrap();
    git(
        &root,
        &["config", "diff.orderFile", order.to_str().unwrap()],
    );
    git(&root, &["config", "diff.submodule", "log"]);
    git(&root, &["config", "diff.ignoreSubmodules", "all"]);
    git(&root, &["config", "i18n.logOutputEncoding", "ISO-8859-1"]);

    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let head = &v.log(None, 1).unwrap()[0];
    assert_eq!(head.summary, "é sub");
    let d = v.show(&head.commit, Context::Default).unwrap();
    assert_eq!(d.message, "é sub");
    let names: Vec<_> = d.files.iter().map(|f| f.new_path.as_deref()).collect();
    assert_eq!(names, [Some(".gitmodules"), Some("sm"), Some("z.txt")]);
}

#[test]
fn option_like_revisions_are_rejected() {
    let (t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let out = t.path().join("x");
    let flag = format!("--output={}", out.display());
    assert!(v.log(Some(&flag), 10).is_err());
    assert!(v.show(&flag, Context::Default).is_err());
    assert!(v.log_in(Some(&flag), None, 10, true).is_err());
    assert!(v.fold(&flag, "HEAD", None, 10).is_err());
    assert!(v.fold("HEAD", &flag, None, 10).is_err());
    assert!(v.merge_size(&flag).is_err());
    assert!(v.bubble(&flag, 10).is_err());
    assert!(!out.exists());
}

/// [`bubbles_repo`], opened.
fn bubbles() -> (tempfile::TempDir, Box<dyn vcs::Vcs>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    bubbles_repo(&root);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    (tmp, v)
}

#[test]
fn spine_lists_first_parents() {
    let (_t, v) = bubbles();
    check_bubbles_spine(&*v, None, &[]);
    check_bubbles_spine(&*v, Some("main"), &[]);
}

#[test]
fn fold_lists_each_group_of_a_merge() {
    let (_t, v) = bubbles();
    check_bubbles_groups(&*v, &bubbles_by_summary(&*v, "HEAD"));
}

#[test]
fn merge_size_and_bubble_count_nested_commits() {
    let (_t, v) = bubbles();
    check_bubbles_sizes(&*v, &bubbles_by_summary(&*v, "HEAD"));
}

#[test]
fn batched_sizes_and_bubbles_match_each_merge_read_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    common::graph_repo(&root, &common::tangled(1, 25));
    // A merge of an unrelated history on top.
    let tree = git(&root, &["rev-parse", "HEAD^{tree}"]);
    let other = git(&root, &["commit-tree", tree.trim(), "-m", "other root"]);
    let args = ["-p", "HEAD", "-p", other.trim(), "-m", "unrelated"];
    let top = git(&root, &[&["commit-tree", tree.trim()], &args[..]].concat());
    git(&root, &["reset", "-q", "--hard", top.trim()]);

    let v = open(&root);
    let spine = v.log_in(None, None, 1000, true).unwrap();
    let merges = common::merge_ids(&spine);
    assert!(merges.len() > 15, "{}", merges.len());
    common::check_batched(&*v, &merges);
    // Spine merges a path lists, with others left out between them.
    let some = common::merge_ids(&v.log_in(None, Some("p"), 1000, true).unwrap());
    assert!(some.len() > 1 && some.len() < merges.len());
    common::check_batched(&*v, &some);
    // Every merge, nested ones too, in either order: many chains.
    let mut all = common::merge_ids(&v.log(None, 1000).unwrap());
    assert!(all.len() > merges.len());
    common::check_batched(&*v, &all);
    all.reverse();
    common::check_batched(&*v, &all);
    common::check_batched(&*v, &[]);

    // A commit without a parent has no size: the batch fails as it does
    // alone, and costs the others nothing.
    let mut bad = merges[..3].to_vec();
    bad.insert(1, spine.last().unwrap().commit.clone());
    assert!(v.merge_size(&bad[1]).is_err());
    assert!(v.merge_sizes(&bad).is_err());
    let got = common::read_bubbles(&*v, &bad, 10);
    let ok: Vec<bool> = got.iter().map(Result::is_ok).collect();
    assert_eq!(ok, [true, false, true, true]);
}

#[test]
fn spine_with_a_path_lists_merges_whose_bubble_touched_it() {
    let (_t, v) = bubbles();
    check_bubbles_path(&*v, None, &bubbles_by_summary(&*v, "HEAD"));
}

#[test]
fn linear_history_is_the_same_spine_or_not() {
    let (_t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let flat = v.log_in(None, None, 10, false).unwrap();
    assert_eq!(flat.len(), 3);
    assert_eq!(v.log_in(None, None, 10, true).unwrap(), flat);
    let a = v.log_in(None, Some("a.txt"), 10, false).unwrap();
    assert_eq!(v.log_in(None, Some("a.txt"), 10, true).unwrap(), a);
    assert_eq!(v.merge_size(&flat[0].commit).unwrap(), 0);
}

#[test]
fn failed_command_carries_stderr() {
    let (_t, root) = repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let err = format!("{:#}", v.log(Some("no-such-ref"), 10).err().unwrap());
    assert!(err.contains("no-such-ref"), "{err}");
    assert!(v.show("no-such-ref", Context::Default).is_err());
}

#[test]
fn partial_clone_missing_objects_error() {
    let (t, root) = repo();
    let clone = t.path().join("clone");
    git(&root, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", root.display());
    let ok = std::process::Command::new("git")
        .args(common::TEST_GIT)
        .args(["clone", "-q", "--no-checkout"])
        .args(["--filter=blob:none", &url])
        .arg(&clone)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let missing = ok
        && sh(
            &clone,
            "git",
            &["rev-list", "--objects", "--missing=print", "--all"],
        )
        .lines()
        .any(|l| l.starts_with('?'));
    if !missing {
        eprintln!("skipping: partial clone from a local path is unavailable");
        return;
    }
    let before = snapshot(&clone.join(".git"));
    let v = vcs::open(&clone, vcs::OpenOptions::default()).unwrap();
    let log = v.log(None, 10).unwrap();
    assert_eq!(log.len(), 3);
    // Blobs are missing and --no-lazy-fetch forbids fetching them.
    assert!(v.show(&log[0].commit, Context::Default).is_err());
    assert_same(&before, &snapshot(&clone.join(".git")));
}

// The working copy.

fn open(root: &Path) -> Box<dyn vcs::Vcs> {
    vcs::open(root, vcs::OpenOptions::default()).unwrap()
}

#[test]
fn clean_tree_has_no_working_copy() {
    let (_t, root) = repo();
    assert_eq!(open(&root).working_copy(Context::Default).unwrap(), None);
    // An ignored file doesn't count.
    std::fs::write(root.join(".git/info/exclude"), "*.log\n").unwrap();
    std::fs::write(root.join("x.log"), "x\n").unwrap();
    assert_eq!(open(&root).working_copy(Context::Default).unwrap(), None);
}

#[test]
fn working_status_counts_what_working_copy_lists_and_writes_nothing() {
    let (_t, root) = repo();
    let v = open(&root);
    assert_eq!(v.working_status().unwrap(), None);
    // Stat data changed, contents not: still clean.
    let keep = root.join("sub/keep.txt");
    let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(&keep)
        .unwrap()
        .set_modified(t)
        .unwrap();
    std::fs::write(root.join(".git/info/exclude"), "*.log\n").unwrap();
    std::fs::write(root.join("x.log"), "x\n").unwrap();
    assert_eq!(v.working_status().unwrap(), None);
    // A staged rename (one record, two paths), an edit, an untracked file.
    git(&root, &["mv", "c d.txt", "e.txt"]);
    std::fs::write(root.join("a.txt"), "changed\n").unwrap();
    std::fs::write(root.join("new.txt"), "n\n").unwrap();
    let before = git_snapshot(&root);
    let s = v.working_status().unwrap().unwrap();
    let w = v.working_copy(Context::Default).unwrap().unwrap();
    assert_eq!(s.files, 3);
    assert_eq!(s, (&w).into());
    assert_eq!(s.base.unwrap().summary, "third: rename");
    let after = git_snapshot(&root);
    assert_same(&before.0, &after.0);
    assert_eq!(before.1, after.1);
}

#[test]
fn dirty_tracked_file_is_the_working_copy_on_head() {
    let (_t, root) = repo();
    std::fs::write(root.join("a.txt"), "one\nTWO\nthree\nfour\n").unwrap();
    let v = open(&root);
    let w = v.working_copy(Context::Default).unwrap().unwrap();
    assert_eq!(w.files, 1);
    assert_eq!(w.diff.message, "");
    let head = &v.log(None, 1).unwrap()[0];
    assert_eq!(w.base.as_ref(), Some(head));
    let f = &w.diff.files[0];
    assert_eq!(f.new_path.as_deref(), Some("a.txt"));
    let added: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .filter(|l| l.kind == LineKind::Added)
        .map(|l| (l.new, l.text.as_str()))
        .collect();
    assert_eq!(added, [(Some(4), "four")]);
}

#[test]
fn untracked_files_show_as_added() {
    let (_t, root) = repo();
    std::fs::write(root.join("new.txt"), "n1\nn2").unwrap();
    std::fs::write(root.join("empty.txt"), "").unwrap();
    let w = open(&root).working_copy(Context::Default).unwrap().unwrap();
    assert_eq!(w.files, 2);
    let f = w
        .diff
        .files
        .iter()
        .find(|f| f.new_path.as_deref() == Some("new.txt"))
        .unwrap();
    assert_eq!(f.old_path, None);
    let lines: Vec<_> = f.hunks[0]
        .lines
        .iter()
        .map(|l| (l.kind, l.new, l.text.as_str(), l.no_newline))
        .collect();
    assert_eq!(
        lines,
        [
            (LineKind::Added, Some(1), "n1", false),
            (LineKind::Added, Some(2), "n2", true)
        ]
    );
    let e = w
        .diff
        .files
        .iter()
        .find(|f| f.new_path.as_deref() == Some("empty.txt"))
        .unwrap();
    assert!(e.hunks.is_empty() && !e.binary && e.note.is_none());
}

#[test]
fn binary_large_symlink_and_special_untracked_files() {
    let (_t, root) = repo();
    let mut bin = b"text".to_vec();
    bin.push(0);
    std::fs::write(root.join("bin.dat"), &bin).unwrap();
    let big = "x\n".repeat(600 * 1024);
    std::fs::write(root.join("big.txt"), big).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", root.join("link")).unwrap();
    let fifo = root.join("fifo");
    sh(&root, "mkfifo", &[fifo.to_str().unwrap()]);
    // git lists no fifos as untracked; check the reader on its own.
    assert_eq!(
        vcs::untracked_file(&root, "fifo").note.as_deref(),
        Some(vcs::SPECIAL_FILE)
    );
    let w = open(&root).working_copy(Context::Default).unwrap().unwrap();
    let by = |p: &str| {
        w.diff
            .files
            .iter()
            .find(|f| f.new_path.as_deref() == Some(p))
            .unwrap_or_else(|| panic!("{p} missing: {:?}", w.diff.files))
    };
    assert!(by("bin.dat").binary);
    assert!(by("bin.dat").hunks.is_empty());
    assert_eq!(by("big.txt").note.as_deref(), Some(vcs::TOO_LARGE));
    assert!(by("big.txt").hunks.is_empty());
    let link = &by("link").hunks[0].lines;
    assert_eq!(link.len(), 1);
    assert_eq!(link[0].text, "/etc/passwd", "the target, not followed");
}

#[test]
fn deleted_and_renamed_tracked_files() {
    let (_t, root) = repo();
    std::fs::remove_file(root.join("sub/keep.txt")).unwrap();
    std::fs::rename(root.join("a.txt"), root.join("z.txt")).unwrap();
    let w = open(&root).working_copy(Context::Default).unwrap().unwrap();
    let names: Vec<_> = w
        .diff
        .files
        .iter()
        .map(|f| (f.old_path.as_deref(), f.new_path.as_deref()))
        .collect();
    // Without the index, the rename is a delete plus an untracked add.
    assert!(names.contains(&(Some("sub/keep.txt"), None)), "{names:?}");
    assert!(names.contains(&(Some("a.txt"), None)), "{names:?}");
    assert!(names.contains(&(None, Some("z.txt"))), "{names:?}");
}

fn unborn(format: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", &format!("--object-format={format}")]);
    let root = root.canonicalize().unwrap();
    (tmp, root)
}

#[test]
fn unborn_head_diffs_against_the_empty_tree() {
    for format in ["sha1", "sha256"] {
        let (_t, root) = unborn(format);
        let v = open(&root);
        assert!(v.log(None, 10).unwrap().is_empty(), "{format}");
        assert!(v.log(Some("HEAD"), 10).is_err(), "a named revision errors");
        assert_eq!(v.working_copy(Context::Default).unwrap(), None, "{format}");
        std::fs::write(root.join("staged.txt"), "s\n").unwrap();
        git(&root, &["add", "staged.txt"]);
        std::fs::write(root.join("loose.txt"), "l\n").unwrap();
        let before = git_snapshot(&root);
        let w = v.working_copy(Context::Default).unwrap().unwrap();
        assert_eq!(w.base, None, "{format}");
        let mut names: Vec<_> = w
            .diff
            .files
            .iter()
            .map(|f| (f.old_path.as_deref(), f.new_path.as_deref()))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [(None, Some("loose.txt")), (None, Some("staged.txt"))],
            "{format}"
        );
        assert_same(&before.0, &git_snapshot(&root).0);
    }
}

#[test]
fn working_copy_writes_nothing() {
    let (_t, root) = repo();
    std::fs::write(root.join("a.txt"), "changed\n").unwrap();
    std::fs::write(root.join("new.txt"), "n\n").unwrap();
    // Touch a tracked file without changing it: a refreshing git would
    // rewrite the index's stat data.
    let keep = root.join("sub/keep.txt");
    let t = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(&keep)
        .unwrap()
        .set_modified(t)
        .unwrap();
    let before = git_snapshot(&root);
    let v = open(&root);
    for _ in 0..2 {
        v.working_copy(Context::Default).unwrap().unwrap();
    }
    let after = git_snapshot(&root);
    assert_same(&before.0, &after.0);
    assert_eq!(before.1, after.1);
}

#[test]
fn split_index_contents_stay_unchanged() {
    let (_t, root) = repo();
    git(&root, &["update-index", "--split-index"]);
    git(&root, &["config", "splitIndex.sharedIndexExpire", "now"]);
    let shared: Vec<_> = std::fs::read_dir(root.join(".git"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("sharedindex.")
        })
        .collect();
    assert!(!shared.is_empty(), "no shared index");
    // Age it, so a refresh would be visible.
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400);
    for p in &shared {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    std::fs::write(root.join("a.txt"), "changed\n").unwrap();
    let before = git_snapshot(&root);
    let raw_before = snapshot(&root.join(".git"));
    let v = open(&root);
    v.working_copy(Context::Default).unwrap().unwrap();
    v.log(None, 5).unwrap();
    assert_same(&before.0, &git_snapshot(&root).0);
    // Every file's contents, shared index included, are unchanged.
    let raw_after = snapshot(&root.join(".git"));
    let contents = |s: &common::Snapshot| -> Vec<_> {
        s.iter().map(|(p, (h, n, _))| (p.clone(), *h, *n)).collect()
    };
    assert_eq!(contents(&raw_before), contents(&raw_after));
}

fn stat_row(s: &vcs::FileStat) -> (Option<&str>, &str, Option<u32>, Option<u32>) {
    (s.old_path.as_deref(), s.path.as_str(), s.added, s.removed)
}

#[test]
fn stat_counts_modify_add_delete_rename_and_binary() {
    let (_t, root) = repo();
    std::fs::write(root.join("bin"), b"\0\x01").unwrap();
    commit(&root, "add bin");
    std::fs::write(root.join("a.txt"), "one\nTWO\nthree\nfour\n").unwrap();
    std::fs::remove_file(root.join("sub/keep.txt")).unwrap();
    std::fs::write(root.join("bin"), b"\0\x02").unwrap();
    std::fs::write(root.join("new.txt"), "n\n").unwrap();
    git(&root, &["mv", "c d.txt", "e.txt"]);
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Ann Author",
            "-c",
            "user.email=ann@example.com",
            "commit",
            "-q",
            "-m",
            "mixed\n\nbody",
        ],
    );
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let head = v.log(None, 1).unwrap().remove(0);
    let s = v.stat(&head.commit).unwrap();
    assert_eq!(s.message, "mixed\n\nbody");
    assert_eq!(s.author, "Ann Author");
    assert_eq!(s.email, "ann@example.com");
    assert_eq!(s.time, head.time);
    let mut rows: Vec<_> = s.files.iter().map(stat_row).collect();
    rows.sort_by_key(|r| r.1);
    assert_eq!(
        rows,
        [
            (None, "a.txt", Some(1), Some(0)),
            (None, "bin", None, None),
            (Some("c d.txt"), "e.txt", Some(0), Some(0)),
            (None, "new.txt", Some(1), Some(0)),
            (None, "sub/keep.txt", Some(0), Some(1)),
        ]
    );
    // The root commit, and a short revision.
    let first = v.stat("HEAD~4").unwrap();
    assert_eq!(first.message, "first\n\nbody line");
    let rows: Vec<_> = first.files.iter().map(stat_row).collect();
    assert_eq!(
        rows,
        [
            (None, "a.txt", Some(3), Some(0)),
            (None, "sub/keep.txt", Some(1), Some(0))
        ]
    );
    assert!(v.stat("--all").is_err());
}

#[test]
fn stat_of_an_empty_commit_has_no_files() {
    let (_t, root) = repo();
    git(&root, &["commit", "-q", "--allow-empty", "-m", "empty"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let s = v.stat("HEAD").unwrap();
    assert_eq!(s.message, "empty");
    assert!(s.files.is_empty());
}

/// 40 numbered lines, then line 20 changed.
fn long_file_repo() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    let mut lines: Vec<String> = (1..=40).map(|i| format!("line {i}")).collect();
    std::fs::write(root.join("f.txt"), lines.join("\n") + "\n").unwrap();
    commit(&root, "base");
    lines[19] = "line twenty".into();
    std::fs::write(root.join("f.txt"), lines.join("\n") + "\n").unwrap();
    commit(&root, "change");
    (tmp, root.canonicalize().unwrap())
}

fn new_lines(f: &vcs::FileDiff) -> Vec<u32> {
    f.hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter_map(|l| l.new)
        .collect()
}

#[test]
fn full_context_shows_the_whole_file() {
    let (_t, root) = long_file_repo();
    let v = open(&root);
    let hunks = v.show("HEAD", Context::Default).unwrap();
    // Default is git's three lines of context.
    assert_eq!(new_lines(&hunks.files[0]), (17..=23).collect::<Vec<_>>());
    let full = v.show("HEAD", Context::Full).unwrap();
    assert_eq!(full.message, hunks.message);
    let f = &full.files[0];
    assert_eq!(f.hunks.len(), 1, "one hunk header per file");
    assert_eq!(new_lines(f), (1..=40).collect::<Vec<_>>());
    assert_eq!(f.hunks[0].lines[0].text, "line 1");
    let changed = |d: &vcs::CommitDiff| -> usize {
        d.files[0]
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind != LineKind::Context)
            .count()
    };
    assert_eq!(changed(&full), changed(&hunks));
}

#[test]
fn full_context_working_copy() {
    let (_t, root) = long_file_repo();
    let text = std::fs::read_to_string(root.join("f.txt")).unwrap();
    std::fs::write(root.join("f.txt"), text.replace("line 2\n", "line two\n")).unwrap();
    let v = open(&root);
    let w = v.working_copy(Context::Default).unwrap().unwrap();
    assert_eq!(new_lines(&w.diff.files[0]), (1..=5).collect::<Vec<_>>());
    let w = v.working_copy(Context::Full).unwrap().unwrap();
    assert_eq!(new_lines(&w.diff.files[0]), (1..=40).collect::<Vec<_>>());
}

#[test]
fn branches_and_the_current_one() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let mut b = v.branches().unwrap();
    b.sort();
    assert_eq!(b, ["feat/x", "main"]);
    assert_eq!(v.current_branch().unwrap().as_deref(), Some("main"));
    git(&root, &["checkout", "-q", "--detach", "HEAD"]);
    assert_eq!(v.current_branch().unwrap(), None, "detached");
}

#[test]
fn a_branch_lists_what_trunk_lacks_and_trunk_its_whole_history() {
    let (_t, root) = git_branch_repo();
    git(&root, &["branch", "-q", "old", "main~1"]);
    let before = git_snapshot(&root);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
    let main = v.branch_revset("main", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &main), ["second", "first"]);
    // A trunk override; a merged branch shows its whole history.
    let over = v.branch_revset("feat/x", Some("main~1"), false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &over), ["f2", "f1", "second"]);
    let old = v.branch_revset("old", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &old), ["first"]);
    assert!(v.branch_revset("nope", None, false).is_err());
    assert!(v.branch_revset("feat/x", Some("nope"), false).is_err());
    let after = git_snapshot(&root);
    assert_same(&before.0, &after.0);
    assert_eq!(before.1, after.1);
}

#[test]
fn trunk_falls_back_to_master_and_to_the_whole_history() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    git(&root, &["branch", "-q", "-m", "main", "master"]);
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
    git(&root, &["branch", "-q", "-m", "master", "trunkless"]);
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &feat),
        ["f2", "f1", "second", "first"]
    );
}

#[test]
fn origin_head_is_trunk_and_its_own_branch_shows_whole_even_ahead() {
    let (_t, root) = git_branch_repo();
    // A fake remote-tracking trunk one commit behind main.
    git(&root, &["update-ref", "refs/remotes/origin/main", "main~1"]);
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let main = v.branch_revset("main", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &main), ["second", "first"]);
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1", "second"]);
}

/// The lookup reads names as revisions; only a whole branch name is one.
#[test]
fn only_a_whole_branch_name_is_a_branch() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let id = v.log(Some("main"), 1).unwrap()[0].commit[..12].to_string();
    let described = [format!("nope-g{id}"), format!("nope-1-g{id}")];
    let names = [
        // Not there, part of a name, or a pattern.
        "nope",
        "feat",
        "feat/x/y",
        "mai",
        "ma*",
        "ma?n",
        "m[a]in",
        "ma\\in",
        "",
        // Revision syntax.
        "main~1",
        "main^",
        "main^{commit}",
        "main:a.txt",
        "main@{0}",
        "main..feat/x",
        // Never a ref name; a newline would be a second name.
        "a b",
        "main ",
        "main\t",
        "nope\nrefs/heads/main",
        "main.",
        "main.lock",
        ".main",
        "/main",
        "main/",
        "feat//x",
    ];
    for name in names
        .into_iter()
        .chain(described.iter().map(String::as_str))
    {
        let e = v.branch_revset(name, None, false).unwrap_err();
        assert!(e.is::<vcs::NoSuchBranch>(), "{name:?}: {e:#}");
    }
}

/// `cat-file` answers for `<name>` with `refs/tags/<name>`.
#[test]
fn a_tag_named_like_a_branch_ref_is_not_a_branch() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    git(&root, &["update-ref", "refs/tags/refs/heads/ghost", "HEAD"]);
    let e = v.branch_revset("ghost", None, false).unwrap_err();
    assert!(e.is::<vcs::NoSuchBranch>(), "{e:#}");
    // Nor is it the trunk: with no `main`, the whole history.
    git(&root, &["branch", "-q", "-m", "main", "trunkless"]);
    git(
        &root,
        &["update-ref", "refs/tags/refs/heads/main", "feat/x~1"],
    );
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &feat),
        ["f2", "f1", "second", "first"]
    );
}

/// macOS opens the loose ref `main` for `MAIN`, and an NFC file name for
/// its NFD spelling. (Elsewhere these names are simply missing.)
#[test]
fn a_differently_spelled_loose_ref_is_not_the_branch() {
    let (_t, root) = git_branch_repo();
    git(&root, &["update-ref", "refs/heads/\u{e9}", "feat/x"]);
    let linked = root.join("linked");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    for dir in [&root, &linked] {
        let v = vcs::open(dir, vcs::OpenOptions::default()).unwrap();
        for name in ["MAIN", "Main", "feat/X", "FEAT/x", "e\u{301}"] {
            let e = v.branch_revset(name, None, false).unwrap_err();
            assert!(e.is::<vcs::NoSuchBranch>(), "{name:?}: {e:#}");
        }
        assert!(v.branch_revset("feat/x", None, false).is_ok());
    }
    // A loose `Main` is not the trunk `main`.
    // In two steps: macOS refuses a case-only rename.
    git(&root, &["branch", "-q", "-m", "main", "other"]);
    git(&root, &["branch", "-q", "-m", "other", "Main"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(
        summaries_of(v.as_ref(), &feat),
        ["f2", "f1", "second", "first"]
    );
    assert!(v.branch_revset("Main", None, false).is_ok());
    assert!(v.branch_revset("main", None, false).is_err());
}

/// On macOS git reads and writes a packed `main` through the loose file
/// of `Main`, and a packed `feat/x` through `Feat/x` once `Feat/` exists:
/// each is still a branch, listed as git reads it. (Elsewhere the two are
/// simply distinct.)
#[test]
fn a_packed_branch_behind_a_loose_case_twin_is_still_the_branch() {
    let (_t, root) = git_branch_repo();
    git(&root, &["checkout", "-q", "--detach"]);
    git(&root, &["pack-refs", "--all", "--prune"]);
    git(&root, &["update-ref", "refs/heads/Main", "feat/x~1"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let listed = |name: &str| {
        let revset = v.branch_revset(name, None, false).unwrap();
        summaries_of(v.as_ref(), &revset)
    };
    let read = |revs: &str| -> Vec<String> {
        let out = git(&root, &["log", "--format=%s", revs, "--"]);
        out.lines().map(str::to_string).collect()
    };
    assert_eq!(listed("main"), read("main"));
    // On a case-insensitive fs `Main` aliases trunk `main` (same commit, so
    // whole history); on a case-sensitive fs `Main` is a distinct branch ahead
    // of trunk `main`.
    let main_alias = git(&root, &["rev-parse", "refs/heads/main"])
        == git(&root, &["rev-parse", "refs/heads/Main"]);
    assert_eq!(
        listed("Main"),
        if main_alias {
            read("Main")
        } else {
            read("main..Main")
        }
    );
    // `main` is the trunk: not the whole history.
    assert_eq!(listed("feat/x"), read("main..feat/x"));
    assert!(v.branch_revset("MAIN", None, false).is_err());
    // New commits land in the other spelling's file, and are listed.
    git(&root, &["checkout", "-q", "main"]);
    std::fs::write(root.join("a.txt"), "3\n").unwrap();
    commit(&root, "third");
    assert_eq!(listed("main")[0], "third");
    git(&root, &["branch", "-q", "Feat/y"]);
    git(&root, &["checkout", "-q", "feat/x"]);
    std::fs::write(root.join("f.txt"), "3\n").unwrap();
    commit(&root, "f3");
    assert_eq!(listed("feat/x")[0], "f3");
}

/// A symlink ref's name is checked too. (Elsewhere than macOS the other
/// spellings are simply missing.)
#[cfg(unix)]
#[test]
fn a_differently_spelled_symlink_ref_is_not_the_branch() {
    let (_t, root) = git_branch_repo();
    for name in ["Alias", "dir/Alias"] {
        git(
            &root,
            &[
                "-c",
                "core.preferSymlinkRefs=true",
                "symbolic-ref",
                &format!("refs/heads/{name}"),
                "refs/heads/feat/x",
            ],
        );
        let file = root.join(".git/refs/heads").join(name);
        assert!(file.symlink_metadata().unwrap().is_symlink(), "{name}");
    }
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    for name in ["Alias", "dir/Alias"] {
        let revset = v.branch_revset(name, None, false).unwrap();
        assert_eq!(summaries_of(v.as_ref(), &revset), ["f2", "f1"], "{name:?}");
    }
    for name in ["ALIAS", "alias", "dir/ALIAS", "DIR/Alias"] {
        let e = v.branch_revset(name, None, false).unwrap_err();
        assert!(e.is::<vcs::NoSuchBranch>(), "{name:?}: {e:#}");
    }
}

#[test]
fn unusual_branch_names_are_still_branches() {
    let (_t, root) = git_branch_repo();
    let id = git(&root, &["rev-parse", "main~1"]);
    let described = format!("v-1-g{}", &id[..12]);
    let names = [
        "--foo",
        "@",
        "a@b",
        "{a}",
        "a]",
        "a.b",
        "lock.x",
        "\u{e9}t\u{e9}",
        "a\u{a0}b",
        &described,
    ];
    for name in names {
        git(
            &root,
            &["update-ref", &format!("refs/heads/{name}"), "feat/x"],
        );
    }
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    for name in names {
        let revset = v.branch_revset(name, None, false).unwrap();
        assert_eq!(summaries_of(v.as_ref(), &revset), ["f2", "f1"], "{name:?}");
    }
    // Longer than a pipe's buffer: an answer, not a hang.
    let long = "a".repeat(1 << 20);
    let e = v.branch_revset(&long, None, false).unwrap_err();
    assert!(e.is::<vcs::NoSuchBranch>());
}

#[test]
fn an_unusable_origin_head_leaves_main_the_trunk() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    // Dangling.
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/gone",
        ],
    );
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
    // Not symbolic: its commit is not a trunk.
    git(
        &root,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    git(&root, &["update-ref", "refs/remotes/origin/HEAD", "main~1"]);
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1"]);
}

#[test]
fn packed_refs_and_a_detached_head_list_the_same() {
    let (_t, root) = git_branch_repo();
    git(&root, &["update-ref", "refs/remotes/origin/main", "main~1"]);
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(&root, &["pack-refs", "--all", "--prune"]);
    git(&root, &["checkout", "-q", "--detach", "HEAD"]);
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    let feat = v.branch_revset("feat/x", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &feat), ["f2", "f1", "second"]);
    let main = v.branch_revset("main", None, false).unwrap();
    assert_eq!(summaries_of(v.as_ref(), &main), ["second", "first"]);
    assert!(v.branch_revset("feat", None, false).is_err());
}

#[test]
fn option_like_branch_names_stay_names() {
    let (_t, root) = git_branch_repo();
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    assert!(v.branch_revset("--all", None, false).is_err());
    assert!(v.branch_revset("-n1", None, false).is_err());
}

#[test]
fn unborn_repo_has_no_branch_and_an_empty_default_log() {
    let (_t, root) = unborn("sha1");
    let v = vcs::open(&root, vcs::OpenOptions::default()).unwrap();
    assert_eq!(v.current_branch().unwrap(), None);
    assert!(v.log(None, 10).unwrap().is_empty());
    assert!(
        v.log(Some("HEAD"), 10).is_err(),
        "a named revision must exist"
    );
    assert!(v.branch_revset("main", None, false).is_err());
}
