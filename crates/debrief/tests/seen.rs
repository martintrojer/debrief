mod common;

use std::path::{Path, PathBuf};

use common::{JjEnv, commit, git, have_jj};
use debrief::seen::{Seen, Status};
use debrief::vcs::{self, CommitInfo};

fn git_repo(n: usize) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q"]);
    for i in 0..n {
        add_commit(&root, i);
    }
    let root = root.canonicalize().unwrap();
    (tmp, root)
}

fn add_commit(root: &Path, i: usize) {
    std::fs::write(root.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
    commit(root, &format!("c{i}"));
}

fn log(root: &Path) -> Vec<CommitInfo> {
    vcs::open(root, vcs::OpenOptions::default())
        .unwrap()
        .log(None, 200)
        .unwrap()
}

#[test]
fn first_open_is_fresh_and_mark_all_writes_the_file() {
    let (tmp, root) = git_repo(2);
    let cache = tmp.path().join("cache");
    let mut s = Seen::open(&cache, &root).unwrap();
    assert!(s.is_fresh());
    assert!(!s.path().exists(), "nothing written before a mark");
    assert!(s.path().starts_with(cache.join("seen")));
    let name = s.path().file_name().unwrap().to_str().unwrap();
    assert_eq!(name.len(), 16 + ".json".len());
    let commits = log(&root);
    s.mark_all(&commits).unwrap();
    assert!(!s.is_fresh());
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(s.path()).unwrap()).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["root"], root.to_str().unwrap());
    assert_eq!(json["commits"].as_array().unwrap().len(), 2);

    let s = Seen::open(&cache, &root).unwrap();
    assert!(!s.is_fresh());
    assert!(commits.iter().all(|c| s.status(c) == Status::Seen));
}

#[test]
fn new_commit_is_new_and_mark_persists() {
    let (tmp, root) = git_repo(1);
    let cache = tmp.path().join("cache");
    Seen::open(&cache, &root)
        .unwrap()
        .mark_all(&log(&root))
        .unwrap();
    add_commit(&root, 1);
    let commits = log(&root);
    let mut s = Seen::open(&cache, &root).unwrap();
    assert_eq!(s.status(&commits[0]), Status::New);
    assert_eq!(s.status(&commits[1]), Status::Seen);
    s.mark(&commits[0]).unwrap();
    let s = Seen::open(&cache, &root).unwrap();
    assert_eq!(s.status(&commits[0]), Status::Seen);
}

#[test]
fn separate_roots_get_separate_files() {
    let (tmp, a) = git_repo(1);
    let (_t2, b) = git_repo(1);
    let cache = tmp.path().join("cache");
    let sa = Seen::open(&cache, &a).unwrap();
    let sb = Seen::open(&cache, &b).unwrap();
    assert_ne!(sa.path(), sb.path());
}

#[test]
fn corrupt_file_is_an_error() {
    let (tmp, root) = git_repo(1);
    let cache = tmp.path().join("cache");
    let s = Seen::open(&cache, &root).unwrap();
    std::fs::create_dir_all(s.path().parent().unwrap()).unwrap();
    std::fs::write(s.path(), "not json").unwrap();
    assert!(Seen::open(&cache, &root).is_err());
}

#[test]
fn jj_rewrite_is_updated() {
    if !have_jj() {
        return;
    }
    let e = JjEnv::new(false);
    e.write("a.txt", "a\n");
    e.jj(&["--quiet", "commit", "-m", "one"]);
    let cache = e.root.parent().unwrap().join("cache");
    let v = vcs::open(&e.root, vcs::OpenOptions::default()).unwrap();
    let before = v.log(Some("@-"), 10).unwrap();
    let mut s = Seen::open(&cache, &e.root).unwrap();
    s.mark_all(&before).unwrap();
    e.jj(&["--quiet", "describe", "-r", "@-", "-m", "one, reworded"]);
    let after = v.log(Some("@-"), 10).unwrap();
    assert_eq!(after[0].change, before[0].change);
    assert_ne!(after[0].commit, before[0].commit);
    let s = Seen::open(&cache, &e.root).unwrap();
    assert_eq!(s.status(&after[0]), Status::Updated);
    assert_eq!(s.status(&before[0]), Status::Seen);
    // A brand-new change is New.
    e.write("b.txt", "b\n");
    e.jj(&["--quiet", "commit", "-m", "two"]);
    let two = v.log(Some("@-"), 10).unwrap();
    assert_eq!(s.status(&two[0]), Status::New);
}

fn info(commit: &str, change: Option<&str>) -> CommitInfo {
    CommitInfo {
        commit: commit.into(),
        change: change.map(str::to_string),
        author: String::new(),
        time: 0,
        summary: String::new(),
        parents: Vec::new(),
    }
}

#[test]
fn a_mark_writes_only_when_it_adds_a_commit_or_a_change() {
    let tmp = tempfile::tempdir().unwrap();
    let (cache, root) = (tmp.path().join("cache"), tmp.path());
    let mut s = Seen::open(&cache, root).unwrap();
    // The first write happens even for nothing: the file ends the first run.
    s.mark_all(&[]).unwrap();
    assert!(s.path().exists());
    assert!(!s.is_fresh());
    let a = info("a", Some("ca"));
    s.mark(&a).unwrap();

    // Loaded from the file: marking what it holds leaves it alone.
    let mut s = Seen::open(&cache, root).unwrap();
    let path = s.path().to_path_buf();
    let wrote = |s: &mut Seen, commits: &[CommitInfo]| {
        std::fs::write(&path, "untouched").unwrap();
        s.mark_all(commits).unwrap();
        std::fs::read(&path).unwrap() != b"untouched"
    };
    assert!(!wrote(&mut s, std::slice::from_ref(&a)));
    assert!(!wrote(&mut s, &[]));
    assert!(wrote(&mut s, &[info("a", Some("cb"))]), "a new change");
    assert!(wrote(&mut s, &[a.clone(), info("b", Some("ca"))]));
    assert!(!wrote(&mut s, &[info("b", Some("cb"))]), "both held");

    // The watermark: unmarking is a change, repeating it is not.
    std::fs::write(&path, "untouched").unwrap();
    s.set_watermark(&[], std::slice::from_ref(&a)).unwrap();
    assert_ne!(std::fs::read(&path).unwrap(), b"untouched");
    assert_eq!(Seen::open(&cache, root).unwrap().status(&a), Status::New);
    std::fs::write(&path, "untouched").unwrap();
    s.set_watermark(&[], std::slice::from_ref(&a)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"untouched");
}

#[test]
fn a_mark_whose_write_failed_is_written_by_the_next_one() {
    let tmp = tempfile::tempdir().unwrap();
    let (cache, root) = (tmp.path().join("cache"), tmp.path());
    let mut s = Seen::open(&cache, root).unwrap();
    s.mark(&info("a", None)).unwrap();
    // A directory in the temporary file's place fails the write.
    let block = PathBuf::from(format!("{}.tmp", s.path().display()));
    std::fs::create_dir(&block).unwrap();
    let b = info("b", None);
    assert!(s.mark(&b).is_err());
    assert!(s.mark(&b).is_err(), "not on disk yet: tried again");
    std::fs::remove_dir(&block).unwrap();
    s.mark(&b).unwrap();
    assert_eq!(Seen::open(&cache, root).unwrap().status(&b), Status::Seen);
}

#[test]
fn a_watermark_that_changes_nothing_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (cache, root) = (tmp.path().join("cache"), tmp.path());
    // A jj rewrite: `new` is unseen and shares `old`'s change.
    let (old, new) = (info("old", Some("c")), info("new", Some("c")));
    let mut s = Seen::open(&cache, root).unwrap();
    s.mark(&old).unwrap();
    let path = s.path().to_path_buf();
    let mut wrote = |seen: &[&CommitInfo], unseen: &[&CommitInfo]| {
        let own = |c: &[&CommitInfo]| c.iter().map(|c| (*c).clone()).collect::<Vec<_>>();
        std::fs::write(&path, "untouched").unwrap();
        s.set_watermark(&own(seen), &own(unseen)).unwrap();
        let wrote = std::fs::read(&path).unwrap() != b"untouched";
        (wrote, s.status(&old), s.status(&new))
    };
    use Status::{New, Seen as Marked, Updated};
    assert_eq!(wrote(&[&old], &[&new]), (false, Marked, Updated));
    assert_eq!(wrote(&[&old], &[&old, &new]), (false, Marked, Updated));
    // The commit moves, the change they share stays.
    assert_eq!(wrote(&[&new], &[&old]), (true, Updated, Marked));
    assert_eq!(wrote(&[], &[&old]), (true, New, Marked));
}
