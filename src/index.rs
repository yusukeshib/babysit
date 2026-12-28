//! An index of the unfinished and the recently finished sessions, so that
//! finding them does not cost more the more sessions were ever run.
//!
//! - `<root>/live/<id>` is an empty file for every session that has not
//!   recorded a terminal state (a dead one included). It is created before the
//!   session's metadata.
//! - `<root>/finished/<YYYYMMDDHH>` lists, one per line, the sessions whose
//!   terminal state was recorded in that (UTC) hour. A session is added after
//!   its status is written, and only then leaves `live`.
//!
//! So a session is always in at least one of them, and may be in both or, once
//! deleted, still be listed: readers check each session's own files, which
//! remain the truth. [`tidy`] moves an entry in `live` that is finished (its
//! worker was of a version without the index, or died between the two steps).
//!
//! `<root>/finished/complete` says that the sessions from before the index
//! were added. Without it, the first reader adds them.

use crate::Babysit;
use crate::session::{self, Status};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::PathBuf;

/// How often `babysit serve` calls [`tidy`].
#[cfg(feature = "tailnet")]
pub(crate) const TIDY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

const COMPLETE: &str = "complete";

pub(crate) fn live_dir(bs: &Babysit) -> PathBuf {
    bs.root().join("live")
}

fn finished_dir(bs: &Babysit) -> PathBuf {
    bs.root().join("finished")
}

/// The name of the file for sessions that finished at `at`. Names sort by time.
fn hour(at: DateTime<Utc>) -> String {
    at.format("%Y%m%d%H").to_string()
}

fn is_hour(name: &str) -> bool {
    name.len() == 10 && name.bytes().all(|b| b.is_ascii_digit())
}

fn create_dir(dir: &PathBuf) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Record that `id` is not finished. Call before its metadata is written.
pub(crate) fn add_live(bs: &Babysit, id: &str) -> std::io::Result<()> {
    let dir = live_dir(bs);
    create_dir(&dir)?;
    private_append(&dir.join(id)).map(drop)
}

/// Record that `id` finished at `at`. Call after its terminal status is
/// written. On an error the session stays in `live`, where readers find it.
pub(crate) fn finish(bs: &Babysit, id: &str, at: DateTime<Utc>) -> std::io::Result<()> {
    append_finished(bs, &hour(at), std::iter::once(id))?;
    forget_live(bs, id)
}

/// Remove `id` from `live`: it finished, or was deleted.
pub(crate) fn forget_live(bs: &Babysit, id: &str) -> std::io::Result<()> {
    match fs::remove_file(live_dir(bs).join(id)) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // A new session may have taken the id meanwhile. It creates its directory
    // before its entry, so either it adds the entry after the removal above,
    // or its directory is seen here.
    if bs.session_dir(id).is_dir() && finished_at(bs, id).is_none() {
        add_live(bs, id)?;
    }
    Ok(())
}

/// When session `id` finished, if it did.
fn finished_at(bs: &Babysit, id: &str) -> Option<DateTime<Utc>> {
    let status: Status = serde_json::from_slice(&fs::read(bs.status_path(id)).ok()?).ok()?;
    status.state.is_terminal().then_some(status.last_change)
}

/// Correct the entry of one session: move it if it finished, remove it if it
/// was deleted.
pub(crate) fn settle(bs: &Babysit, id: &str) -> std::io::Result<()> {
    match finished_at(bs, id) {
        Some(at) => finish(bs, id, at),
        None if !bs.session_dir(id).is_dir() => forget_live(bs, id),
        None => Ok(()),
    }
}

/// [`settle`] every entry in `live`.
pub(crate) fn tidy(bs: &Babysit) -> Result<()> {
    for id in live(bs)? {
        settle(bs, &id).with_context(|| format!("indexing session {id}"))?;
    }
    Ok(())
}

fn private_append(path: &PathBuf) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(session::PRIVATE_FILE_MODE)
        .open(path)
}

/// Append `ids` in one write. Each line starts with a line break too, so that
/// a line cut short by a full disk does not swallow the next one.
fn append_finished<'a>(
    bs: &Babysit,
    hour: &str,
    ids: impl Iterator<Item = &'a str>,
) -> std::io::Result<()> {
    let dir = finished_dir(bs);
    create_dir(&dir)?;
    let lines: String = ids.flat_map(|id| ["\n", id, "\n"]).collect();
    private_append(&dir.join(hour))?.write_all(lines.as_bytes())
}

/// The names in `dir`, none if it does not exist.
fn names(dir: &PathBuf) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    entries
        .map(|entry| Ok(entry?.file_name()))
        .filter_map(|name: std::io::Result<_>| match name {
            Ok(name) => name.into_string().ok().map(Ok),
            Err(error) => Some(Err(error)),
        })
        .collect::<std::io::Result<_>>()
        .with_context(|| format!("reading {}", dir.display()))
}

/// The unfinished sessions, and a few more: see [`candidates`].
pub(crate) fn live(bs: &Babysit) -> Result<Vec<String>> {
    names(&live_dir(bs))
}

/// The sessions that finished in the hour of `since` or later, possibly
/// repeated or deleted since.
pub(crate) fn finished_since(bs: &Babysit, since: DateTime<Utc>) -> Result<Vec<String>> {
    let dir = finished_dir(bs);
    let first = hour(since);
    let mut ids = Vec::new();
    for name in names(&dir)? {
        if !is_hour(&name) || name < first {
            continue;
        }
        let path = dir.join(&name);
        match fs::read_to_string(&path) {
            Ok(text) => ids.extend(text.lines().filter(|l| !l.is_empty()).map(str::to_owned)),
            // Deleted by a concurrent `prune`.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        }
    }
    Ok(ids)
}

/// Every session that may be unfinished, or have finished at or after `since`,
/// each once. The caller reads their files to decide.
pub(crate) fn candidates(bs: &Babysit, since: DateTime<Utc>) -> Result<Vec<String>> {
    if ensure_complete(bs).is_err() {
        // Such as a read-only root: do without the index.
        return session::list_ids_blocking(bs);
    }
    // `live` first: a session that finishes in between is then in the second.
    let mut ids = live(bs)?;
    ids.extend(finished_since(bs, since)?);
    // Sessions started while the disk is full may be missing from both.
    ids.extend(spilled(bs));
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    Ok(ids)
}

/// The sessions in the spill directory.
pub(crate) fn spilled(bs: &Babysit) -> Vec<String> {
    bs.spill_sessions_dir()
        .and_then(|dir| names(&dir).ok())
        .unwrap_or_default()
}

/// Add the sessions from before the index, unless that was done.
fn ensure_complete(bs: &Babysit) -> Result<()> {
    let complete = finished_dir(bs).join(COMPLETE);
    if complete.exists() || !bs.sessions_dir().exists() {
        return Ok(());
    }
    // One reader does it while the others wait.
    let dir = finished_dir(bs);
    create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock = private_append(&dir.join("lock"))?;
    let _lock = nix::fcntl::Flock::lock(lock, nix::fcntl::FlockArg::LockExclusive)
        .map_err(|(_, error)| error)
        .context("locking the session index")?;
    if complete.exists() {
        return Ok(());
    }
    rebuild(bs)
}

/// Add the sessions missing from the index: all of them at first, later those
/// started by a version without it. Reads the files of only those.
pub(crate) fn rebuild(bs: &Babysit) -> Result<()> {
    let dir = finished_dir(bs);
    create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let known: HashSet<String> = finished_since(bs, DateTime::UNIX_EPOCH)?
        .into_iter()
        .collect();
    let mut unknown = session::list_ids_blocking(bs)?;
    unknown.retain(|id| !known.contains(id));
    let read = session::map_in_parallel(unknown, &|id| (finished_at(bs, &id), id));
    let mut finished: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (at, id) in read {
        match at {
            Some(at) => finished.entry(hour(at)).or_default().push(id),
            None => add_live(bs, &id)?,
        }
    }
    for (hour, ids) in &finished {
        append_finished(bs, hour, ids.iter().map(String::as_str))?;
    }
    private_append(&dir.join(COMPLETE))?;
    // Some finished, or were deleted, meanwhile.
    tidy(bs)
}

/// Delete the hours whose sessions were all deleted. The last two hours stay:
/// workers may still be adding to them.
pub(crate) fn drop_empty_hours(bs: &Babysit) -> Result<()> {
    let dir = finished_dir(bs);
    let recent = hour(Utc::now() - chrono::Duration::hours(1));
    let existing: HashSet<String> = session::list_ids_blocking(bs)?.into_iter().collect();
    for name in names(&dir)? {
        if !is_hour(&name) || name >= recent {
            continue;
        }
        let path = dir.join(&name);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if !text.lines().any(|id| existing.contains(id)) {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Meta, State};

    fn registry(label: &str) -> Babysit {
        Babysit::new(std::env::temp_dir().join(format!(
            "babysit-index-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        )))
    }

    async fn write(bs: &Babysit, id: &str, state: State) {
        let meta = Meta {
            id: id.into(),
            cmd: vec!["true".into()],
            babysit_pid: 1,
            babysit_start: None,
            started_at: Utc::now(),
            namespace: None,
            parent: None,
            cwd: None,
        };
        session::write_meta(bs, &meta).await.unwrap();
        let status = Status {
            state,
            ..Status::starting()
        };
        session::write_status(bs, id, &status).await.unwrap();
    }

    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn tidy_moves_finished_and_drops_deleted_entries() {
        let bs = registry("tidy");
        write(&bs, "running", State::Running).await;
        write(&bs, "done", State::Exited).await;
        assert_eq!(live(&bs).unwrap(), ["running"]);
        // Left by a worker that died between the steps, or without the index.
        add_live(&bs, "done").unwrap();
        fs::remove_dir_all(finished_dir(&bs)).unwrap();
        add_live(&bs, "deleted").unwrap();
        tidy(&bs).unwrap();
        assert_eq!(live(&bs).unwrap(), ["running"]);
        assert_eq!(finished_since(&bs, DateTime::UNIX_EPOCH).unwrap(), ["done"]);
        fs::remove_dir_all(bs.root()).unwrap();
    }

    /// The removal of an entry for a former session of that id does not hide
    /// the one that took the id.
    #[tokio::test]
    async fn an_id_taken_again_stays_live() {
        let bs = registry("reuse");
        write(&bs, "job", State::Running).await;
        forget_live(&bs, "job").unwrap();
        assert_eq!(live(&bs).unwrap(), ["job"]);
        fs::remove_dir_all(bs.root()).unwrap();
    }

    #[tokio::test]
    async fn concurrent_first_readers_all_see_every_session() {
        let bs = registry("first");
        for n in 0..20 {
            let state = if n % 2 == 0 {
                State::Exited
            } else {
                State::Running
            };
            write(&bs, &format!("s{n:02}"), state).await;
        }
        fs::remove_dir_all(live_dir(&bs)).unwrap();
        fs::remove_dir_all(finished_dir(&bs)).unwrap();
        let expected = sorted(session::list_ids_blocking(&bs).unwrap());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let ids = candidates(&bs, DateTime::UNIX_EPOCH).unwrap();
                    assert_eq!(sorted(ids), expected);
                });
            }
        });
        fs::remove_dir_all(bs.root()).unwrap();
    }

    #[tokio::test]
    async fn hours_without_sessions_are_dropped() {
        let bs = registry("hours");
        write(&bs, "kept", State::Exited).await;
        append_finished(&bs, "2020010100", ["kept"].into_iter()).unwrap();
        append_finished(&bs, "2020010101", ["pruned"].into_iter()).unwrap();
        drop_empty_hours(&bs).unwrap();
        assert!(finished_dir(&bs).join("2020010100").exists());
        assert!(!finished_dir(&bs).join("2020010101").exists());
        fs::remove_dir_all(bs.root()).unwrap();
    }
}
