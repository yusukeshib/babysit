//! Sessions that start while the disk is full.
//!
//! A worker that cannot create its session on disk (no space, or over
//! quota) creates it in the spill directory instead, a memory-backed
//! per-user directory (see [`Babysit::spill_dir`]). [`Babysit::session_dir`]
//! finds it there, so every command works on it as usual. Its log there is
//! limited to [`SPILL_LOG_CAP`]; past that, output waits in the worker's
//! memory and then is lost, as for any session on a full disk.
//!
//! Once the disk has room, the session moves to `<root>/sessions/<id>`: its
//! worker tries every [`MOVE_INTERVAL`] while it runs and once when it ends,
//! and `babysit serve` moves finished sessions whose worker is gone. A move
//! copies the files to `<root>/spill-moving/<id>` and renames that into
//! place, so readers see the session either in the spill directory or
//! complete on disk (the disk wins once it is there).

use crate::pane::OutputHub;
use crate::paths::Babysit;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// The most of a spilled session's log kept in the spill directory.
pub const SPILL_LOG_CAP: u64 = 64 << 20;

/// How often a running spilled session tries to move to disk.
pub const MOVE_INTERVAL: Duration = Duration::from_secs(5);

/// Whether `error` (anywhere in its chain) is a full disk or an exceeded
/// quota: the failures the spill directory works around.
pub fn is_storage_full(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(io_storage_full)
    })
}

fn io_storage_full(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == nix::libc::ENOSPC || code == nix::libc::EDQUOT
    ) || matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

/// Whether session `id` is in the spill directory.
pub fn is_spilled(bs: &Babysit, id: &str) -> bool {
    bs.session_dir(id) != bs.disk_session_dir(id)
}

/// Claim session `id` in the spill directory (the worker's claim when the
/// disk refused it): create the directory, private, failing if it exists.
pub async fn claim(bs: &Babysit, id: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let sessions = bs
        .spill_sessions_dir()
        .context("there is no memory-backed directory to start the session in")?;
    let dir = sessions.join(id);
    let bs = bs.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&sessions)
            .with_context(|| format!("creating {}", sessions.display()))?;
        // Another user may have created it first.
        anyhow::ensure!(
            bs.spill_dir().is_some(),
            "the memory-backed directory for sessions is not private to this user"
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("claiming session in {}", dir.display()))
    })
    .await?
}

/// Move spilled session `id` to disk. `hub` is the output hub of a running
/// session (its writer pauses while the log is copied, then continues on
/// disk). Fails, changing nothing, while the disk is still full.
pub async fn move_to_disk(bs: &Babysit, id: &str, hub: Option<Arc<OutputHub>>) -> Result<()> {
    let Some(spill) = bs.spill_session_dir(id) else {
        return Ok(());
    };
    crate::session::ensure_state_dirs(bs).await?;
    let bs = bs.clone();
    let id = id.to_string();
    tokio::task::spawn_blocking(move || move_blocking(&bs, &id, &spill, hub.as_deref())).await?
}

fn move_blocking(bs: &Babysit, id: &str, spill: &Path, hub: Option<&OutputHub>) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let disk = bs.disk_session_dir(id);
    if !spill.is_dir() {
        return Ok(());
    }
    if std::fs::symlink_metadata(&disk).is_err() {
        let moving = bs.root().join("spill-moving");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&moving)
            .with_context(|| format!("creating {}", moving.display()))?;
        let staged = moving.join(id);
        let _ = std::fs::remove_dir_all(&staged);
        // On disk it is found through the index only.
        crate::index::add_live(bs, id).with_context(|| format!("indexing session `{id}`"))?;
        let started = SystemTime::now();
        let relocate = || -> std::io::Result<PathBuf> {
            let copied = std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&staged)
                .and_then(|()| copy_files(spill, &staged, None))
                .and_then(|()| std::fs::rename(&staged, &disk));
            if let Err(error) = copied {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(error);
            }
            Ok(disk.join("output.log"))
        };
        match hub {
            Some(hub) => hub.move_log(relocate),
            None => relocate().map(drop),
        }
        .with_context(|| format!("moving session `{id}` to {}", disk.display()))?;
        // Files changed in the spill directory while it was copied (a title
        // or note set meanwhile) win over their copies, unless changed on
        // disk since. Timestamps may be as coarse as a second.
        let since = started
            .checked_sub(Duration::from_secs(2))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        copy_files(spill, &disk, Some(since))
            .with_context(|| format!("moving session `{id}` to {}", disk.display()))?;
    }
    // On disk (now, or by an earlier move that did not finish removing it).
    std::fs::remove_dir_all(spill).with_context(|| format!("removing {}", spill.display()))?;
    let _ = crate::index::settle(bs, id);
    Ok(())
}

/// Copy the files of `from` to `to`, each written to a temporary file and
/// renamed into place. `since`: only files modified at or after it and not
/// older than their copy in `to`, and not the log files (the writer has
/// them). `output.log`'s holes stay holes.
fn copy_files(from: &Path, to: &Path, since: Option<SystemTime>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        let name = entry.file_name();
        let is_log = name.to_str().is_some_and(|n| n.starts_with("output."));
        if let Some(since) = since
            && (is_log || metadata.modified()? < since)
        {
            continue;
        }
        let target = to.join(&name);
        if since.is_some()
            && let Ok(existing) = std::fs::metadata(&target)
            && existing.modified()? > metadata.modified()?
        {
            continue;
        }
        if name == "output.log" {
            copy_sparse(&entry.path(), &target)?;
        } else {
            let mut temp = target.clone().into_os_string();
            temp.push(".moving");
            std::fs::copy(entry.path(), &temp)?;
            std::fs::rename(&temp, &target)?;
        }
    }
    Ok(())
}

/// Copy a log, leaving its lost ranges (listed beside it) as holes instead
/// of writing them out.
fn copy_sparse(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt as _;
    let gaps = crate::rawlog::read_gaps(from)?;
    let mut src = std::fs::File::open(from)?;
    let len = src.metadata()?.len();
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(crate::session::PRIVATE_FILE_MODE)
        .open(to)?;
    let mut at = 0;
    for (start, end) in gaps.iter().copied().chain([(len, len)]) {
        let (start, end) = (start.min(len), end.min(len));
        if start > at {
            src.seek(SeekFrom::Start(at))?;
            dst.seek(SeekFrom::Start(at))?;
            std::io::copy(&mut (&mut src).take(start - at), &mut dst)?;
        }
        at = at.max(end);
    }
    dst.set_len(len)
}

/// Move the finished sessions in the spill directory whose worker is gone
/// to disk (`babysit serve` calls this periodically). Best effort.
pub async fn move_finished(bs: &Babysit) {
    let Some(dir) = bs.spill_sessions_dir() else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        // Without metadata the worker may still be starting.
        let Ok(meta) = crate::session::read_meta(bs, &id).await else {
            continue;
        };
        if crate::session::is_worker_alive(&meta) {
            continue;
        }
        let _ = move_to_disk(bs, &id, None).await;
    }
}

/// Moves a running spilled session to disk once the disk has room: tries
/// every [`MOVE_INTERVAL`], and around the end of the session (see
/// [`before_finish`](Self::before_finish) and
/// [`after_finish`](Self::after_finish)). One move at a time.
pub struct Mover {
    bs: Babysit,
    id: String,
    hub: Arc<OutputHub>,
    /// Held by a move; `true` once the session is ending, which stops the
    /// periodic moves (an aborted move would go on in the blocking pool).
    lock: Arc<tokio::sync::Mutex<bool>>,
}

impl Mover {
    /// Start moving session `id`, if it is spilled. Limits its log in the
    /// spill directory to [`SPILL_LOG_CAP`]: call before the log is
    /// configured.
    pub fn start(bs: &Babysit, id: &str, hub: &Arc<OutputHub>) -> Option<Self> {
        if !is_spilled(bs, id) {
            return None;
        }
        hub.set_log_limit(Some(SPILL_LOG_CAP));
        let lock = Arc::new(tokio::sync::Mutex::new(false));
        tokio::spawn({
            let (bs, id, hub, lock) = (bs.clone(), id.to_string(), hub.clone(), lock.clone());
            async move {
                loop {
                    tokio::time::sleep(MOVE_INTERVAL).await;
                    let ending = lock.lock().await;
                    if *ending || !is_spilled(&bs, &id) {
                        return;
                    }
                    let _ = move_to_disk(&bs, &id, Some(hub.clone())).await;
                }
            }
        });
        Some(Self {
            bs: bs.clone(),
            id: id.to_string(),
            hub: hub.clone(),
            lock,
        })
    }

    /// Before the log is finished: move if the disk has room, else lift the
    /// log's limit, so the output still in memory goes to the spill
    /// directory instead of being lost when the worker exits.
    pub async fn before_finish(&self) {
        let mut ending = self.lock.lock().await;
        *ending = true;
        if is_spilled(&self.bs, &self.id)
            && move_to_disk(&self.bs, &self.id, Some(self.hub.clone()))
                .await
                .is_err()
        {
            self.hub.set_log_limit(None);
        }
    }

    /// After the terminal state: one more try, so a session the disk has
    /// room for does not wait for `babysit serve` to move it.
    pub async fn after_finish(&self) {
        let _moving = self.lock.lock().await;
        if is_spilled(&self.bs, &self.id) {
            let _ = move_to_disk(&self.bs, &self.id, None).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{self, Meta};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A state root and a spill directory, removed on drop.
    struct Dirs {
        base: PathBuf,
        bs: Babysit,
    }

    impl Dirs {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let base = std::env::temp_dir().join(format!(
                "babysit-spill-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            let bs = Babysit::new(base.join("root")).with_spill_dir(Some(base.join("spill")));
            Self { base, bs }
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn meta(id: &str, alive: bool) -> Meta {
        let pid = if alive {
            std::process::id()
        } else {
            0x7fff_fff0
        };
        Meta {
            id: id.into(),
            cmd: vec!["true".into()],
            babysit_pid: pid,
            babysit_start: session::process_start_time(pid),
            started_at: chrono::Utc::now(),
            namespace: None,
            parent: None,
            cwd: None,
        }
    }

    #[test]
    fn storage_full_errors_are_recognized_through_context() {
        let full = anyhow::Error::new(std::io::Error::from_raw_os_error(nix::libc::ENOSPC))
            .context("writing meta");
        assert!(is_storage_full(&full));
        let quota = anyhow::Error::new(std::io::Error::from_raw_os_error(nix::libc::EDQUOT));
        assert!(is_storage_full(&quota));
        let denied = anyhow::Error::new(std::io::Error::from_raw_os_error(nix::libc::EACCES));
        assert!(!is_storage_full(&denied));
    }

    /// A spilled session is found in the spill directory, by path and by
    /// listing; once it is on disk, the disk wins.
    #[tokio::test]
    async fn a_spilled_session_is_found_until_it_is_on_disk() {
        let d = Dirs::new();
        let bs = &d.bs;
        assert_eq!(bs.session_dir("s"), bs.disk_session_dir("s"));
        claim(bs, "s").await.unwrap();
        assert!(is_spilled(bs, "s"));
        assert_eq!(bs.session_dir("s"), bs.spill_session_dir("s").unwrap());
        session::write_meta(bs, &meta("s", true)).await.unwrap();
        assert_eq!(session::read_meta(bs, "s").await.unwrap().id, "s");
        assert_eq!(session::list_ids(bs).await.unwrap(), vec!["s".to_string()]);
        // Claiming the same id again fails.
        assert!(claim(bs, "s").await.is_err());

        // On disk too (a move that has not removed the spill copy yet): the
        // disk wins and the session is listed once.
        session::ensure_state_dirs(bs).await.unwrap();
        std::fs::create_dir(bs.disk_session_dir("s")).unwrap();
        assert!(!is_spilled(bs, "s"));
        assert_eq!(session::list_ids(bs).await.unwrap(), vec!["s".to_string()]);
    }

    /// Without a spill directory, claiming there fails and nothing is
    /// listed from it.
    #[tokio::test]
    async fn without_a_spill_directory_there_is_no_spill() {
        let d = Dirs::new();
        let bs = d.bs.clone().with_spill_dir(None);
        assert!(claim(&bs, "s").await.is_err());
        assert!(!is_spilled(&bs, "s"));
        assert!(session::list_ids(&bs).await.unwrap().is_empty());
    }

    /// A finished spilled session moves to disk with all its files; its
    /// log's lost ranges stay holes and the spill copy is removed.
    #[tokio::test]
    async fn a_finished_session_moves_to_disk() {
        let d = Dirs::new();
        let bs = &d.bs;
        session::ensure_state_dirs(bs).await.unwrap();
        claim(bs, "s").await.unwrap();
        session::write_meta(bs, &meta("s", false)).await.unwrap();
        session::write_title(bs, "s", "moving").await.unwrap();
        let log = bs.output_log_path("s");
        let mut bytes = b"abc".to_vec();
        bytes.extend([0u8; 1000]);
        bytes.extend(b"xyz");
        std::fs::write(&log, &bytes).unwrap();
        std::fs::write(crate::rawlog::gaps_path(&log), "[3,1003]\n").unwrap();

        move_finished(bs).await;
        assert!(!is_spilled(bs, "s"));
        assert!(!bs.spill_session_dir("s").unwrap().exists());
        let dir = bs.disk_session_dir("s");
        assert_eq!(std::fs::read(dir.join("output.log")).unwrap(), bytes);
        assert_eq!(
            std::fs::read_to_string(dir.join("title")).unwrap().trim(),
            "moving"
        );
        assert_eq!(session::read_meta(bs, "s").await.unwrap().id, "s");
        assert!(!bs.root().join("spill-moving").join("s").exists());
    }

    /// `move_finished` leaves sessions whose worker runs (it moves them
    /// itself) and those still starting (no metadata yet).
    #[tokio::test]
    async fn live_and_starting_sessions_are_left_to_their_worker() {
        let d = Dirs::new();
        let bs = &d.bs;
        claim(bs, "live").await.unwrap();
        session::write_meta(bs, &meta("live", true)).await.unwrap();
        claim(bs, "starting").await.unwrap();
        move_finished(bs).await;
        assert!(is_spilled(bs, "live"));
        assert!(is_spilled(bs, "starting"));
    }

    /// A running session's log moves with it: the writer, stopped at the
    /// spill limit, continues on disk with every byte in place.
    #[tokio::test]
    async fn a_running_session_moves_its_log() {
        let d = Dirs::new();
        let bs = &d.bs;
        claim(bs, "s").await.unwrap();
        session::write_meta(bs, &meta("s", true)).await.unwrap();
        let hub = OutputHub::new();
        hub.set_log_limit(Some(4));
        hub.configure_log(&bs.output_log_path("s")).unwrap();
        hub.broadcast(b"abcdef");
        hub.settle_for_test();
        assert_eq!(std::fs::read(bs.output_log_path("s")).unwrap(), b"abcd");
        assert!(hub.capture_problem().is_some_and(|p| p.failing.is_some()));

        move_to_disk(bs, "s", Some(hub.clone())).await.unwrap();
        assert!(!is_spilled(bs, "s"));
        // The writer goes on a moment later. Until then the failed write
        // still counts, and `settle_for_test` would not wait.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while hub.capture_problem().is_some() {
            assert!(std::time::Instant::now() < deadline, "still not writing");
            std::thread::sleep(Duration::from_millis(2));
        }
        hub.broadcast(b"gh");
        hub.settle_for_test();
        assert_eq!(std::fs::read(bs.output_log_path("s")).unwrap(), b"abcdefgh");
        assert!(hub.capture_problem().is_none());
        assert_eq!(
            bs.output_log_path("s"),
            bs.disk_session_dir("s").join("output.log")
        );
    }

    /// Files changed in the spill directory after the copy started win;
    /// the log files are the writer's.
    #[test]
    fn a_second_pass_copies_only_newer_files() {
        let d = Dirs::new();
        let (from, to) = (d.base.join("from"), d.base.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("title"), "old").unwrap();
        std::fs::write(from.join("output.log"), "log").unwrap();
        let since = SystemTime::now() + Duration::from_secs(3600);
        copy_files(&from, &to, Some(since)).unwrap();
        assert!(!to.join("title").exists());
        copy_files(&from, &to, Some(SystemTime::UNIX_EPOCH)).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("title")).unwrap(), "old");
        assert!(!to.join("output.log").exists());
    }
}
