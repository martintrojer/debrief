//! Live reload: a `notify` watcher on the files that
//! change when the repository does, debounced into one callback.
//!
//! git: `HEAD`, `packed-refs` and `refs/` as `git rev-parse --git-path`
//! names them (a linked worktree keeps `HEAD` apart from the shared refs).
//! jj: `op_heads/heads` in the repo dir, following `.jj/repo` when it is a
//! file (a secondary workspace). Parent dirs are watched, since tools
//! replace files by rename.
//!
//! git's working tree: [`tree_watcher`] watches the root
//! recursively, plus the dirs of `info/exclude` and `core.excludesFile`
//! when they lie outside it. Events in the git dir never count. An
//! untracked path counts unless git ignores it (nested `.gitignore`s,
//! `info/exclude`, `core.excludesFile`, via the `ignore` crate); a tracked
//! path always counts. Paths are judged as named, never through a final
//! symlink. A change to an active ignore file rebuilds the rules and
//! counts. A change to the index marks the tracked set stale.
//!
//! The rules start from the `.gitignore`s in the index, so no directory is
//! listed. Untracked ones are picked up from the dirs above each event's
//! path, before that path is judged.

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{RecursiveMode, Watcher as _};

use crate::vcs::{Kind, Vcs};

use super::AppEvent;

/// Quiet period before a burst of events becomes one reload.
pub const DEBOUNCE: Duration = Duration::from_millis(300);

/// What to watch: directories to register, and the paths whose changes
/// count (an event path equal to or under one of them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTargets {
    pub dirs: Vec<(PathBuf, RecursiveMode)>,
    pub relevant: Vec<PathBuf>,
}

impl WatchTargets {
    /// Whether a change to `path` should reload.
    pub fn is_relevant(&self, path: &Path) -> bool {
        self.relevant.iter().any(|r| path.starts_with(r))
    }
}

/// Canonical form of `p`, canonicalising the parent when `p` itself is
/// missing (a ref file between delete and rename).
fn canon(p: &Path) -> PathBuf {
    if let Ok(c) = p.canonicalize() {
        return c;
    }
    match (p.parent(), p.file_name()) {
        (Some(dir), Some(name)) => dir
            .canonicalize()
            .unwrap_or_else(|_| dir.to_path_buf())
            .join(name),
        _ => p.to_path_buf(),
    }
}

/// `p` with its parent dir canonicalised but its last component kept as
/// named, so a symlink stays the link and not its target.
fn canon_parent(p: &Path) -> PathBuf {
    match (p.parent(), p.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => dir
            .canonicalize()
            .unwrap_or_else(|_| dir.to_path_buf())
            .join(name),
        _ => p.to_path_buf(),
    }
}

/// The watch targets for `vcs`.
pub fn watch_targets(vcs: &dyn Vcs) -> Result<WatchTargets> {
    targets_for(vcs.kind(), vcs.root())
}

fn targets_for(kind: Kind, root: &Path) -> Result<WatchTargets> {
    match kind {
        Kind::Git => git_targets(root),
        Kind::Jj => jj_targets(root),
    }
}

/// The repo watcher and, for git, the working-tree watcher, plus any
/// setup error. If the repo watcher started and the tree watcher failed,
/// `repo` is still kept (matching synchronous [`App::start_watcher`]).
pub struct Watchers {
    pub repo: Option<RepoWatcher>,
    pub tree: Option<RepoWatcher>,
    pub error: Option<String>,
}

/// Build both watchers from `kind` and `root` alone, so it can run on a
/// worker thread. Sends [`AppEvent::Reload`] / [`AppEvent::WorkingChanged`].
pub fn start_all(kind: Kind, root: &Path, tx: Sender<AppEvent>) -> Watchers {
    let targets = match targets_for(kind, root) {
        Ok(t) => t,
        Err(e) => {
            return Watchers {
                repo: None,
                tree: None,
                error: Some(format!("{e:#}")),
            };
        }
    };
    let refs = tx.clone();
    let repo = match RepoWatcher::start(targets, move || {
        let _ = refs.send(AppEvent::Reload);
    }) {
        Ok(w) => w,
        Err(e) => {
            return Watchers {
                repo: None,
                tree: None,
                error: Some(format!("{e:#}")),
            };
        }
    };
    if kind == Kind::Git {
        match tree_watcher(root, move || {
            let _ = tx.send(AppEvent::WorkingChanged);
        }) {
            Ok(tree) => Watchers {
                repo: Some(repo),
                tree: Some(tree),
                error: None,
            },
            Err(e) => Watchers {
                repo: Some(repo),
                tree: None,
                error: Some(format!("{e:#}")),
            },
        }
    } else {
        Watchers {
            repo: Some(repo),
            tree: None,
            error: None,
        }
    }
}

/// Watchers built on a worker, handed to the app once. Clonable (as
/// [`AppEvent`] is); the first [`WatchersReady::take`] gets them, and if
/// the event is never delivered they drop with the last clone.
#[derive(Clone)]
pub struct WatchersReady(Arc<Mutex<Option<Watchers>>>);

impl std::fmt::Debug for WatchersReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WatchersReady")
    }
}

impl WatchersReady {
    pub fn new(watchers: Watchers) -> Self {
        Self(Arc::new(Mutex::new(Some(watchers))))
    }

    pub fn take(&self) -> Option<Watchers> {
        self.0.lock().ok()?.take()
    }
}

/// `git rev-parse --git-path <name>` as an absolute path. One path per call:
/// output lines cannot be split when the path itself may contain newlines,
/// so strip exactly the one trailing newline git appends.
fn git_path(root: &Path, name: &str) -> Result<PathBuf> {
    let out = Command::new(crate::vcs::git_program())
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--path-format=absolute", "--git-path", name])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "git rev-parse --git-path {name} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8(out.stdout).context("git path is not UTF-8")?;
    let Some(path) = text.strip_suffix('\n') else {
        bail!("unexpected git rev-parse output: {text:?}");
    };
    Ok(canon(Path::new(path)))
}

fn git_targets(root: &Path) -> Result<WatchTargets> {
    let head = &git_path(root, "HEAD")?;
    let refs = &git_path(root, "refs")?;
    let packed = &git_path(root, "packed-refs")?;
    let mut dirs: Vec<(PathBuf, RecursiveMode)> = Vec::new();
    for d in [head.parent(), packed.parent()].into_iter().flatten() {
        if !dirs.iter().any(|(x, _)| x == d) {
            dirs.push((d.to_path_buf(), RecursiveMode::NonRecursive));
        }
    }
    dirs.push((refs.clone(), RecursiveMode::Recursive));
    Ok(WatchTargets {
        dirs,
        relevant: vec![head.clone(), refs.clone(), packed.clone()],
    })
}

fn jj_targets(root: &Path) -> Result<WatchTargets> {
    let mut repo = root.join(".jj/repo");
    if repo.is_file() {
        let target = std::fs::read_to_string(&repo)
            .with_context(|| format!("cannot read {}", repo.display()))?;
        repo = root.join(".jj").join(target.trim_end_matches('\n'));
    }
    let heads = repo.join("op_heads/heads");
    let heads = heads
        .canonicalize()
        .with_context(|| format!("cannot open {}", heads.display()))?;
    Ok(WatchTargets {
        dirs: vec![(heads.clone(), RecursiveMode::NonRecursive)],
        relevant: vec![heads],
    })
}

/// A running watcher; dropping it stops the events.
pub struct RepoWatcher {
    _inner: notify::RecommendedWatcher,
}

impl RepoWatcher {
    /// Watch `targets`; `emit` runs once per debounced burst of relevant
    /// changes, on a background thread.
    pub fn start(targets: WatchTargets, emit: impl Fn() + Send + 'static) -> Result<RepoWatcher> {
        let filter = targets.clone();
        Self::with_filter(&targets.dirs, move |p| filter.is_relevant(p), emit)
    }

    /// Watch `dirs`; `emit` runs once per debounced burst of events with
    /// a path `relevant` accepts (or with no path).
    pub fn with_filter(
        dirs: &[(PathBuf, RecursiveMode)],
        mut relevant: impl FnMut(&Path) -> bool + Send + 'static,
        emit: impl Fn() + Send + 'static,
    ) -> Result<RepoWatcher> {
        let (tx, rx) = mpsc::channel::<()>();
        let mut inner = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if matches!(ev.kind, notify::EventKind::Access(_)) {
                return;
            }
            // Every path goes through the filter: it also notes rule changes.
            let hits = ev.paths.iter().filter(|p| relevant(p)).count();
            if ev.paths.is_empty() || hits > 0 {
                let _ = tx.send(());
            }
        })?;
        for (dir, mode) in dirs {
            inner
                .watch(dir, *mode)
                .with_context(|| format!("cannot watch {}", dir.display()))?;
        }
        std::thread::spawn(move || debounce(rx, emit));
        Ok(RepoWatcher { _inner: inner })
    }
}

fn debounce(rx: mpsc::Receiver<()>, emit: impl Fn()) {
    while rx.recv().is_ok() {
        loop {
            match rx.recv_timeout(DEBOUNCE) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        emit();
    }
}

/// Watch git's working tree at `root`; `emit` runs once per debounced
/// burst of relevant changes (see [`TreeFilter`]).
pub fn tree_watcher(root: &Path, emit: impl Fn() + Send + 'static) -> Result<RepoWatcher> {
    let mut filter = TreeFilter::new(root)?;
    let mut dirs = vec![(filter.root.clone(), RecursiveMode::Recursive)];
    // Ignore files outside the root: watch their dirs (editors replace
    // files by rename). A dir that doesn't exist yet is skipped.
    for g in &filter.global_watch {
        let Some(d) = g.parent() else { continue };
        if d.starts_with(&filter.root) || !d.is_dir() || dirs.iter().any(|(x, _)| x == d) {
            continue;
        }
        dirs.push((d.to_path_buf(), RecursiveMode::NonRecursive));
    }
    RepoWatcher::with_filter(&dirs, move |p| filter.is_relevant(p), emit)
}

/// Which working-tree paths refresh git's working copy.
pub struct TreeFilter {
    root: PathBuf,
    git_dir: PathBuf,
    index: PathBuf,
    /// `core.excludesFile` and `info/exclude` as named, parsed once each.
    global: Vec<PathBuf>,
    /// `global` plus their symlink targets, watched for edits.
    global_watch: Vec<PathBuf>,
    rules: Rules,
    /// Tracked files and every directory holding one (absolute); `None`
    /// until `git ls-files` first succeeds.
    tracked: Option<HashSet<PathBuf>>,
    tracked_stale: bool,
}

/// Ignore rules: one matcher per directory containing a .gitignore,
/// plus the repo-wide rules.
struct Rules {
    nested: HashMap<PathBuf, Gitignore>,
    global: Gitignore,
}

impl TreeFilter {
    pub fn new(root: &Path) -> Result<TreeFilter> {
        let root = canon(root);
        let git_dir = PathBuf::from(
            git_line(&root, &["rev-parse", "--absolute-git-dir"])?
                .context("git rev-parse --absolute-git-dir printed nothing")?,
        );
        let git_dir = canon(&git_dir);
        let index = git_path(&root, "index")?;
        let mut sources = Vec::new();
        match git_line(&root, &["config", "--path", "core.excludesFile"]) {
            // git reads a relative path from the top of the work tree.
            Ok(Some(p)) => sources.push(root.join(p)),
            _ => {
                if let Some(p) = default_excludes() {
                    sources.push(p);
                }
            }
        }
        // Later patterns win. Git gives info/exclude priority over core.excludesFile.
        sources.push(git_path(&root, "info/exclude")?);
        let mut global = Vec::new();
        let mut global_watch = Vec::new();
        for s in sources {
            let named = canon_parent(&s);
            let target = canon(&s);
            global.push(named.clone());
            global_watch.push(named.clone());
            if target != named {
                global_watch.push(target);
            }
        }
        let mut f = TreeFilter {
            rules: Rules::new(&root, &global),
            tracked: None,
            tracked_stale: true,
            root,
            git_dir,
            index,
            global,
            global_watch,
        };
        f.refresh_tracked();
        f.load_nested();
        Ok(f)
    }

    /// Reread every ignore file. A stale tracked set will do: a `.gitignore`
    /// it lacks is loaded when an event below its dir is judged.
    fn rebuild_rules(&mut self) {
        self.rules = Rules::new(&self.root, &self.global);
        self.load_nested();
    }

    /// Load the root's `.gitignore`, which applies to every path, and the
    /// tracked ones. If git never listed the index, search the working tree.
    fn load_nested(&mut self) {
        let Some(tracked) = &self.tracked else {
            self.rules.load_tree(&self.root, &self.git_dir);
            return;
        };
        self.rules.load_dir(&self.root, &self.root);
        for p in tracked {
            if p.file_name().is_some_and(|n| n == ".gitignore") {
                self.rules.load_above(&self.root, p);
            }
        }
    }

    fn refresh_tracked(&mut self) {
        // `ls-files` reads the index and never writes it.
        let out = Command::new(crate::vcs::git_program())
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(&self.root)
            .args(["ls-files", "-z", "--cached"])
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(o) = out
            && o.status.success()
        {
            let mut tracked = HashSet::new();
            for p in o.stdout.split(|b| *b == 0).filter_map(index_path) {
                let abs = self.root.join(p);
                for a in abs.ancestors() {
                    if a == self.root || !tracked.insert(a.to_path_buf()) {
                        break;
                    }
                }
            }
            self.tracked = Some(tracked);
            self.tracked_stale = false;
        }
    }

    fn is_tracked(&mut self, path: &Path) -> bool {
        if self.tracked_stale {
            self.refresh_tracked();
        }
        self.tracked.as_ref().is_some_and(|t| t.contains(path))
    }

    /// Whether a change to `path` should refresh the working copy. The
    /// path is judged as named: a final symlink is not followed.
    pub fn is_relevant(&mut self, path: &Path) -> bool {
        // notify names paths under the (canonical) dirs it watches; only
        // a path outside them gets its parent resolved.
        let path = &if path.starts_with(&self.root) || path.starts_with(&self.git_dir) {
            path.to_path_buf()
        } else {
            canon_parent(path)
        };
        if self.global_watch.contains(path) {
            // New rules may hide or reveal untracked files: refresh too.
            self.rebuild_rules();
            return true;
        }
        if path.starts_with(&self.git_dir) {
            if path == &self.index {
                self.tracked_stale = true;
            }
            return false;
        }
        if !path.starts_with(&self.root) {
            return false;
        }
        // The rules may lack an untracked `.gitignore`. An event for one can
        // also be lost: inotify watches a new dir only once it sees the dir
        // appear, so a file written straight after `mkdir` goes unseen.
        self.rules.load_above(&self.root, path);
        if path.file_name().is_some_and(|n| n == ".gitignore")
            && path
                .parent()
                .is_some_and(|dir| !self.rules.ignored(&self.root, dir, true))
        {
            self.rebuild_rules();
            return true;
        }
        // git sees a symlink as a file, wherever it points.
        let is_dir = path.symlink_metadata().is_ok_and(|m| m.is_dir());
        if !self.rules.ignored(&self.root, path, is_dir) {
            return true;
        }
        self.is_tracked(path)
    }
}

impl Rules {
    /// The repo-wide rules alone; the `load_*` methods add the nested ones.
    fn new(root: &Path, global: &[PathBuf]) -> Rules {
        let mut b = GitignoreBuilder::new(root);
        for g in global {
            if g.is_file() {
                let _ = b.add(g);
            }
        }
        Rules {
            nested: HashMap::new(),
            global: b.build().unwrap_or_else(|_| Gitignore::empty()),
        }
    }

    /// Bring the `.gitignore`s of the dirs from `root` down to `path`'s
    /// parent up to date: load those that appeared, drop those that went
    /// away. One already loaded is not reread.
    fn load_above(&mut self, root: &Path, path: &Path) {
        let dirs: Vec<_> = path
            .ancestors()
            .skip(1)
            .take_while(|d| d.starts_with(root))
            .collect();
        let mut active = true;
        for dir in dirs.into_iter().rev() {
            active = active && self.load_dir(root, dir);
            if !active {
                self.nested.remove(dir);
            }
        }
    }

    /// Load every active `.gitignore` under `root` by listing each dir.
    fn load_tree(&mut self, root: &Path, git_dir: &Path) {
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            if dir == git_dir || !self.load_dir(root, &dir) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            dirs.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }

    /// Bring `dir`'s own `.gitignore` up to date, given that git reads its
    /// parent's. False if git reads none in `dir` or below: it is excluded,
    /// a git dir, a symlink or gone.
    fn load_dir(&mut self, root: &Path, dir: &Path) -> bool {
        if dir.file_name().is_some_and(|n| n == ".git")
            || !dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            || self.ignored_entry(root, dir, true)
        {
            return false;
        }
        match gitignore_in(dir) {
            None => {
                self.nested.remove(dir);
            }
            Some(file) if !self.nested.contains_key(dir) => {
                self.nested
                    .insert(dir.to_path_buf(), Gitignore::new(file).0);
            }
            Some(_) => {}
        }
        true
    }

    /// Git stops at the first excluded directory on the way to the path.
    fn ignored(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        let entries: Vec<_> = path
            .ancestors()
            .take_while(|p| p.starts_with(root))
            .collect();
        entries
            .into_iter()
            .rev()
            .any(|entry| self.ignored_entry(root, entry, entry != path || is_dir))
    }

    /// Match this entry using the closest enclosing .gitignore with an
    /// opinion, then the repo-wide rules.
    fn ignored_entry(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        if path == root {
            return false;
        }
        for dir in path.ancestors().skip(1).take_while(|d| d.starts_with(root)) {
            if let Some(gi) = self.nested.get(dir) {
                match gi.matched(path, is_dir) {
                    Match::Ignore(_) => return true,
                    Match::Whitelist(_) => return false,
                    Match::None => {}
                }
            }
        }
        self.global.matched(path, is_dir).is_ignore()
    }
}

fn gitignore_in(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(".gitignore");
    // Git only reads regular .gitignore files and does not follow symlinks.
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file())
        .then_some(path)
}

/// A path as `git ls-files -z` prints it: raw bytes, never decoded lossily,
/// which could name another file. `None` if empty or not representable.
fn index_path(bytes: &[u8]) -> Option<&Path> {
    if bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    return Some(Path::new(OsStr::from_bytes(bytes)));
    #[cfg(not(unix))]
    return std::str::from_utf8(bytes).ok().map(Path::new);
}

/// git's default `core.excludesFile`: `$XDG_CONFIG_HOME/git/ignore`, else
/// `~/.config/git/ignore`.
fn default_excludes() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("git/ignore"))
}

/// One line of git output (`None` when empty; `Err` when git fails).
fn git_line(root: &Path, args: &[&str]) -> Result<Option<String>> {
    let out = Command::new(crate::vcs::git_program())
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!("git {} failed", args.join(" "));
    }
    let text = String::from_utf8(out.stdout).context("git output is not UTF-8")?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    Ok((!line.is_empty()).then(|| line.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new(crate::vcs::git_program())
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn write(root: &Path, path: &str, text: &str) {
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A git repo at `<tmp>/repo` with `files`, all of them staged.
    fn repo(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        // Not the host's own excludes.
        git(&root, &["config", "core.excludesFile", "/dev/null"]);
        for (p, text) in files {
            write(&root, p, text);
        }
        git(&root, &["add", "-f", "."]);
        (tmp, root)
    }

    /// The dirs whose `.gitignore` is loaded, relative to the root.
    fn loaded(f: &TreeFilter) -> Vec<String> {
        let rel = |d: &PathBuf| d.strip_prefix(&f.root).unwrap().display().to_string();
        let mut v: Vec<_> = f.rules.nested.keys().map(rel).collect();
        v.sort();
        v
    }

    #[test]
    fn tracked_gitignores_come_from_the_index() {
        let odd = "sp ace/q\"uo\nte/é*[x]";
        let (_tmp, root) = repo(&[
            (".gitignore", "*.log\nbuild/\n"),
            ("sub/.gitignore", "*.gen\n!keep.log\n"),
            (&format!("{odd}/.gitignore"), "*.odd\n"),
            // Tracked, but git reads no rules inside an ignored dir.
            ("build/.gitignore", "!*\n"),
            // Tracked, but gone from the working tree.
            ("gone/.gitignore", "*\n"),
        ]);
        std::fs::remove_file(root.join("gone/.gitignore")).unwrap();
        let mut f = TreeFilter::new(&root).unwrap();
        assert_eq!(loaded(&f), ["", odd, "sub"]);
        for (path, relevant) in [
            ("a.log", false),
            ("a.gen", true),
            ("sub/a.gen", false),
            ("sub/a.log", false),
            ("sub/deep/a.gen", false),
            ("sub/keep.log", true),
            ("keep.log", false),
            ("build/a", false),
            ("gone/a", true),
            (&format!("{odd}/a.odd"), false),
            (&format!("{odd}/a"), true),
        ] {
            assert_eq!(f.is_relevant(&root.join(path)), relevant, "{path:?}");
        }
        assert_eq!(loaded(&f), ["", odd, "sub"]);
    }

    #[test]
    fn untracked_gitignores_apply_without_an_event() {
        let (_tmp, root) = repo(&[(".gitignore", "*.log\nbuild/\n"), ("sub/a", "a\n")]);
        write(&root, "sub/.gitignore", "*.gen\n!keep.log\n");
        write(&root, "sub/deep/.gitignore", "!b.gen\n");
        write(&root, "build/x/.gitignore", "!*\n");
        let mut f = TreeFilter::new(&root).unwrap();
        assert!(!f.is_relevant(&root.join("sub/a.gen")));
        assert!(f.is_relevant(&root.join("sub/keep.log")));
        assert!(f.is_relevant(&root.join("sub/deep/b.gen")));
        assert!(!f.is_relevant(&root.join("build/x/y")));
        assert_eq!(loaded(&f), ["", "sub", "sub/deep"]);

        // An edit seen as an event is reread, still untracked.
        write(&root, "sub/.gitignore", "*.other\n");
        assert!(f.is_relevant(&root.join("sub/.gitignore")));
        assert!(f.is_relevant(&root.join("sub/a.gen")));
        assert!(!f.is_relevant(&root.join("sub/a.other")));

        // One that went away, or whose dir became ignored, without an event.
        std::fs::remove_file(root.join("sub/deep/.gitignore")).unwrap();
        assert!(!f.is_relevant(&root.join("sub/deep/b.other")));
        assert_eq!(loaded(&f), ["", "sub"]);
        write(&root, "sub/deep/.gitignore", "!b.other\n");
        assert!(f.is_relevant(&root.join("sub/deep/b.other")));
        write(&root, "sub/.gitignore", "deep/\n");
        assert!(f.is_relevant(&root.join("sub/.gitignore")));
        assert!(!f.is_relevant(&root.join("sub/deep/b.other")));
        assert_eq!(loaded(&f), ["", "sub"]);
    }

    /// Tools write `*` into a generated dir (`.venv`, hook dirs): the file
    /// ignores itself and still counts.
    #[test]
    fn a_gitignore_that_ignores_itself_applies() {
        let (_tmp, root) = repo(&[("a", "a\n")]);
        write(&root, "gen/.gitignore", "*\n");
        let mut f = TreeFilter::new(&root).unwrap();
        assert!(!f.is_relevant(&root.join("gen/x")));
        assert!(!f.is_relevant(&root.join("gen/sub/x")));
        assert!(f.is_relevant(&root.join("b")));
    }

    #[test]
    fn a_symlinked_gitignore_or_dir_gives_no_rules() {
        let (tmp, root) = repo(&[("a", "a\n")]);
        write(tmp.path(), "out/.gitignore", "*\n");
        std::os::unix::fs::symlink(tmp.path().join("out"), root.join("link")).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("out/.gitignore"),
            root.join("sub/.gitignore"),
        )
        .unwrap();
        let mut f = TreeFilter::new(&root).unwrap();
        assert!(f.is_relevant(&root.join("link/x")));
        assert!(f.is_relevant(&root.join("sub/x")));
        assert!(loaded(&f).is_empty());
    }

    #[test]
    fn a_linked_worktree_uses_its_own_gitignores_and_the_shared_exclude() {
        let (tmp, root) = repo(&[("sub/.gitignore", "*.gen\n")]);
        git(&root, &["commit", "-qm", "c"]);
        let wt = tmp.path().canonicalize().unwrap().join("wt");
        git(&root, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        write(&root, ".git/info/exclude", "*.ex\n");
        write(&root, "sub/.gitignore", "*.main\n");
        write(&wt, "new/.gitignore", "*.new\n");
        let mut f = TreeFilter::new(&wt).unwrap();
        assert_eq!(loaded(&f), ["sub"]);
        for (path, relevant) in [
            ("sub/a.gen", false),
            ("sub/a.main", true),
            ("sub/a.ex", false),
            ("new/a.new", false),
            ("new/a.gen", true),
        ] {
            assert_eq!(f.is_relevant(&wt.join(path)), relevant, "{path}");
        }
    }

    /// With an index git can't read, only the search of the working tree
    /// finds the nested files. It prunes as git does.
    #[test]
    fn without_a_tracked_set_the_walk_finds_the_gitignores() {
        let (_tmp, root) = repo(&[
            (".gitignore", "*.log\nbuild/\n"),
            (".ignore", "sub/\n"),
            ("sub/.gitignore", "*.gen\n"),
            ("sub/deep/.gitignore", "*\n"),
            ("build/.gitignore", "!*\n"),
        ]);
        write(&root, ".git/index", "not an index");
        let mut f = TreeFilter::new(&root).unwrap();
        assert!(f.tracked.is_none(), "git ls-files fails");
        // Before any event could load them.
        assert_eq!(loaded(&f), ["", "sub", "sub/deep"]);
        assert!(f.is_relevant(&root.join("a.gen")));
        assert!(!f.is_relevant(&root.join("sub/a.gen")));

        // Rereading the rules searches again.
        write(&root, "sub/.gitignore", "*.other\n");
        assert!(f.is_relevant(&root.join("sub/.gitignore")));
        assert_eq!(loaded(&f), ["", "sub", "sub/deep"]);
        assert!(f.is_relevant(&root.join("sub/a.gen")));
    }

    /// An ignore-file edit rereads the rules without listing the index;
    /// a stale tracked set waits for the first path that needs it.
    #[test]
    fn an_ignore_file_edit_does_not_list_the_index() {
        let (_tmp, root) = repo(&[(".gitignore", "*.log\n"), ("a.log", "a\n")]);
        let mut f = TreeFilter::new(&root).unwrap();
        write(&root, "b.log", "b\n");
        git(&root, &["add", "-f", "b.log"]);
        assert!(!f.is_relevant(&root.join(".git/index")));
        write(&root, ".gitignore", "*.log\n*.tmp\n");
        assert!(f.is_relevant(&root.join(".gitignore")));
        assert!(f.tracked_stale, "the edit listed the index");
        assert!(!f.is_relevant(&root.join("x.tmp")));
        assert!(!f.tracked_stale);
        assert!(f.is_relevant(&root.join("b.log")));
    }

    /// A lossy decode would turn the tracked path into its neighbour's.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_index_path_does_not_name_another_file() {
        let (_tmp, root) = repo(&[("a", "a\n")]);
        // Straight into the index: macOS can't create such a file.
        let blob = git_line(&root, &["hash-object", "-w", "a"])
            .unwrap()
            .unwrap();
        let mut line = format!("100644 {blob}\t").into_bytes();
        line.extend(b"raw-\xff/.gitignore\0");
        let entry = root.with_file_name("entry");
        std::fs::write(&entry, line).unwrap();
        let ok = Command::new(crate::vcs::git_program())
            .arg("-C")
            .arg(&root)
            .args(["update-index", "-z", "--index-info"])
            .stdin(std::fs::File::open(&entry).unwrap())
            .status()
            .unwrap();
        assert!(ok.success());
        write(&root, "raw-\u{fffd}/.gitignore", "*\n");

        let mut f = TreeFilter::new(&root).unwrap();
        let raw = root.join(OsStr::from_bytes(b"raw-\xff/.gitignore"));
        assert!(f.is_tracked(&raw));
        assert!(!f.is_tracked(&root.join("raw-\u{fffd}/.gitignore")));
        assert!(loaded(&f).is_empty());
    }

    /// An excluded dir hides what is below it from every later pattern, and
    /// a tracked `.gitignore` in there gives no rules.
    #[test]
    fn a_negation_below_an_excluded_dir_is_dead() {
        let (_tmp, root) = repo(&[
            (".gitignore", "parent/\n!parent/child.txt\n"),
            ("parent/.gitignore", "!*\n"),
        ]);
        let mut f = TreeFilter::new(&root).unwrap();
        assert_eq!(loaded(&f), [""]);
        assert!(!f.is_relevant(&root.join("parent/child.txt")));
        // Tracked, so its edit counts, but it isn't read.
        assert!(f.is_relevant(&root.join("parent/.gitignore")));
        assert_eq!(loaded(&f), [""]);
    }
}
