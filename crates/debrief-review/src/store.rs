//! One batch of comments per repo root, stored as JSON in the user cache dir.
//!
//! Every mutation takes an exclusive `flock` on a sibling `.lock`, re-reads the
//! file, applies the change and writes by rename, so two processes on the same
//! root can't lose each other's comments. Reads take a shared lock when the lock
//! file exists. Opening never creates anything.
//!
//! Ids are unique within a batch. [`Review::add`] never reuses an id for a
//! root; [`Review::restore`] may bring a comment back under its former id.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn of(m: &Metadata) -> Stamp {
        Stamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }

    /// The stamp, if a later write is sure to change it: not when the file
    /// was written within [`SETTLE_SECS`] of `now` (unix seconds).
    fn settled(m: &Metadata, now: i64) -> Option<Stamp> {
        (now.saturating_sub(m.mtime().max(m.ctime())) > SETTLE_SECS).then(|| Stamp::of(m))
    }
}

/// The open batch of comments for one repo root.
#[derive(Debug)]
pub struct Review {
    root: PathBuf,
    file: PathBuf,
    lock: PathBuf,
    comments: Vec<Comment>,
    /// The file version `comments` was read from; `None` makes the next
    /// [`Review::reload`] read the file.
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
            stamp: None,
        };
        let _lock = review.lock_shared()?;
        (review.comments, review.stamp) = review.read_stamped()?;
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
        self.comments = comments;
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
        let mut out = Vec::new();
        for c in restored {
            if comments.iter().any(|b| same_comment(b, c)) {
                continue;
            }
            let old = c.id;
            let mut c = c.clone();
            if comments.iter().any(|b| b.id == c.id) {
                let max = comments.iter().map(|b| b.id).max().unwrap_or(0);
                c.id = max.max(last).max(now_ms) + 1;
            }
            last = last.max(c.id);
            out.push((old, c.id));
            comments.push(c);
        }
        if !out.is_empty() {
            sort(&mut comments);
            self.write_file(&comments)?;
            record_issued(&mut lock, last)?;
        }
        self.comments = comments;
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
        self.comments = comments;
        Ok(removed)
    }

    /// Drops every comment and removes the batch file. Like every mutation it
    /// re-reads the file first, so a batch for another root is an error, not deleted.
    pub fn clear(&mut self) -> io::Result<()> {
        let _lock = self.lock_exclusive()?;
        self.read_file()?;
        remove_if_exists(&self.file)?;
        self.comments.clear();
        Ok(())
    }

    /// Re-reads the file; true if the comments changed on disk. A file
    /// whose identity and metadata are those of the version last read is
    /// not read again.
    pub fn reload(&mut self) -> io::Result<bool> {
        let _lock = self.lock_shared()?;
        if let Some(stamp) = self.stamp
            && fs::metadata(&self.file).is_ok_and(|m| Stamp::of(&m) == stamp)
        {
            return Ok(false);
        }
        self.stamp = None;
        let (comments, stamp) = self.read_stamped()?;
        let changed = comments != self.comments;
        self.comments = comments;
        self.stamp = stamp;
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
        self.comments = comments;
        Ok(r)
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
        Ok(self.read_stamped()?.0)
    }

    /// The file's comments and, once it has settled, its [`Stamp`].
    fn read_stamped(&self) -> io::Result<(Vec<Comment>, Option<Stamp>)> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let mut file = match File::open(&self.file) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
            Err(e) => return Err(e),
        };
        // Stamped before the read: a write during it shows next time.
        let stamp = file.metadata().ok().and_then(|m| Stamp::settled(&m, now));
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
        Ok((comments, stamp))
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
    use std::thread::sleep;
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

    #[test]
    fn reload_skips_only_a_settled_unchanged_file() {
        let batches: Vec<Batch> = (0..6).map(|_| Batch::new()).collect();
        // Just written: read every time.
        let mut fresh = batches[0].open();
        assert_eq!(fresh.stamp, None);
        assert!(!fresh.reload().unwrap());
        assert_eq!(fresh.stamp, None);

        // Past the settle time, which whole seconds round by up to one.
        sleep(Duration::from_secs(SETTLE_SECS as u64 + 1));
        let mut rs: Vec<Review> = batches.iter().map(Batch::open).collect();
        assert!(rs.iter().all(|r| r.stamp.is_some()));

        // Unchanged: not read, so what this handle holds stays.
        rs[0].comments.clear();
        assert!(!rs[0].reload().unwrap());
        assert!(rs[0].comments.is_empty());

        // Another process renames a same-size file over it.
        let tmp = rs[1].file.with_extension("new");
        fs::write(&tmp, edited(&rs[1])).unwrap();
        fs::rename(&tmp, &rs[1].file).unwrap();
        assert!(rs[1].reload().unwrap());
        assert_eq!(bodies(&rs[1]), ["uno", "two"]);

        // A same-size write in place, the modification time put back.
        let mtime = fs::metadata(&rs[2].file).unwrap().modified().unwrap();
        fs::write(&rs[2].file, edited(&rs[2])).unwrap();
        let f = OpenOptions::new().write(true).open(&rs[2].file).unwrap();
        f.set_modified(mtime).unwrap();
        assert!(rs[2].reload().unwrap());
        assert_eq!(bodies(&rs[2]), ["uno", "two"]);

        // Deleted.
        fs::remove_file(&rs[3].file).unwrap();
        assert!(rs[3].reload().unwrap());
        assert!(rs[3].comments().is_empty());

        // Unreadable as a batch: an error every time, comments kept.
        fs::write(&rs[4].file, "{").unwrap();
        assert!(rs[4].reload().is_err());
        assert!(rs[4].reload().is_err());
        assert_eq!(bodies(&rs[4]), ["one", "two"]);

        // A mutation forgets the version read.
        let id = rs[5].comments()[0].id;
        assert!(rs[5].edit(id, "uno").unwrap());
        assert_eq!(rs[5].stamp, None);
    }
}
