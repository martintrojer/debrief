//! git backend: the `git` CLI with read-only flags.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

use super::{
    CommitDiff, CommitInfo, CommitStat, Context as DiffContext, DiffLine, EachBubble, FULL_CONTEXT,
    FileDiff, FileStat, Hunk, Kind, LineKind, NoSuchBranch, OpenOptions, Vcs, WorkingCopy,
    WorkingStatus, parse_unified, run, run_fed,
};

/// Bytes of an untracked file sniffed for a NUL (binary).
const SNIFF: usize = 8 * 1024;
/// Untracked files larger than this are listed, not shown.
pub const MAX_UNTRACKED: u64 = 1024 * 1024;
/// The placeholder for an untracked file over [`MAX_UNTRACKED`].
pub const TOO_LARGE: &str = "file too large to show (over 1 MiB)";
/// The placeholder for an untracked file that is neither a regular file
/// nor a symlink.
pub const SPECIAL_FILE: &str = "(special file)";

/// Config overrides on every call: fixed diff prefixes and quoting, and
/// no extra output (signatures, colour) in machine-read streams.
const CONFIG: &[&str] = &[
    "diff.noprefix=false",
    "diff.mnemonicPrefix=false",
    "diff.relative=false",
    "core.quotePath=true",
    "core.fsmonitor=false",
    "log.showSignature=false",
    "log.showRoot=true",
    "i18n.logOutputEncoding=UTF-8",
    "color.ui=never",
    // No read may start `git maintenance run --auto` (it writes
    // objects/maintenance.lock and repacks); reads shouldn't trigger it,
    // but this makes sure.
    "maintenance.auto=false",
    "gc.auto=0",
];

/// Flags for every command that prints a diff.
const DIFF_FLAGS: &[&str] = &[
    "--no-textconv",
    "--no-ext-diff",
    "--no-color",
    "--default-prefix",
    "--submodule=short",
    "--ignore-submodules=none",
    "-O/dev/null",
];

pub struct Git {
    root: PathBuf,
    /// See [`Git::common_dir`].
    common: OnceLock<PathBuf>,
}

impl Git {
    /// Open the git repository containing `dir`.
    pub fn open(dir: &Path) -> Result<Self> {
        let top = git_in(dir, &["rev-parse", "--show-toplevel"])?;
        // Strip only the one line terminator: a root name may itself end
        // in newlines.
        let top = PathBuf::from(top.strip_suffix('\n').unwrap_or(&top));
        let root = top
            .canonicalize()
            .with_context(|| format!("cannot open {}", top.display()))?;
        Ok(Git {
            root,
            common: OnceLock::new(),
        })
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        git_in(&self.root, args)
    }

    /// The git directory all worktrees share, which holds the refs.
    fn common_dir(&self) -> Result<&Path> {
        if let Some(dir) = self.common.get() {
            return Ok(dir);
        }
        let out = self.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let dir = PathBuf::from(out.strip_suffix('\n').unwrap_or(&out));
        Ok(self.common.get_or_init(|| dir))
    }

    /// Each of `names` (full ref names) with its object ID, `None` when no
    /// ref has exactly that name. Only those refs are opened: a `show-ref`
    /// pattern and `for-each-ref` also read unrelated ones. Pass only
    /// names that pass [`is_branch_name`].
    fn lookup_refs(&self, names: &[&str]) -> Result<impl Fn(&str) -> Option<String> + use<>> {
        // `cat-file` takes any number of names and goes on past a missing
        // one, but reads each as a revision (`refs/tags/<name>` answers for
        // `<name>`): its misses are certain, its hits are not.
        let input: String = names.iter().map(|n| format!("{n}\n")).collect();
        let args = ["cat-file", "--batch-check=%(objectname)"];
        let out = run_fed(
            super::git_program(),
            git_argv(&self.root, &args),
            Some(input.as_bytes()),
        )?;
        // One line a name, in order: the ID, else `<name> missing`.
        let hits: Vec<&str> = names
            .iter()
            .zip(out.lines())
            .filter(|(_, l)| l.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|(n, _)| *n)
            .collect();
        let mut found: Vec<(String, String)> = Vec::new();
        if !hits.is_empty() {
            let common = self.common_dir()?;
            found = self
                .verify_refs(&hits)
                .lines()
                .filter_map(|l| l.split_once(' '))
                .filter(|(_, name)| {
                    stored_as(common, name)
                        || is_packed(common, name)
                        || (!name.is_ascii()
                            && self
                                .git(&["for-each-ref", "--format=%(refname)", "--", name])
                                .is_ok_and(|out| out.lines().any(|l| l == *name)))
                })
                .map(|(id, name)| (name.to_string(), id.to_string()))
                .collect();
        }
        Ok(move |name: &str| {
            found
                .iter()
                .find_map(|(n, id)| (n == name).then(|| id.clone()))
        })
    }

    /// `<id> <name>` lines for those of `names` (not empty) that are refs,
    /// read as ref names only. `show-ref --verify` stops at the first that
    /// is not one, so then each is asked alone.
    fn verify_refs(&self, names: &[&str]) -> String {
        let verify = |names: &[&str]| {
            let mut args = vec!["show-ref", "--verify", "--"];
            args.extend_from_slice(names);
            self.git(&args)
        };
        verify(names).unwrap_or_else(|_| names.iter().filter_map(|n| verify(&[n]).ok()).collect())
    }

    /// Resolve any revision to one full commit ID, without letting the
    /// input be read as an option.
    fn resolve(&self, rev: &str) -> Result<String> {
        let spec = format!("{rev}^{{commit}}");
        let id = self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])?;
        let id = id.trim();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("not a commit: {rev}");
        }
        Ok(id.to_string())
    }

    /// `HEAD`'s commit ID, `None` before the first commit.
    fn head(&self) -> Option<String> {
        self.resolve("HEAD").ok()
    }

    /// What the working copy is diffed against: `HEAD`, else the empty
    /// tree.
    fn against(&self, head: Option<&str>) -> Result<String> {
        match head {
            Some(id) => Ok(id.to_string()),
            None => self.empty_tree(),
        }
    }

    /// The working copy's base commit.
    fn base(&self, head: Option<&str>) -> Result<Option<CommitInfo>> {
        match head {
            Some(id) => Ok(self.log(Some(id), 1)?.into_iter().next()),
            None => Ok(None),
        }
    }

    /// The empty tree's ID for this repo's hash (no object is written).
    fn empty_tree(&self) -> Result<String> {
        let out = self.git(&["hash-object", "-t", "tree", "/dev/null"])?;
        Ok(out.trim().to_string())
    }

    /// The trunk and its commit ID: `origin/HEAD`'s target, else `main`,
    /// else `master`. `find` looks up `origin/HEAD` and the local `main`
    /// and `master`.
    fn default_trunk(
        &self,
        find: impl Fn(&str) -> Option<String>,
    ) -> (Option<String>, Option<String>) {
        if find("refs/remotes/origin/HEAD").is_some()
            && let Ok(target) = self.git(&["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
        {
            let target = target.trim();
            if !target.is_empty()
                && let Ok(id) = self.resolve(target)
            {
                return (Some(target.to_string()), Some(id));
            }
        }
        ["refs/heads/main", "refs/heads/master"]
            .into_iter()
            .find_map(|r| find(r).map(|id| (Some(r.to_string()), Some(id))))
            .unwrap_or((None, None))
    }

    /// `git log` of `revs` (each one argv element after
    /// `--end-of-options`), newest first, narrowed to `path`, with the
    /// extra `flags`.
    fn log_revs(
        &self,
        revs: &[&str],
        path: Option<&str>,
        limit: usize,
        flags: &[&str],
    ) -> Result<Vec<CommitInfo>> {
        let limit = limit.to_string();
        let spec = path.map(pathspec);
        let mut args = vec![
            "log",
            "-z",
            "--no-color",
            "--format=%H%x1f%an%x1f%at%x1f%s%x1f%P",
            "-n",
            &limit,
        ];
        args.extend_from_slice(flags);
        args.push("--end-of-options");
        args.extend_from_slice(revs);
        args.push("--");
        args.extend(spec.as_deref());
        let out = self.git(&args)?;
        out.split('\0')
            .filter(|r| !r.trim().is_empty())
            .map(parse_record)
            .collect()
    }

    /// Untracked, non-ignored paths (repo-relative).
    fn untracked(&self) -> Result<Vec<String>> {
        let out = self.git(&["ls-files", "-z", "--others", "--exclude-standard", "--"])?;
        Ok(out
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }
}

/// An untracked file as an added [`FileDiff`]: regular files
/// read up to [`MAX_UNTRACKED`] (binary when a NUL is in the first 8 KiB),
/// a symlink as one line holding its target (never followed), anything
/// else a placeholder.
pub fn untracked_file(root: &Path, path: &str) -> FileDiff {
    use std::io::Read;
    let mut f = FileDiff {
        old_path: None,
        new_path: Some(path.to_string()),
        binary: false,
        hunks: Vec::new(),
        note: None,
        mode_change: None,
        copied: false,
    };
    let abs = root.join(path);
    let meta = match std::fs::symlink_metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            f.note = Some(format!("cannot read: {e}"));
            return f;
        }
    };
    let text = if meta.file_type().is_symlink() {
        match std::fs::read_link(&abs) {
            Ok(t) => {
                let t = t.to_string_lossy().into_owned();
                f.hunks = vec![added_hunk(vec![t], true)];
                return f;
            }
            Err(e) => {
                f.note = Some(format!("cannot read: {e}"));
                return f;
            }
        }
    } else if !meta.is_file() {
        f.note = Some(SPECIAL_FILE.into());
        return f;
    } else {
        let mut bytes = Vec::new();
        let read = std::fs::File::open(&abs)
            .and_then(|file| file.take(MAX_UNTRACKED + 1).read_to_end(&mut bytes));
        if let Err(e) = read {
            f.note = Some(format!("cannot read: {e}"));
            return f;
        }
        if bytes[..bytes.len().min(SNIFF)].contains(&0) {
            f.binary = true;
            return f;
        }
        if bytes.len() as u64 > MAX_UNTRACKED {
            f.note = Some(TOO_LARGE.into());
            return f;
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if text.is_empty() {
        return f;
    }
    let no_newline = !text.ends_with('\n');
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    f.hunks = vec![added_hunk(lines, no_newline)];
    f
}

fn added_hunk(lines: Vec<String>, no_newline: bool) -> Hunk {
    let n = lines.len();
    let last = n.saturating_sub(1);
    Hunk {
        header: format!("@@ -0,0 +1,{n} @@"),
        old_start: 0,
        new_start: 1,
        lines: lines
            .into_iter()
            .enumerate()
            .map(|(i, text)| DiffLine {
                kind: LineKind::Added,
                old: None,
                new: Some(i as u32 + 1),
                text,
                no_newline: no_newline && i == last,
            })
            .collect(),
    }
}

/// git's `check-ref-format` rules for `refs/heads/<name>`. Nothing else
/// may reach `cat-file`, which dies on some revisions (`x@{9}`) and reads
/// a newline as two names.
fn is_branch_name(name: &str) -> bool {
    let banned = |b: u8| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b);
    !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.bytes().any(banned)
        && name
            .split('/')
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Whether the ref `name` (`refs/<kind>/<rest>`), which git found, is
/// spelled as its loose file is, when it has one. A file system that
/// ignores case or Unicode form (macOS) opens the file of `main` for
/// `MAIN`. Packed and reftable refs compare bytes.
fn stored_as(common: &Path, name: &str) -> bool {
    let Some(rest) = name.strip_prefix("refs/") else {
        return true;
    };
    let mut cur = common.join("refs");
    // No loose ref: nothing to check.
    if cur.join(rest).symlink_metadata().is_err() {
        return true;
    }
    // Check each path component's exact on-disk spelling so symlinks at
    // any depth (e.g. `.git/refs/heads` or a nested dir) stay valid while
    // mismatched case or unreadable symlink parents fail closed.
    for comp in rest.split('/') {
        let next = cur.join(comp);
        let Ok(kind) = next.symlink_metadata().map(|m| m.file_type()) else {
            return false;
        };
        let exact = if kind.is_symlink() {
            std::fs::read_dir(&cur)
                .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name() == comp)))
        } else {
            match (cur.canonicalize(), next.canonicalize()) {
                (Ok(parent), Ok(child)) => child
                    .strip_prefix(parent)
                    .is_ok_and(|p| p.as_os_str() == comp),
                _ => false,
            }
        };
        if !exact {
            return false;
        }
        cur = next;
    }
    true
}

/// Whether `packed-refs` lists exactly `name`. A packed ref can have a
/// loose file spelled otherwise answering to its name; git reads, and
/// writes, the ref through that file, so its ID still stands.
fn is_packed(common: &Path, name: &str) -> bool {
    std::fs::read(common.join("packed-refs")).is_ok_and(|packed| {
        String::from_utf8_lossy(&packed)
            .lines()
            .any(|l| l.split_once(' ').is_some_and(|(_, n)| n == name))
    })
}

/// A repo-relative path as a literal pathspec from the top: a file, or
/// everything under a directory, whatever the cwd and glob characters.
fn pathspec(path: &str) -> String {
    format!(":(top,literal){path}")
}

/// What a batched listing of `merges` leaves out: the ancestors of the
/// last one's first parent.
fn batch_base(merges: &[&str]) -> String {
    merges.last().map(|m| format!("^{m}^1")).unwrap_or_default()
}

/// `-U<n>` for a full-file diff; nothing (git's default) for hunks.
fn context_flag(context: DiffContext) -> Option<String> {
    (context == DiffContext::Full).then(|| format!("-U{FULL_CONTEXT}"))
}

fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    run(super::git_program(), git_argv(dir, args))
}

/// `args` for git in `dir`, behind the read-only flags and [`CONFIG`].
fn git_argv<'a>(dir: &'a Path, args: &'a [&'a str]) -> Vec<&'a OsStr> {
    let mut argv: Vec<&OsStr> = vec![
        "--no-optional-locks".as_ref(),
        "--no-lazy-fetch".as_ref(),
        "-C".as_ref(),
        dir.as_os_str(),
    ];
    for c in CONFIG {
        argv.push("-c".as_ref());
        argv.push(c.as_ref());
    }
    argv.extend(args.iter().map(OsStr::new));
    argv
}

impl Vcs for Git {
    fn kind(&self) -> Kind {
        Kind::Git
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn open_options(&self) -> OpenOptions {
        OpenOptions { snapshot: false }
    }

    fn log(&self, revset: Option<&str>, limit: usize) -> Result<Vec<CommitInfo>> {
        self.log_in(revset, None, limit, false)
    }

    fn log_in(
        &self,
        revset: Option<&str>,
        path: Option<&str>,
        limit: usize,
        spine: bool,
    ) -> Result<Vec<CommitInfo>> {
        // Before the first commit the default log is empty; a named
        // revision still has to exist.
        let flags: &[&str] = if spine { &["--first-parent"] } else { &[] };
        match self.log_revs(&[revset.unwrap_or("HEAD")], path, limit, flags) {
            // Only a failure needs the extra look: a real error stays one.
            Err(_) if revset.is_none() && self.head().is_none() => Ok(Vec::new()),
            r => r,
        }
    }

    fn fold(
        &self,
        merge: &str,
        parent: &str,
        path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CommitInfo>> {
        // `^x`, not `--not x`: after --end-of-options that is a revision.
        let base = format!("^{merge}^1");
        self.log_revs(&[parent, &base], path, limit, &["--first-parent"])
    }

    fn merge_size(&self, merge: &str) -> Result<usize> {
        let base = format!("^{merge}^1");
        let out = self.git(&[
            "rev-list",
            "--count",
            "--end-of-options",
            merge,
            &base,
            "--",
        ])?;
        let n: usize = out
            .trim()
            .parse()
            .with_context(|| format!("bad rev-list count: {out:?}"))?;
        // The count includes the merge.
        Ok(n.saturating_sub(1))
    }

    fn bubble(&self, merge: &str, limit: usize) -> Result<Vec<CommitInfo>> {
        let id = self.resolve(merge)?;
        let base = format!("^{id}^1");
        let mut log = self.log_revs(&[&id, &base], None, limit.saturating_add(1), &[])?;
        log.retain(|c| c.commit != id);
        log.truncate(limit);
        Ok(log)
    }

    fn merge_sizes(&self, merges: &[String]) -> Result<Vec<usize>> {
        let limit = (super::BATCH_COMMITS + 1).to_string();
        let sizes = super::in_batches(merges, |ids| {
            let base = batch_base(ids);
            let mut args = vec!["rev-list", "--parents", "--topo-order", "-n", &limit];
            args.push("--end-of-options");
            args.extend_from_slice(ids);
            args.extend([&base, "--"]);
            let out = self.git(&args)?;
            Ok(super::sizes_in(&super::parse_graph(&out), ids))
        });
        let sizes = sizes.into_iter().zip(merges);
        sizes
            .map(|(n, m)| n.map_or_else(|| self.merge_size(m), Ok))
            .collect()
    }

    fn bubbles(&self, merges: &[String], limit: usize, each: &mut EachBubble) {
        let given = super::in_batches(merges, |ids| {
            let base = batch_base(ids);
            let mut revs = ids.to_vec();
            revs.push(&base);
            let log = self.log_revs(&revs, None, super::BATCH_COMMITS + 1, &["--topo-order"])?;
            Ok(super::bubbles_in(&log, ids, limit, each))
        });
        for (m, _) in merges.iter().zip(given).filter(|(_, g)| g.is_none()) {
            each(m, self.bubble(m, limit));
        }
    }

    fn branches(&self) -> Result<Vec<String>> {
        let out = self.git(&[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)",
            "refs/heads/",
        ])?;
        Ok(out
            .lines()
            .filter_map(|l| l.strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect())
    }

    fn current_branch(&self) -> Result<Option<String>> {
        // One call: HEAD's full ref name. It is `HEAD` when detached and
        // an error on an unborn branch (no commits to list).
        let Ok(out) = self.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            "HEAD",
        ]) else {
            return Ok(None);
        };
        Ok(out.trim().strip_prefix("refs/heads/").map(str::to_string))
    }

    fn branch_revset(
        &self,
        branch: &str,
        trunk: Option<&str>,
        _with_working_copy: bool,
    ) -> Result<String> {
        let tip = format!("refs/heads/{branch}");
        let gone = || NoSuchBranch(branch.to_string());
        // An exact ref, never a revision: `main~1` is not a branch.
        if !is_branch_name(branch) {
            return Err(gone().into());
        }
        let find = self.lookup_refs(&[
            "refs/heads/main",
            "refs/heads/master",
            "refs/remotes/origin/HEAD",
            &tip,
        ])?;
        let Some(tip_id) = find(&tip) else {
            return Err(gone().into());
        };
        let (trunk, trunk_id) = match trunk {
            Some(t) => (
                Some(t.to_string()),
                Some(self.resolve(t).with_context(|| format!("trunk {t}"))?),
            ),
            None => self.default_trunk(find),
        };
        let (Some(trunk), Some(trunk_id)) = (trunk, trunk_id) else {
            return Ok(tip);
        };
        // Trunk's own branch (`main` for `origin/main`), even when ahead
        // of it, and a branch merged into trunk: the whole history.
        let short = [
            "refs/remotes/origin/",
            "refs/remotes/",
            "refs/heads/",
            "origin/",
        ]
        .iter()
        .find_map(|p| trunk.strip_prefix(p))
        .unwrap_or(&trunk);
        if short == branch {
            return Ok(tip);
        }
        let in_trunk = self
            .git(&["merge-base", "--is-ancestor", &tip_id, &trunk_id])
            .is_ok();
        if in_trunk {
            return Ok(tip);
        }
        // Trunk by commit ID: the query stays good if its ref goes away.
        Ok(format!("{trunk_id}..{tip}"))
    }

    fn show(&self, commit: &str, context: DiffContext) -> Result<CommitDiff> {
        let id = self.resolve(commit)?;
        let message = self.git(&["show", "-s", "--no-color", "--format=%B", &id, "--"])?;
        let mut args = vec![
            "show",
            "--first-parent",
            "--root",
            "--format=",
            "--patch",
            "-M",
        ];
        let unified = context_flag(context);
        args.extend(unified.as_deref());
        args.extend_from_slice(DIFF_FLAGS);
        args.extend_from_slice(&[&id, "--"]);
        let patch = self.git(&args)?;
        Ok(CommitDiff {
            message: message.trim_end_matches('\n').to_string(),
            files: parse_unified(&patch),
        })
    }

    fn stat(&self, commit: &str) -> Result<CommitStat> {
        let id = self.resolve(commit)?;
        let mut args = vec![
            "show",
            "--first-parent",
            "--root",
            "--numstat",
            "-z",
            "-M",
            "--format=%an%x00%ae%x00%at%x00%B%x00",
        ];
        args.extend_from_slice(DIFF_FLAGS);
        args.extend_from_slice(&[&id, "--"]);
        parse_numstat(&self.git(&args)?)
    }

    fn working_status(&self) -> Result<Option<WorkingStatus>> {
        self.working_status_in(None)
    }

    fn working_status_in(&self, path: Option<&str>) -> Result<Option<WorkingStatus>> {
        let head = self.head();
        let against = self.against(head.as_deref())?;
        // `--numstat`, not `--name-only`: it compares contents, so a file
        // whose stat data alone changed is not listed.
        let mut args = vec!["diff-index", "--numstat", "-z", "-M"];
        args.extend_from_slice(DIFF_FLAGS);
        args.extend_from_slice(&[&against, "--"]);
        let changed = numstat_paths(&self.git(&args)?);
        let untracked = self.untracked()?;
        let files = changed.len() + untracked.len();
        if let Some(p) = path {
            // Either side of a rename counts.
            let touched = changed
                .iter()
                .flatten()
                .chain(&untracked)
                .any(|f| super::under(f, p));
            if !touched {
                return Ok(None);
            }
        }
        if files == 0 {
            return Ok(None);
        }
        Ok(Some(WorkingStatus {
            base: self.base(head.as_deref())?,
            files,
        }))
    }

    fn working_copy(&self, context: DiffContext) -> Result<Option<WorkingCopy>> {
        let head = self.head();
        let against = self.against(head.as_deref())?;
        // `diff-index` (plumbing), not `diff`: porcelain `git diff`
        // refreshes the index's stat data even with --no-optional-locks.
        let mut args = vec!["diff-index", "--patch", "-M"];
        let unified = context_flag(context);
        args.extend(unified.as_deref());
        args.extend_from_slice(DIFF_FLAGS);
        args.extend_from_slice(&[&against, "--"]);
        let patch = self.git(&args)?;
        let mut files = parse_unified(&patch);
        for p in self.untracked()? {
            files.push(untracked_file(&self.root, &p));
        }
        if files.is_empty() {
            return Ok(None);
        }
        Ok(Some(WorkingCopy {
            base: self.base(head.as_deref())?,
            files: files.len(),
            diff: CommitDiff {
                message: String::new(),
                files,
            },
        }))
    }
}

/// The files in `--numstat -z` output with no header, each as its
/// paths (one, or a rename's old and new): records `added TAB removed TAB
/// path NUL`, or for a rename `added TAB removed TAB NUL old NUL new NUL`.
fn numstat_paths(out: &str) -> Vec<Vec<String>> {
    let mut fields = out.split('\0');
    let mut files = Vec::new();
    while let Some(rec) = fields.next() {
        if rec.is_empty() {
            continue;
        }
        let path = rec.splitn(3, '\t').nth(2).unwrap_or("");
        files.push(if path.is_empty() {
            fields.by_ref().take(2).map(str::to_string).collect()
        } else {
            vec![path.to_string()]
        });
    }
    files
}

/// `git show --numstat -z` with the format `%an NUL %ae NUL %at NUL %B
/// NUL`: the header fields, then one record per file, `added TAB removed
/// TAB path NUL`, or for a rename `added TAB removed TAB NUL old NUL new
/// NUL`; binary files count `-`.
fn parse_numstat(out: &str) -> Result<CommitStat> {
    let mut f = out.splitn(5, '\0');
    let (Some(author), Some(email), Some(time), Some(message)) =
        (f.next(), f.next(), f.next(), f.next())
    else {
        bail!("unexpected git show output: {out:?}");
    };
    let time = time
        .trim()
        .parse()
        .with_context(|| format!("bad time in git show: {time:?}"))?;
    // Records start with a digit or `-`; before them git puts the header
    // terminator and a newline.
    let rest = f.next().unwrap_or("").trim_start_matches(['\0', '\n']);
    let mut fields = rest.split('\0');
    let mut files = Vec::new();
    while let Some(rec) = fields.next() {
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("unexpected numstat record: {rec:?}");
        };
        let count = |s: &str| -> Result<Option<u32>> {
            if s == "-" {
                return Ok(None);
            }
            Ok(Some(
                s.parse()
                    .with_context(|| format!("bad numstat count: {s:?}"))?,
            ))
        };
        let (old_path, path) = if path.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                bail!("truncated numstat rename: {rec:?}");
            };
            (Some(old.to_string()), new.to_string())
        } else {
            (None, path.to_string())
        };
        files.push(FileStat {
            path,
            old_path,
            added: count(add)?,
            removed: count(del)?,
        });
    }
    Ok(CommitStat {
        message: message.trim_end_matches('\n').to_string(),
        author: author.to_string(),
        email: email.to_string(),
        time,
        files,
    })
}

fn parse_record(rec: &str) -> Result<CommitInfo> {
    let rec = rec.trim_start_matches('\n');
    let f: Vec<&str> = rec.split('\x1f').collect();
    let [commit, author, time, summary, parents] = f[..] else {
        bail!("unexpected git log record: {rec:?}");
    };
    Ok(CommitInfo {
        commit: commit.to_string(),
        change: None,
        author: author.to_string(),
        time: time
            .parse()
            .with_context(|| format!("bad time in git log: {time:?}"))?,
        summary: summary.to_string(),
        parents: parents.split_whitespace().map(str::to_string).collect(),
    })
}
