//! One batch of comments per repo root, stored as JSON in the user cache dir.
//!
//! Every mutation takes an exclusive `flock` on a sibling `.lock`, re-reads the
//! file, applies the change and writes by rename, so two processes on the same
//! root can't lose each other's comments. Reads take a shared lock when the lock
//! file exists. Opening never creates anything.
//!
//! Ids are unique within a batch. [`Review::add`] never reuses an id for a
//! root; [`Review::restore`] may bring a comment back under its former id.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use crate::comment::Comment;

const VERSION: u32 = 1;

/// A batch file written this recently (seconds) is read again however its
/// metadata compares: timestamps are coarse (a kernel tick, or a whole
/// second), so a second write could leave them as they were.
#[cfg(unix)]
const SETTLE_SECS: i64 = 2;

#[derive(Serialize, Deserialize)]
struct Batch {
    version: u32,
    root: PathBuf,
    comments: Vec<Comment>,
}

/// One version of the batch file, by identity and metadata. A rename over
/// it changes the inode, a write in place the change time (which, unlike
/// the modification time, can't be set back).
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

#[cfg(unix)]
impl Stamp {
    fn of(m: &Metadata) -> Option<Stamp> {
        Some(Stamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }

    /// The stamp, if a later write is sure to change it: not when the file
    /// was written within [`SETTLE_SECS`] of `now` (unix seconds).
    fn settled(m: &Metadata, now: i64) -> Option<Stamp> {
        if now.saturating_sub(m.mtime().max(m.ctime())) <= SETTLE_SECS {
            return None;
        }
        Stamp::of(m)
    }
}

/// No file identity to compare: there is never a stamp, so every read is
/// of the whole file.
#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamp {}

#[cfg(not(unix))]
impl Stamp {
    fn of(_: &Metadata) -> Option<Stamp> {
        None
    }

    fn settled(_: &Metadata, _: i64) -> Option<Stamp> {
        None
    }
}

/// The open batch of comments for one repo root.
#[derive(Debug)]
pub struct Review {
    root: PathBuf,
    file: PathBuf,
    lock: PathBuf,
    comments: Vec<Comment>,
    /// See [`Review::revision`].
    revision: u64,
    /// The settled file version `comments` was read from, which
    /// [`Review::poll_reload`] does not parse again; `None` if unknown.
    stamp: Option<Stamp>,
}

impl Review {
    /// Opens the batch for `root` (canonicalised) under `cache_dir`. Reads the file if present; creates nothing.
    pub fn open(cache_dir: &Path, root: &Path) -> io::Result<Review> {
        let root = root.canonicalize()?;
        let hash = blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex();
        let dir = cache_dir.join("reviews");
        let stem = &hash.as_str()[..16];
        let mut review = Review {
            file: dir.join(format!("{stem}.json")),
            lock: dir.join(format!("{stem}.lock")),
            root,
            comments: Vec::new(),
            revision: 0,
            stamp: None,
        };
        review.reload()?;
        Ok(review)
    }

    /// The canonical repo root this batch belongs to.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The comments, sorted by path, then first line, then id.
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    /// Grows every time [`Review::comments`] changes through this handle,
    /// whether by a mutation or a reload: while it is the same, so are the
    /// comments.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Adds `c` with the current time and a fresh id; returns the id.
    ///
    /// The id is one past the largest of the existing ids, the last id issued
    /// for this root (kept in the lock file, which outlives the batch file) and
    /// the current unix time in milliseconds. So ids never repeat for a root,
    /// even after the batch file is deleted and a new one started within the
    /// same millisecond.
    pub fn add(&mut self, mut c: Comment) -> io::Result<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        c.created = now.as_secs();
        let now_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX - 1);
        let mut lock = self.lock_exclusive()?;
        let mut comments = self.read_file()?;
        let max = comments.iter().map(|c| c.id).max().unwrap_or(0);
        c.id = max.max(last_issued(&mut lock)).max(now_ms) + 1;
        let id = c.id;
        comments.push(c);
        sort(&mut comments);
        self.write_file(&comments)?;
        record_issued(&mut lock, id)?;
        self.set_comments(comments);
        Ok(id)
    }

    /// Adds back comments saved elsewhere (a review session), under the
    /// exclusive lock after re-reading the file. A comment already in the
    /// batch (same id, path, revision, side, lines and creation time) is
    /// skipped: the batch's version wins. Any other comment keeps its id
    /// when no comment in the batch (or restored before it in this call)
    /// has it, else it gets a fresh id as [`Review::add`] would issue.
    /// The last issued id becomes the largest of it and every id restored,
    /// never lower. Returns `(old id, new id)` per comment added.
    pub fn restore(&mut self, restored: &[Comment]) -> io::Result<Vec<(u64, u64)>> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX - 1))
            .unwrap_or_default();
        let mut lock = self.lock_exclusive()?;
        let mut comments = self.read_file()?;
        let mut last = last_issued(&mut lock);
        // Where each id is in `comments`; a hand-edited batch can repeat one.
        let mut by_id: HashMap<u64, Vec<usize>> = HashMap::new();
        for (i, c) in comments.iter().enumerate() {
            by_id.entry(c.id).or_default().push(i);
        }
        // Ids restored below are covered by `last`.
        let held_max = comments.iter().map(|c| c.id).max().unwrap_or(0);
        let mut out = Vec::new();
        for c in restored {
            let same_id = by_id.get(&c.id);
            if same_id.is_some_and(|at| at.iter().any(|&i| same_comment(&comments[i], c))) {
                continue;
            }
            let old = c.id;
            let mut c = c.clone();
            if same_id.is_some() {
                c.id = held_max.max(last).max(now_ms) + 1;
            }
            last = last.max(c.id);
            out.push((old, c.id));
            by_id.entry(c.id).or_default().push(comments.len());
            comments.push(c);
        }
        if !out.is_empty() {
            sort(&mut comments);
            self.write_file(&comments)?;
            record_issued(&mut lock, last)?;
        }
        self.set_comments(comments);
        Ok(out)
    }

    /// Replaces the body of comment `id`; false if there is no such comment.
    pub fn edit(&mut self, id: u64, body: &str) -> io::Result<bool> {
        let r = self.mutate(|comments| {
            let c = comments.iter_mut().find(|c| c.id == id)?;
            c.body = body.to_owned();
            Some(())
        })?;
        Ok(r.is_some())
    }

    /// Sets the kind of comment `id` (`None` is untyped); false if there is no such comment.
    pub fn set_kind(&mut self, id: u64, kind: Option<&str>) -> io::Result<bool> {
        let r = self.mutate(|comments| {
            let c = comments.iter_mut().find(|c| c.id == id)?;
            c.kind = kind.map(str::to_owned);
            Some(())
        })?;
        Ok(r.is_some())
    }

    /// Removes comment `id`; false if there is no such comment.
    pub fn remove(&mut self, id: u64) -> io::Result<bool> {
        let r = self.mutate(|comments| {
            let i = comments.iter().position(|c| c.id == id)?;
            comments.remove(i);
            Some(())
        })?;
        Ok(r.is_some())
    }

    /// Removes the comments whose id is in `ids` (ids already gone are ignored)
    /// and returns how many were removed. Comments added since this handle last
    /// read the file survive, so a sender can drop exactly what it sent.
    /// Deletes the batch file when nothing is left.
    pub fn remove_all(&mut self, ids: &[u64]) -> io::Result<usize> {
        let _lock = self.lock_exclusive()?;
        let mut comments = self.read_file()?;
        let before = comments.len();
        comments.retain(|c| !ids.contains(&c.id));
        let removed = before - comments.len();
        if removed > 0 {
            if comments.is_empty() {
                remove_if_exists(&self.file)?;
            } else {
                self.write_file(&comments)?;
            }
        }
        self.set_comments(comments);
        Ok(removed)
    }

    /// Drops every comment and removes the batch file. Like every mutation it
    /// re-reads the file first, so a batch for another root is an error, not deleted.
    pub fn clear(&mut self) -> io::Result<()> {
        let _lock = self.lock_exclusive()?;
        self.read_file()?;
        remove_if_exists(&self.file)?;
        self.set_comments(Vec::new());
        Ok(())
    }

    /// Re-reads the file; true if the comments changed on disk.
    pub fn reload(&mut self) -> io::Result<bool> {
        self.load(None)
    }

    /// [`Review::reload`] for periodic polling. The file is still opened, so
    /// a failure to open it is reported, but it is not parsed again while its
    /// identity and metadata are those of a settled version already read.
    /// That can miss a write which leaves them all alone (through `mmap`,
    /// say): before saving or sending the comments, use [`Review::reload`].
    pub fn poll_reload(&mut self) -> io::Result<bool> {
        self.load(self.stamp)
    }

    /// Reads the file into `comments`, unless it is still the version `skip`.
    fn load(&mut self, skip: Option<Stamp>) -> io::Result<bool> {
        let _lock = self.lock_shared()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let file = self.open_file()?;
        // Taken before the read: a write during it shows next time.
        let meta = file.as_ref().and_then(|f| f.metadata().ok());
        if skip.is_some() && meta.as_ref().and_then(Stamp::of) == skip {
            return Ok(false);
        }
        self.stamp = None;
        let comments = match file {
            Some(f) => self.parse(f)?,
            None => Vec::new(),
        };
        let changed = self.set_comments(comments);
        self.stamp = meta.and_then(|m| Stamp::settled(&m, now));
        Ok(changed)
    }

    /// Runs `f` on the on-disk comments under the exclusive lock and writes the
    /// result if `f` returns `Some`. Always refreshes `self.comments`.
    fn mutate<T>(
        &mut self,
        f: impl FnOnce(&mut Vec<Comment>) -> Option<T>,
    ) -> io::Result<Option<T>> {
        let _lock = self.lock_exclusive()?;
        let mut comments = self.read_file()?;
        let r = f(&mut comments);
        if r.is_some() {
            sort(&mut comments);
            self.write_file(&comments)?;
        }
        self.set_comments(comments);
        Ok(r)
    }

    /// The only way `comments` is replaced, so that [`Review::revision`]
    /// can't miss a change; true if they differ from what was held.
    fn set_comments(&mut self, comments: Vec<Comment>) -> bool {
        let changed = comments != self.comments;
        if changed {
            self.comments = comments;
            self.revision += 1;
        }
        changed
    }

    /// The lock every mutation holds. A mutation may replace `comments`, so
    /// it also forgets the file version they were read from.
    fn lock_exclusive(&mut self) -> io::Result<File> {
        self.stamp = None;
        // The lock file also holds the last id issued (see `add`); it is
        // opened read-write and never truncated on open.
        if let Some(dir) = self.lock.parent() {
            fs::create_dir_all(dir)?;
        }
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock)?;
        flock(&f, FlockOperation::LockExclusive)?;
        Ok(f)
    }

    /// The shared lock, if the lock file exists.
    fn lock_shared(&self) -> io::Result<Option<File>> {
        match File::open(&self.lock) {
            Ok(f) => {
                flock(&f, FlockOperation::LockShared)?;
                Ok(Some(f))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_file(&self) -> io::Result<Vec<Comment>> {
        match self.open_file()? {
            Some(f) => self.parse(f),
            None => Ok(Vec::new()),
        }
    }

    /// The batch file, if there is one.
    fn open_file(&self) -> io::Result<Option<File>> {
        match File::open(&self.file) {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn parse(&self, mut file: File) -> io::Result<Vec<Comment>> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let batch: Batch = serde_json::from_slice(&bytes).map_err(invalid)?;
        if batch.version != VERSION {
            return Err(invalid(format!(
                "{}: unsupported version {}",
                self.file.display(),
                batch.version
            )));
        }
        if batch.root != self.root {
            return Err(invalid(format!(
                "{} belongs to {}, not {}",
                self.file.display(),
                batch.root.display(),
                self.root.display()
            )));
        }
        let mut comments = batch.comments;
        sort(&mut comments);
        Ok(comments)
    }

    fn write_file(&self, comments: &[Comment]) -> io::Result<()> {
        let batch = Batch {
            version: VERSION,
            root: self.root.clone(),
            comments: comments.to_vec(),
        };
        let json = serde_json::to_vec_pretty(&batch).map_err(invalid)?;
        let mut tmp = self.file.clone().into_os_string();
        tmp.push(".tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &self.file)
    }
}

/// `b` is `c` as saved: the same id and anchor (body and kind may have
/// been edited since).
fn same_comment(b: &Comment, c: &Comment) -> bool {
    b.id == c.id
        && b.path == c.path
        && b.rev.as_ref().map(|r| &r.commit) == c.rev.as_ref().map(|r| &r.commit)
        && b.side == c.side
        && b.lines == c.lines
        && b.created == c.created
}

fn sort(comments: &mut [Comment]) {
    comments.sort_by(|a, b| (&a.path, a.lines.0, a.id).cmp(&(&b.path, b.lines.0, b.id)));
}

/// The last id issued for this root, from the held lock file (0 if none).
fn last_issued(lock: &mut File) -> u64 {
    use std::io::{Seek, SeekFrom};
    let mut text = String::new();
    if lock.seek(SeekFrom::Start(0)).is_err() || lock.read_to_string(&mut text).is_err() {
        return 0;
    }
    text.trim().parse().unwrap_or(0)
}

/// Records `id` as the last id issued, in the held lock file.
fn record_issued(lock: &mut File, id: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    lock.set_len(0)?;
    lock.seek(SeekFrom::Start(0))?;
    writeln!(lock, "{id}")
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn invalid(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// `$DEBRIEF_CACHE_DIR` if set, else the user cache dir plus `debrief`.
pub fn cache_dir() -> Option<PathBuf> {
    match std::env::var_os("DEBRIEF_CACHE_DIR") {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        _ => dirs::cache_dir().map(|d| d.join("debrief")),
    }
}

/// The nearest ancestor of `path` (or of its parent, if a file) holding `.jj` or
/// `.git`; else that directory. Canonicalised when possible.
pub fn repo_root(path: &Path) -> PathBuf {
    let dir = if path.is_file() {
        match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        }
    } else {
        path
    };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    dir.ancestors()
        .find(|d| d.join(".jj").exists() || d.join(".git").exists())
        .unwrap_or(&dir)
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::thread::sleep;
    #[cfg(unix)]
    use std::time::Duration;

    use super::*;

    /// A batch of two comments in its own cache and root.
    struct Batch {
        cache: tempfile::TempDir,
        root: tempfile::TempDir,
    }

    impl Batch {
        fn new() -> Batch {
            let b = Batch {
                cache: tempfile::tempdir().unwrap(),
                root: tempfile::tempdir().unwrap(),
            };
            let mut r = b.open();
            r.add(Comment::on_file("a", 1..=1, "", "one")).unwrap();
            r.add(Comment::on_file("b", 1..=1, "", "two")).unwrap();
            b
        }

        fn open(&self) -> Review {
            Review::open(self.cache.path(), self.root.path()).unwrap()
        }
    }

    fn bodies(r: &Review) -> Vec<&str> {
        r.comments().iter().map(|c| c.body.as_str()).collect()
    }

    /// The file's text with `one` replaced by the equally long `uno`.
    fn edited(r: &Review) -> String {
        let text = fs::read_to_string(&r.file).unwrap();
        text.replacen("\"one\"", "\"uno\"", 1)
    }

    /// Whether a poll parses the file: what the handle holds is dropped
    /// first, so only a parse brings it back.
    fn polls_the_file(r: &mut Review) -> bool {
        r.comments.clear();
        r.poll_reload().unwrap()
    }

    #[test]
    fn the_revision_grows_with_every_change_and_only_then() {
        let b = Batch::new();
        let mut r = b.open();
        let mut other = b.open();
        let mut last = r.revision();
        let mut grew = |r: &Review| {
            assert!(r.revision() >= last, "monotonic");
            std::mem::replace(&mut last, r.revision()) < r.revision()
        };
        assert!(!r.reload().unwrap() && !grew(&r), "unchanged reload");
        assert!(!r.poll_reload().unwrap() && !grew(&r), "unchanged poll");

        let id = r.add(Comment::on_file("c", 1..=1, "", "three")).unwrap();
        assert!(grew(&r), "add");
        assert!(r.edit(id, "drei").unwrap() && grew(&r), "edit");
        assert!(r.edit(id, "drei").unwrap() && !grew(&r), "same body");
        assert!(r.set_kind(id, Some("nit")).unwrap() && grew(&r), "kind");
        let gone = r.comments().iter().find(|c| c.id == id).unwrap().clone();
        assert!(r.remove(id).unwrap() && grew(&r), "remove");
        assert!(!r.remove(id).unwrap() && !grew(&r), "already gone");
        r.restore(std::slice::from_ref(&gone)).unwrap();
        assert!(grew(&r), "restore");
        assert_eq!(r.remove_all(&[id]).unwrap(), 1);
        assert!(grew(&r), "remove_all");

        // Another handle's write: each kind of reload, and a mutation that
        // changes nothing itself but re-reads the file.
        other.add(Comment::on_file("d", 1..=1, "", "four")).unwrap();
        assert!(r.reload().unwrap() && grew(&r), "explicit reload");
        other.add(Comment::on_file("e", 1..=1, "", "five")).unwrap();
        assert!(r.poll_reload().unwrap() && grew(&r), "poll");
        other.add(Comment::on_file("f", 1..=1, "", "six")).unwrap();
        assert!(!r.remove(id).unwrap() && grew(&r), "re-read by a mutation");

        r.clear().unwrap();
        assert!(grew(&r), "clear");
        r.clear().unwrap();
        assert!(!grew(&r), "already empty");
    }

    #[cfg(unix)]
    #[test]
    fn only_a_poll_of_a_settled_unchanged_file_skips_the_parse() {
        let batches: Vec<Batch> = (0..8).map(|_| Batch::new()).collect();
        // Just written: parsed every time.
        let mut fresh = batches[0].open();
        assert!(polls_the_file(&mut fresh));
        assert!(polls_the_file(&mut fresh));

        // Past the settle time, which whole seconds round by up to one.
        sleep(Duration::from_secs(SETTLE_SECS as u64 + 1));
        let mut rs: Vec<Review> = batches.iter().map(Batch::open).collect();

        // Unchanged: a poll does not parse it, a reload does.
        assert!(!polls_the_file(&mut rs[0]));
        assert!(rs[0].comments().is_empty());
        assert!(rs[0].reload().unwrap());
        assert_eq!(bodies(&rs[0]), ["one", "two"]);

        // Another process renames a same-size file over it.
        let tmp = rs[1].file.with_extension("new");
        fs::write(&tmp, edited(&rs[1])).unwrap();
        fs::rename(&tmp, &rs[1].file).unwrap();
        assert!(rs[1].poll_reload().unwrap());
        assert_eq!(bodies(&rs[1]), ["uno", "two"]);

        // A same-size write in place, the modification time put back.
        let mtime = fs::metadata(&rs[2].file).unwrap().modified().unwrap();
        fs::write(&rs[2].file, edited(&rs[2])).unwrap();
        let f = OpenOptions::new().write(true).open(&rs[2].file).unwrap();
        f.set_modified(mtime).unwrap();
        assert!(rs[2].poll_reload().unwrap());
        assert_eq!(bodies(&rs[2]), ["uno", "two"]);

        // Deleted.
        fs::remove_file(&rs[3].file).unwrap();
        assert!(rs[3].poll_reload().unwrap());
        assert!(rs[3].comments().is_empty());

        // Unreadable as a batch: an error every time, comments kept.
        fs::write(&rs[4].file, "{").unwrap();
        assert!(rs[4].poll_reload().is_err());
        assert!(rs[4].poll_reload().is_err());
        assert_eq!(bodies(&rs[4]), ["one", "two"]);

        // A mutation forgets the version read.
        let id = rs[5].comments()[0].id;
        assert!(rs[5].edit(id, "uno").unwrap());
        assert!(polls_the_file(&mut rs[5]));

        // So does a reload of a file only just written.
        fs::write(&rs[6].file, edited(&rs[6])).unwrap();
        assert!(rs[6].reload().unwrap());
        assert!(polls_the_file(&mut rs[6]));

        // Failing to open the file is an error even when the version matches.
        fs::set_permissions(&rs[7].file, fs::Permissions::from_mode(0o000)).unwrap();
        rs[7].stamp = Stamp::of(&fs::metadata(&rs[7].file).unwrap());
        // Root opens it regardless.
        if File::open(&rs[7].file).is_err() {
            let e = rs[7].poll_reload().unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        }
    }
}
