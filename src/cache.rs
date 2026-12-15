//! File stamps, and a per-root cache of finished sessions' files.
//!
//! A finished session's files only change through a note, a title or a
//! removal, but reading them costs an open per file, which dominates `list` on
//! a large registry under endpoint-security agents that authorize every open
//! (about 0.1 ms per open on macOS with SentinelOne). `list` therefore keeps
//! the parsed files of finished sessions in `<root>/list-cache.json`, each
//! keyed by the stamps of its four files, and re-reads a session whenever any
//! stamp differs. Stats are cheap; opens are not.

use crate::paths::Babysit;
use crate::session::{Meta, Status};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A file changed this recently may change again without a new ctime
/// (filesystem timestamps are coarse), so its stamp is not trusted yet.
pub(crate) const RACY_MARGIN: Duration = Duration::from_secs(2);

/// Bumped whenever the cache layout changes; other versions are ignored.
const CACHE_VERSION: u32 = 2;

/// Identifies one version of a file. ctime catches in-place edits even when
/// mtime is preserved (users cannot set it); device and inode distinguish
/// replacements (babysit writes status, notes and titles by rename, so each
/// write gets a new inode); size guards an inode reused within one ctime tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
    size: u64,
}

impl FileStamp {
    /// The stamp of `path`, or `None` if it is missing or unreadable.
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            size: meta.size(),
        })
    }

    /// Whether it last changed at least [`RACY_MARGIN`] before `now` (taken
    /// before the stat), so that any later change alters its ctime.
    pub(crate) fn is_stable(&self, now: SystemTime) -> bool {
        let Ok(secs) = u64::try_from(self.ctime) else {
            return false;
        };
        let nanos = u32::try_from(self.ctime_nsec).unwrap_or(0);
        UNIX_EPOCH + Duration::new(secs, nanos) + RACY_MARGIN <= now
    }
}

/// Stamps of a session's `meta.json`, `status.json`, `note` and `title`, in
/// the order of [`session_paths`].
pub(crate) type Stamps = [Option<FileStamp>; 4];

/// Paths of a session's `meta.json`, `status.json`, `note` and `title`.
pub(crate) fn session_paths(bs: &Babysit, id: &str) -> [PathBuf; 4] {
    [
        bs.meta_path(id),
        bs.status_path(id),
        bs.note_path(id),
        bs.title_path(id),
    ]
}

pub(crate) fn session_stamps(bs: &Babysit, id: &str) -> Stamps {
    session_paths(bs, id).map(|path| FileStamp::read(&path))
}

/// The parsed files of a finished session, valid while its stamps match.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Finished {
    pub(crate) stamps: Stamps,
    pub(crate) meta: Meta,
    pub(crate) status: Status,
    pub(crate) note: Option<String>,
    pub(crate) title: Option<String>,
}

impl Finished {
    /// The cacheable form of files read after taking `stamps` (at `now`, or
    /// later): a finished session whose existing files were all read, none of
    /// which changed too recently to trust its stamp. Content read after the
    /// stat is never older than the stamp, and any later change alters a
    /// stamp, so an entry is valid exactly while its stamps match.
    ///
    /// `note` and `title` are `None` when their file could not be read; a
    /// title file that was read but holds no title is `Some(None)`.
    pub(crate) fn new(
        stamps: Stamps,
        now: SystemTime,
        meta: &Meta,
        status: Option<&Status>,
        note: Option<&String>,
        title: Option<Option<&String>>,
    ) -> Option<Self> {
        let status = status.filter(|status| status.state.is_terminal())?;
        let complete = stamps[0].is_some()
            && stamps[1].is_some()
            && (note.is_some() || stamps[2].is_none())
            && (title.is_some() || stamps[3].is_none());
        let stable = stamps.iter().flatten().all(|stamp| stamp.is_stable(now));
        (complete && stable).then(|| Self {
            stamps,
            meta: meta.clone(),
            status: status.clone(),
            note: note.cloned(),
            title: title.flatten().cloned(),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ListCache {
    version: u32,
    sessions: HashMap<String, Finished>,
}

impl ListCache {
    pub(crate) fn new(sessions: HashMap<String, Finished>) -> Self {
        Self {
            version: CACHE_VERSION,
            sessions,
        }
    }

    /// The cache of `bs`, or an empty one if it is missing, unreadable or
    /// from another version.
    pub(crate) fn load(bs: &Babysit) -> Self {
        fs::read(bs.list_cache_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|cache| cache.version == CACHE_VERSION)
            .unwrap_or_default()
    }

    /// The cached files of `id`, if its files still have these stamps.
    pub(crate) fn get(&self, id: &str, stamps: &Stamps) -> Option<&Finished> {
        self.sessions
            .get(id)
            .filter(|finished| finished.stamps == *stamps)
    }

    pub(crate) fn len(&self) -> usize {
        self.sessions.len()
    }

    pub(crate) fn take(&mut self, id: &str) -> Option<Finished> {
        self.sessions.remove(id)
    }

    /// Replace the cache file atomically. Concurrent writers each write a
    /// complete cache to their own temporary file; the last rename wins, and
    /// every entry in either is valid on its own.
    pub(crate) fn save(&self, bs: &Babysit) -> std::io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SAVES: AtomicU64 = AtomicU64::new(0);
        let path = bs.list_cache_path();
        let tmp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            SAVES.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = serde_json::to_vec(self)?;
        // Private (0600) like the session files it copies.
        let result = {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(crate::session::PRIVATE_FILE_MODE)
                .open(&tmp)
                .and_then(|mut file| file.write_all(&bytes))
                .and_then(|()| fs::rename(&tmp, &path))
        };
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}
