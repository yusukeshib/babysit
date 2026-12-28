//! Machine-readable registry observation over a single local or SSH connection.

use crate::cache::{FileStamp, ListCache, Stamps, session_paths};
use crate::session::{self, Activity, Marked, Meta, NamespaceFilter, Status};
use crate::watch::{DirEvent, DirWatch};
use crate::{Babysit, SessionInfo, run};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::DirEntryExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const EVENTS_PROTOCOL: u32 = 1;

#[derive(Deserialize)]
pub(crate) struct SyncRequest {
    pub(crate) sync: u64,
}

impl Babysit {
    /// Stream the sessions matching `filter`. With `recent` (an age such as
    /// `1d`), only sessions [recent](session::is_recent) within it are
    /// reported, in the snapshot and later; a session once reported stays
    /// reported. With `cmd_max`, every reported session carries a
    /// [shortened](session::truncate_cmd) `cmd`.
    pub async fn events(
        &self,
        filter: &NamespaceFilter,
        recent: Option<&str>,
        cmd_max: Option<usize>,
        interval: &str,
    ) -> Result<()> {
        let period = run::parse_interval(interval)?;
        let recent = recent.map(session::parse_age).transpose()?;
        let mut input = BufReader::new(tokio::io::stdin()).lines();
        let mut output = tokio::io::stdout();
        emit(&mut output, json!({"type": "hello", "protocol": EVENTS_PROTOCOL, "version": env!("CARGO_PKG_VERSION")})).await?;

        // serve keeps every session in memory, so its answer does not take
        // longer the more finished sessions there are.
        #[cfg(feature = "tailnet")]
        if period >= crate::feed::SCAN_INTERVAL {
            let request = crate::feed::EventsRequest::new(filter, recent, cmd_max, period);
            if let Ok(stream) = crate::feed::subscribe(self, request).await {
                return crate::feed::relay(stream, &mut input, &mut output).await;
            }
        }

        let (mut registry, sessions, _) = Registry::new(filter.clone())
            .recent(recent)
            .scan(self, true)
            .await?;
        let sessions: Vec<SessionInfo> = sessions
            .into_iter()
            .map(|session| {
                let mut session = Arc::unwrap_or_clone(session);
                session.truncate_cmd(cmd_max);
                session
            })
            .collect();
        emit(
            &mut output,
            json!({"type": "snapshot", "sessions": sessions}),
        )
        .await?;
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A stream outlives upgrades; once babysit is replaced on disk, end it
        // so the client reconnects to the new version (and its new fields).
        let exe = crate::exe::ExeWatch::new();
        loop {
            let sync = tokio::select! {
                _ = ticker.tick() => {
                    if exe.replaced() {
                        return Ok(());
                    }
                    None
                }
                line = input.next_line() => {
                    let Some(line) = line? else { return Ok(()); };
                    match serde_json::from_str::<SyncRequest>(&line) {
                        Ok(request) => Some(request.sync),
                        Err(error) => {
                            emit(&mut output, json!({"type": "error", "message": error.to_string()})).await?;
                            continue;
                        }
                    }
                }
            };
            // A scan that starts after the request, so that `synced` covers
            // every change babysit made before it.
            let (next, changed, removed) = registry.scan(self, sync.is_some()).await?;
            registry = next;
            for session in changed {
                let mut session = Arc::unwrap_or_clone(session);
                session.truncate_cmd(cmd_max);
                emit(&mut output, json!({"type": "changed", "session": session})).await?;
            }
            for id in removed {
                emit(&mut output, json!({"type": "removed", "id": id})).await?;
            }
            if let Some(sync) = sync {
                emit(&mut output, json!({"type": "synced", "sync": sync})).await?;
            }
        }
    }
}

/// How often a stream re-checks every session's file stamps even without a
/// sign of change. This bounds how long a change by a writer that does not
/// rewrite the registry marker (an older babysit, a manual edit) stays unseen
/// by a stream that is not asked to sync.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Cached sessions matching `filter`, scanned at a cost proportional to the
/// live sessions in scope, not to every session directory:
/// - A finished session (terminal state, files read successfully) is settled.
///   Its files only change through a note, a title or a removal, so a scan
///   skips it without any syscall. A note, title or parent names the session
///   in the registry marker ([`session::mark_session_changed`]), and the next
///   scan re-checks that session's file stamps. A removal
///   ([`session::mark_registry_removed`]) and a periodic sweep re-check every
///   settled session's. A sync request does not: with a long history that
///   takes a second of CPU, and clients sync often.
/// - The sessions directory is listed only when a session was added or
///   removed: as reported by a kernel watch ([`DirWatch`]), or else when the
///   directory's stamp changed or is too recent to trust. A directory
///   replaced under the same id shows as a new inode in the listing.
/// - Live sessions are checked every scan: their file stamps (the activity
///   file's included, which `babysit activity` writes without marking the
///   registry), and whether the owner died without updating status.json.
///
/// A session's namespace is fixed in its metadata, so a session outside
/// `filter` is remembered by its directory and inode and not re-read. Only a
/// replacement that reuses both can hide behind that, and a replacement
/// changes the sessions directory first. So out-of-scope sessions' metadata is
/// re-checked only after removals ([`session::mark_registry_removed`]), by a
/// sync request if the directory changed since the last such check, and by
/// the periodic sweep.
///
/// With a `recent` window, sessions in scope that are neither unfinished nor
/// changed within it are tracked like the others but not reported: the
/// snapshot and later changes leave them out until they become recent. A
/// reported session stays reported after it ages out, so the client keeps
/// getting its changes and its removal.
pub(crate) struct Registry {
    sessions: HashMap<String, CachedSession>,
    /// Sessions outside `filter`.
    excluded: HashMap<String, Excluded>,
    /// Directories without readable metadata yet, retried every scan.
    pending: HashMap<String, Pending>,
    filter: NamespaceFilter,
    /// Report only sessions recent within this window (see
    /// [`session::is_recent`]).
    recent: Option<chrono::Duration>,
    /// Start of the `recent` window, as of the current scan.
    cutoff: Option<DateTime<Utc>>,
    /// Watch on the sessions directory, while one could be set up.
    watch: Option<DirWatch>,
    /// Without a watch: the stamp of the sessions directory at the last
    /// scan, once it is old enough that any later change alters it.
    listing: Option<FileStamp>,
    /// Whether the sessions directory may have changed since out-of-scope
    /// sessions were last re-checked.
    excluded_stale: bool,
    /// Contents of the registry marker at the last scan.
    marker: Option<Vec<u8>>,
    /// Contents of the removal marker at the last scan.
    removal: Option<Vec<u8>>,
    /// When every session's stamps were last checked (`None` before the
    /// first scan).
    swept_at: Option<Instant>,
    /// Incremented per scan; entries not seen in a listing were removed.
    generation: u64,
    /// `list`'s cache of finished sessions, during the first scan.
    seed: Option<ListCache>,
    /// Checks a worker's pid and start time ([`session::worker_alive`]);
    /// replaced in tests to finish a session at the moment of the check.
    probe: fn(u32, Option<u64>) -> bool,
    counters: Counters,
}

/// Filesystem work done by scans, for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
struct Counters {
    listings: u64,
    stats: u64,
    reads: u64,
}

struct CachedSession {
    /// Inode of the session directory.
    dir: u64,
    files: Stamps,
    /// Shared with the rows serve keeps (see `feed`).
    info: Arc<SessionInfo>,
    last_change: DateTime<Utc>,
    /// The worker of an unfinished session: its pid and, if recorded, its
    /// start time (see [`session::is_worker_alive`]).
    owner: Option<(u32, Option<u64>)>,
    /// The stored activity, and the stamp of its file when it was read. Only
    /// a session with an owner (unfinished) reads or checks it: a finished
    /// one never reports an activity.
    activity: Option<Activity>,
    activity_stamp: Option<FileStamp>,
    cacheable: bool,
    /// Whether the client was told about it (in the snapshot or a change).
    reported: bool,
    seen: u64,
}

impl CachedSession {
    /// A finished session whose files were all read: nothing left to watch
    /// but notes, titles and removals.
    fn settled(&self) -> bool {
        self.cacheable && self.owner.is_none()
    }
}

struct Excluded {
    dir: u64,
    meta: FileStamp,
    seen: u64,
}

struct Pending {
    dir: u64,
    seen: u64,
}

fn stamp(counters: &mut Counters, path: &Path) -> Option<FileStamp> {
    counters.stats += 1;
    FileStamp::read(path)
}

fn read_file(counters: &mut Counters, path: &Path) -> Option<Vec<u8>> {
    counters.reads += 1;
    fs::read(path).ok()
}

fn read_json<T: serde::de::DeserializeOwned>(counters: &mut Counters, path: &Path) -> Option<T> {
    serde_json::from_slice(&read_file(counters, path)?).ok()
}

/// The sessions directory's stamp, and whether it is old enough to trust:
/// any change after this call then gets a different ctime.
fn listing_stamp(dir: &Path) -> Option<(FileStamp, bool)> {
    let now = SystemTime::now();
    let stamp = FileStamp::read(dir)?;
    Some((stamp, stamp.is_stable(now)))
}

#[derive(Default)]
struct Changes {
    changed: Vec<(DateTime<Utc>, Arc<SessionInfo>)>,
    removed: Vec<String>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new(NamespaceFilter::All)
    }
}

impl Registry {
    fn new(filter: NamespaceFilter) -> Self {
        Self {
            sessions: HashMap::new(),
            excluded: HashMap::new(),
            pending: HashMap::new(),
            filter,
            recent: None,
            cutoff: None,
            watch: None,
            listing: None,
            excluded_stale: true,
            marker: None,
            removal: None,
            swept_at: None,
            generation: 0,
            seed: None,
            probe: session::worker_alive,
            counters: Counters::default(),
        }
    }

    /// Report only sessions recent within `window`, if given.
    fn recent(mut self, window: Option<chrono::Duration>) -> Self {
        self.recent = window;
        self
    }

    /// Whether a session is recent as of this scan; `finished` when its
    /// recorded state is terminal.
    fn is_recent(&self, finished: bool, last_change: DateTime<Utc>) -> bool {
        !finished || self.cutoff.is_none_or(|cutoff| last_change >= cutoff)
    }

    /// Bring the registry up to date with every change babysit made before the
    /// call. `sync` also re-checks out-of-scope sessions if the directory
    /// changed since they were last checked.
    pub(crate) async fn scan(
        self,
        bs: &Babysit,
        sync: bool,
    ) -> Result<(Self, Vec<Arc<SessionInfo>>, Vec<String>)> {
        // Batch filesystem work instead of dispatching each operation to the
        // blocking pool separately.
        let bs = bs.clone();
        tokio::task::spawn_blocking(move || self.scan_disk(&bs, sync)).await?
    }

    fn scan_disk(
        mut self,
        bs: &Babysit,
        sync: bool,
    ) -> Result<(Self, Vec<Arc<SessionInfo>>, Vec<String>)> {
        self.generation += 1;
        self.cutoff = self.recent.map(|window| Utc::now() - window);
        // Read the markers before any session: a note written after this
        // read changes the marker again, so the next scan sees it.
        let marker = session::read_marker(bs, &bs.registry_marker_path());
        let removal = session::read_marker(bs, &bs.registry_removal_marker_path());
        let periodic = self
            .swept_at
            .is_none_or(|at| at.elapsed() >= SWEEP_INTERVAL);
        let marked = session::marked_since(self.marker.as_deref(), marker.as_deref());
        let removed = removal != self.removal;
        self.marker = marker;
        self.removal = removal;
        if periodic {
            self.swept_at = Some(Instant::now());
        }
        // Poll the directory before listing it, so a change during the
        // listing shows next scan.
        let dir = bs.sessions_dir();
        // Sessions in the spill directory (started while the disk was full)
        // are rare and short-lived there: list it every scan while it has any.
        let spilled = bs
            .spill_sessions_dir()
            .and_then(|spill| fs::read_dir(spill).ok())
            .is_some_and(|mut entries| entries.next().is_some());
        let dir_changed = self.directory_changed(&dir) | spilled;
        self.excluded_stale |= dir_changed;
        let verify_excluded = periodic || removed || (sync && self.excluded_stale);
        let verify_settled = if periodic || removed {
            Marked::All
        } else {
            marked
        };
        if verify_excluded {
            self.excluded_stale = false;
        }

        // Only the first scan reads every session; seed it from `list`'s cache.
        self.seed = (self.generation == 1).then(|| ListCache::load(bs));
        let mut changes = Changes::default();
        if !dir_changed && !verify_excluded {
            // No session was added or removed: only sessions in scope that
            // are live (or all of them, when re-checking) and directories
            // still missing metadata can change.
            let ids: Vec<(String, u64)> = self
                .sessions
                .iter()
                .filter(|(id, session)| !session.settled() || verify_settled.contains(id))
                .map(|(id, session)| (id.clone(), session.dir))
                .chain(self.pending.iter().map(|(id, dir)| (id.clone(), dir.dir)))
                .collect();
            for (id, dir) in ids {
                self.observe(bs, id, dir, &verify_settled, false, &mut changes);
            }
        } else {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => Some(entries),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reading registry {}", dir.display()));
                }
            };
            self.counters.listings += 1;
            let mut on_disk = std::collections::HashSet::new();
            let disk_entries = entries.into_iter().flatten().map(|entry| (entry, false));
            let spill_entries = bs
                .spill_sessions_dir()
                .and_then(|spill| fs::read_dir(spill).ok())
                .into_iter()
                .flatten()
                .map(|entry| (entry, true));
            for (entry, spill) in disk_entries.chain(spill_entries) {
                // The spill directory is a fallback: its errors never fail
                // a scan.
                let is_dir = match entry.and_then(|entry| Ok((entry.file_type()?.is_dir(), entry)))
                {
                    Ok((is_dir, entry)) => is_dir.then_some(entry),
                    Err(_) if spill => None,
                    Err(error) => return Err(error.into()),
                };
                let Some(entry) = is_dir else {
                    continue;
                };
                let Ok(id) = entry.file_name().into_string() else {
                    continue;
                };
                // A session on disk wins over its spill copy (moving).
                if spill && on_disk.contains(&id) {
                    continue;
                }
                if !spill {
                    on_disk.insert(id.clone());
                }
                self.observe(
                    bs,
                    id,
                    entry.ino(),
                    &verify_settled,
                    verify_excluded,
                    &mut changes,
                );
            }
            let generation = self.generation;
            self.sessions.retain(|id, session| {
                let present = session.seen == generation;
                if !present && session.reported {
                    changes.removed.push(id.clone());
                }
                present
            });
            self.excluded
                .retain(|_, excluded| excluded.seen == generation);
            self.pending.retain(|_, pending| pending.seen == generation);
        }
        self.seed = None;
        let Changes {
            mut changed,
            removed,
        } = changes;
        changed.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
        Ok((
            self,
            changed.into_iter().map(|(_, info)| info).collect(),
            removed,
        ))
    }

    /// Whether a session may have been added to or removed from `dir` since
    /// the previous scan.
    fn directory_changed(&mut self, dir: &Path) -> bool {
        match self.watch.as_mut().map(DirWatch::poll) {
            Some(DirEvent::Unchanged) => return false,
            Some(DirEvent::Changed) => return true,
            Some(DirEvent::Lost) => {
                self.watch = None;
                self.listing = None;
                return true;
            }
            None => {}
        }
        // Watch before the listing that follows, so that any change after it
        // is reported.
        if let Some(watch) = DirWatch::new(dir) {
            self.watch = Some(watch);
            return true;
        }
        let listing = listing_stamp(dir);
        let unchanged = listing.is_some_and(|(stamp, _)| self.listing == Some(stamp));
        self.listing = listing.and_then(|(stamp, trusted)| trusted.then_some(stamp));
        !unchanged
    }

    /// Bring one session directory up to date. `dir` is its inode;
    /// `verify_settled` names the settled sessions whose stamps to re-check, and
    /// `verify_excluded` the metadata of out-of-scope ones.
    fn observe(
        &mut self,
        bs: &Babysit,
        id: String,
        dir: u64,
        verify_settled: &Marked,
        verify_excluded: bool,
        changes: &mut Changes,
    ) {
        let generation = self.generation;
        if let Some(excluded) = self.excluded.get_mut(&id) {
            if excluded.dir == dir
                && (!verify_excluded
                    || stamp(&mut self.counters, &bs.meta_path(&id)) == Some(excluded.meta))
            {
                excluded.seen = generation;
                return;
            }
            self.excluded.remove(&id);
        }
        if let Some(old) = self.sessions.get_mut(&id)
            && old.dir == dir
            && old.settled()
            && !verify_settled.contains(&id)
        {
            old.seen = generation;
            return;
        }

        let paths = session_paths(bs, &id);
        let mut files = paths.each_ref().map(|path| stamp(&mut self.counters, path));
        if let Some(old) = self.sessions.get_mut(&id)
            && old.dir == dir
            && old.files == files
            && old.cacheable
        {
            // The worker can die without updating status.json. Only an
            // unfinished session has an owner, and is therefore recent.
            let probe = self.probe;
            let alive = old.owner.is_some_and(|(pid, start)| probe(pid, start));
            // A worker records its terminal status and then exits, possibly
            // after the stamps above were taken: a status stamped again after
            // the probe that changed since is read again below (probe, then
            // read, see `session::owner_alive`) instead of reporting the
            // session dead.
            let mut raced = false;
            if old.info.alive && !alive {
                let status = stamp(&mut self.counters, &paths[1]);
                raced = status != files[1];
                // Taken before the read below, like the others.
                files[1] = status;
            }
            if !raced {
                let mut changed = old.info.alive != alive;
                // Its program reports its activity without marking the
                // registry.
                if old.owner.is_some() {
                    let path = bs.activity_path(&id);
                    let activity_stamp = stamp(&mut self.counters, &path);
                    if activity_stamp != old.activity_stamp {
                        (old.activity, old.activity_stamp) =
                            read_activity(&mut self.counters, &path, activity_stamp);
                        changed |= old.info.activity != session::live_activity(old.activity, alive);
                    }
                }
                if changed {
                    Arc::make_mut(&mut old.info).set_alive(alive, old.activity);
                    old.reported = true;
                    changes.changed.push((old.last_change, old.info.clone()));
                }
                old.seen = generation;
                return;
            }
        }

        let previous = self.sessions.remove(&id);
        self.pending.remove(&id);
        // A finished session `list` cached with these stamps needs no reads.
        let cached = previous
            .is_none()
            .then(|| self.seed.as_ref()?.get(&id, &files))
            .flatten()
            .map(|hit| {
                let rest = (
                    Some(hit.status.clone()),
                    Some(hit.note.clone()),
                    Some(hit.title.clone()),
                );
                (hit.meta.clone(), rest)
            });
        let (meta, rest) = match cached {
            Some((meta, rest)) => (Some(meta), Some(rest)),
            None => (read_json::<Meta>(&mut self.counters, &paths[0]), None),
        };
        let in_scope = meta
            .as_ref()
            .is_some_and(|meta| self.filter.matches(meta.namespace.as_deref()));
        if !in_scope {
            // Unreadable, or out of scope (possibly a replacement that reused
            // an id from a matching session).
            if let Some(old) = previous
                && old.reported
            {
                changes.removed.push(old.info.id.clone());
            }
            match (meta, files[0]) {
                // Stamp taken before the read: a concurrent rewrite only
                // causes one extra read at the next sweep.
                (Some(_), Some(meta)) => {
                    self.excluded.insert(
                        id,
                        Excluded {
                            dir,
                            meta,
                            seen: generation,
                        },
                    );
                }
                _ => {
                    self.pending.insert(
                        id,
                        Pending {
                            dir,
                            seen: generation,
                        },
                    );
                }
            }
            return;
        }
        let meta = meta.expect("in-scope metadata was read");
        // The worker is probed before its status is read, so a non-terminal
        // status read after a failed probe is final (see
        // `session::owner_alive`). A cached session is finished, so it has no
        // worker to probe.
        let worker_alive = rest.is_none() && (self.probe)(meta.babysit_pid, meta.babysit_start);
        // Each file is `None` when it could not be read. The note and the
        // title are optional files: a missing one reads as `None` too, and a
        // title file without a title as `Some(None)`.
        let (status, note, title) = rest.unwrap_or_else(|| {
            (
                read_json::<Status>(&mut self.counters, &paths[1]),
                read_file(&mut self.counters, &paths[2])
                    .map(|bytes| Some(session::note_text(&bytes))),
                read_file(&mut self.counters, &paths[3])
                    .map(|bytes| session::title_from_bytes(&bytes)),
            )
        });
        // Retry failed reads of files that exist (e.g. a concurrent write).
        let cacheable = (status.is_some() || files[1].is_none())
            && (note.is_some() || files[2].is_none())
            && (title.is_some() || files[3].is_none());
        let (note, title) = (note.flatten(), title.flatten());
        let status = status.unwrap_or(Status {
            last_change: meta.started_at,
            ..Status::starting()
        });
        let owner = (!status.state.is_terminal()).then_some((meta.babysit_pid, meta.babysit_start));
        let (activity, activity_stamp) = if owner.is_some() {
            let path = bs.activity_path(&id);
            let activity_stamp = stamp(&mut self.counters, &path);
            read_activity(&mut self.counters, &path, activity_stamp)
        } else {
            (None, None)
        };
        let last_change = status.last_change;
        let recent = self.is_recent(status.state.is_terminal(), last_change);
        let info = Arc::new(SessionInfo::from_parts(
            meta,
            status,
            worker_alive,
            note,
            title,
            activity,
        ));
        let was_reported = previous.as_ref().is_some_and(|old| old.reported);
        let reported = was_reported || recent;
        if reported && (!was_reported || previous.as_ref().is_none_or(|old| old.info != info)) {
            changes.changed.push((last_change, info.clone()));
        }
        self.sessions.insert(
            id,
            CachedSession {
                dir,
                files,
                info,
                last_change,
                owner,
                activity,
                activity_stamp,
                cacheable,
                reported,
                seen: generation,
            },
        );
    }
}

/// The activity stored at `path`, whose stamp (taken before this call) is
/// `stamp`, and the stamp to remember: none after a failed read of an existing
/// file, so that the next scan retries it.
fn read_activity(
    counters: &mut Counters,
    path: &Path,
    stamp: Option<FileStamp>,
) -> (Option<Activity>, Option<FileStamp>) {
    if stamp.is_none() {
        return (None, None);
    }
    match read_file(counters, path) {
        Some(bytes) => (Activity::from_bytes(&bytes), stamp),
        None => (None, None),
    }
}

pub(crate) async fn emit(
    output: &mut (impl AsyncWrite + Unpin),
    event: serde_json::Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(&event)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registry_observes_changes_to_cached_sessions() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "babysit-registry-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap(),
        ));
        let bs = Babysit::new(&root);
        let id = "sample";
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        let meta = Meta {
            id: id.into(),
            cmd: vec!["first".into()],
            babysit_pid: owner.id(),
            babysit_start: None,
            started_at: Utc::now(),
            namespace: None,
            parent: None,
            cwd: None,
        };
        session::write_meta(&bs, &meta).await?;
        let mut status = Status::starting();
        status.state = session::State::Running;
        session::write_status(&bs, id, &status).await?;
        let (registry, snapshot, _) = Registry::default().scan(&bs, false).await?;
        owner.kill()?;
        owner.wait()?;
        assert!(snapshot[0].alive);
        assert_eq!(snapshot[0].status, "running");
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(changed.len(), 1);
        assert!(!changed[0].alive);
        assert_eq!(changed[0].status, "dead");

        status.state = session::State::Exited;
        status.exit_code = Some(0);
        session::write_status(&bs, id, &status).await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(changed[0].state, "exited");
        assert_eq!(changed[0].status, "exited");
        let (registry, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty() && removed.is_empty());

        let mut registry = registry;
        for note in [Some("first"), Some("other"), None] {
            if let Some(note) = note {
                session::write_note(&bs, id, note).await?;
            } else {
                session::clear_note(&bs, id).await?;
            }
            let (next, changed, _) = registry.scan(&bs, false).await?;
            assert_eq!(changed[0].note.as_deref(), note);
            registry = next;
        }

        // Titles on a finished session mark the registry, so the next scan
        // sees them.
        assert_eq!(snapshot[0].title, None);
        for title in [Some("first title"), Some("second title"), None] {
            if let Some(title) = title {
                session::write_title(&bs, id, title).await?;
            } else {
                session::clear_title(&bs, id).await?;
            }
            let (next, changed, _) = registry.scan(&bs, false).await?;
            assert_eq!(changed.len(), 1);
            assert_eq!(changed[0].title.as_deref(), title);
            registry = next;
        }

        // A finished session replaced within one interval (`prune` marks the
        // registry; the new directory may reuse the old inode number).
        fs::remove_dir_all(bs.session_dir(id))?;
        session::mark_registry_changed(&bs).await?;
        let replacement = Meta {
            cmd: vec!["replacement".into()],
            ..meta
        };
        session::write_meta(&bs, &replacement).await?;
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert_eq!(changed[0].cmd, replacement.cmd);
        assert_eq!(changed[0].state, "starting");
        assert!(removed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn registry_filters_by_namespace_and_reports_out_of_scope_replacements() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "babysit-registry-ns-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap(),
        ));
        let bs = Babysit::new(&root);
        let write = |id: &str, namespace: Option<&str>| {
            let meta = Meta {
                id: id.into(),
                cmd: vec!["true".into()],
                babysit_pid: 1,
                babysit_start: None,
                started_at: Utc::now(),
                namespace: namespace.map(Into::into),
                parent: None,
                cwd: None,
            };
            let bs = bs.clone();
            async move { session::write_meta(&bs, &meta).await }
        };
        write("mine", Some("pi/a")).await?;
        write("other", Some("pi/b")).await?;
        write("plain", None).await?;

        let filter = NamespaceFilter::Exact("pi/a".into());
        let (registry, snapshot, _) = Registry::new(filter).scan(&bs, false).await?;
        let ids: Vec<_> = snapshot.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["mine"]);
        assert_eq!(snapshot[0].namespace.as_deref(), Some("pi/a"));
        assert_eq!(registry.excluded.len(), 2);

        // Unchanged out-of-scope sessions stay cached and silent.
        let (registry, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty() && removed.is_empty());

        // An id reused by another namespace leaves the stream as `removed`.
        fs::remove_dir_all(bs.session_dir("mine"))?;
        write("mine", Some("pi/b")).await?;
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["mine"]);

        let (_, prefixed, _) = Registry::new(NamespaceFilter::Prefix("pi/".into()))
            .scan(&bs, false)
            .await?;
        assert_eq!(prefixed.len(), 2);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn temp_root(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "babysit-{name}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap(),
        ))
    }

    async fn write_session(
        bs: &Babysit,
        id: &str,
        owner: u32,
        state: session::State,
    ) -> Result<()> {
        let meta = Meta {
            id: id.into(),
            cmd: vec!["cmd".into(), id.into()],
            babysit_pid: owner,
            babysit_start: None,
            started_at: Utc::now(),
            namespace: None,
            parent: None,
            cwd: None,
        };
        session::write_meta(bs, &meta).await?;
        let status = Status {
            state,
            exit_code: state.is_terminal().then_some(0),
            ..Status::starting()
        };
        session::write_status(bs, id, &status).await
    }

    /// The status file the worker of [`finishing_probe`] writes, and what.
    static FINISHING: std::sync::Mutex<Option<(std::path::PathBuf, Vec<u8>)>> =
        std::sync::Mutex::new(None);

    /// A worker check during which the worker records its exit (the status
    /// in [`FINISHING`], if set, written atomically) and exits.
    fn finishing_probe(_pid: u32, _start: Option<u64>) -> bool {
        if let Some((path, bytes)) = FINISHING.lock().unwrap().take() {
            let tmp = path.with_extension("finishing");
            fs::write(&tmp, bytes).unwrap();
            fs::rename(&tmp, &path).unwrap();
        }
        false
    }

    /// A worker that records its exit and exits right as a scan checks it
    /// is reported as exited, never as dead: both when the session's stamps
    /// were unchanged (the status is stamped again after the check) and when
    /// its files are read (the worker is checked before the status is read).
    #[tokio::test]
    async fn a_worker_that_exits_during_the_check_is_not_reported_dead() -> Result<()> {
        let root = temp_root("registry-finishing");
        let bs = Babysit::new(&root);
        let exited = serde_json::to_vec(&Status {
            state: session::State::Exited,
            exit_code: Some(0),
            ..Status::starting()
        })?;
        let finish = |id: &str| {
            *FINISHING.lock().unwrap() = Some((bs.status_path(id), exited.clone()));
        };

        // Unchanged stamps: a live session seen running, then finishing.
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "seen", owner.id(), session::State::Running).await?;
        let (mut registry, snapshot, _) = Registry::default().scan(&bs, false).await?;
        assert_eq!(snapshot[0].status, "running");
        registry.probe = finishing_probe;
        finish("seen");
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["seen"]);
        assert_eq!(
            (changed[0].status.as_str(), changed[0].alive),
            ("exited", false)
        );
        owner.kill()?;
        owner.wait()?;

        // Files read for the first time: a new session, finishing.
        write_session(&bs, "new", 1, session::State::Running).await?;
        finish("new");
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["new"]);
        assert_eq!(
            (changed[0].status.as_str(), changed[0].alive),
            ("exited", false)
        );

        // A worker that is gone without recording an exit is dead.
        write_session(&bs, "died", 1, session::State::Running).await?;
        let (_, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["died"]);
        assert_eq!(changed[0].status, "dead");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn ids(sessions: &[Arc<SessionInfo>]) -> Vec<&str> {
        let mut ids: Vec<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn registry_skips_finished_sessions_until_the_registry_is_marked() -> Result<()> {
        let root = temp_root("registry-settled");
        let bs = Babysit::new(&root);
        for id in ["a", "b", "c"] {
            write_session(&bs, id, 1, session::State::Exited).await?;
        }
        let (registry, snapshot, _) = Registry::default().scan(&bs, false).await?;
        assert_eq!(ids(&snapshot), ["a", "b", "c"]);

        // A finished session is neither re-read nor re-statted.
        let before = registry.counters;
        let (registry, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty() && removed.is_empty());
        assert_eq!(
            (registry.counters.stats, registry.counters.reads),
            (before.stats, before.reads)
        );
        // Not even a change by a writer that does not mark the registry...
        let mut status = session::read_status(&bs, "a").await?;
        status.exit_code = Some(7);
        session::write_status(&bs, "a", &status).await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        // ...until the registry is marked: the cache entry is invalidated.
        session::mark_registry_changed(&bs).await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["a"]);
        assert_eq!(changed[0].exit_code, Some(7));

        // A new live session is found and checked every scan, including its
        // owner's death, while the finished ones stay skipped.
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "live", owner.id(), session::State::Running).await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "running");
        owner.kill()?;
        owner.wait()?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "dead");
        assert!(!changed[0].alive);
        assert_eq!(
            registry.counters.stats - before.stats,
            6,
            "only the live session's files and its activity, and its status again after the owner \
             was found dead"
        );
        assert_eq!(registry.counters.reads, before.reads);

        // A removed finished session is reported.
        fs::remove_dir_all(bs.session_dir("b"))?;
        let (registry, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["b"]);

        // Notes on finished sessions mark the registry themselves.
        session::write_note(&bs, "c", "look").await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["c"]);
        assert_eq!(changed[0].note.as_deref(), Some("look"));
        session::clear_note(&bs, "c").await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(changed[0].note, None);

        // So do titles, set, replaced or cleared.
        let mut registry = registry;
        for title in [Some("named"), Some("renamed"), None] {
            if let Some(title) = title {
                session::write_title(&bs, "c", title).await?;
            } else {
                session::clear_title(&bs, "c").await?;
            }
            let (next, changed, removed) = registry.scan(&bs, false).await?;
            assert_eq!(ids(&changed), ["c"]);
            assert_eq!(changed[0].title.as_deref(), title);
            assert!(removed.is_empty());
            registry = next;
        }
        // A title written without marking the registry (by hand) is caught by
        // the next sweep, which covers the title, and not by a sync.
        fs::write(bs.title_path("c"), "by hand\n")?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        let (mut registry, changed, _) = registry.scan(&bs, true).await?;
        assert!(changed.is_empty());
        registry.swept_at = Some(Instant::now() - SWEEP_INTERVAL);
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["c"]);
        assert_eq!(changed[0].title.as_deref(), Some("by hand"));

        // The sweep catches any other unmarked change too.
        status.exit_code = Some(11);
        session::write_status(&bs, "a", &status).await?;
        let mut registry = registry;
        registry.swept_at = Some(Instant::now() - SWEEP_INTERVAL);
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["a"]);
        assert_eq!(changed[0].exit_code, Some(11));
        assert!(removed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn registry_reports_only_recent_sessions_and_keeps_reported_ones() -> Result<()> {
        let root = temp_root("registry-recent");
        let bs = Babysit::new(&root);
        let mut dead = std::process::Command::new("true").spawn()?;
        dead.wait()?;
        let old = Utc::now() - chrono::Duration::days(3);
        let write = |id: &'static str, owner: u32, state: session::State, changed| {
            let bs = bs.clone();
            async move {
                let meta = Meta {
                    id: id.into(),
                    cmd: vec!["cmd".into(), id.into()],
                    babysit_pid: owner,
                    babysit_start: None,
                    started_at: old,
                    namespace: None,
                    parent: None,
                    cwd: None,
                };
                session::write_meta(&bs, &meta).await?;
                let status = Status {
                    state,
                    child_pid: None,
                    exit_code: state.is_terminal().then_some(0),
                    last_change: changed,
                };
                session::write_status(&bs, id, &status).await
            }
        };
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write("old", 1, session::State::Exited, old).await?;
        write("gone", 1, session::State::Killed, old).await?;
        write("new", 1, session::State::Exited, Utc::now()).await?;
        write("dead", dead.id(), session::State::Running, old).await?;
        write("live", owner.id(), session::State::Running, old).await?;

        let registry = Registry::default().recent(Some(chrono::Duration::days(1)));
        let (registry, snapshot, _) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&snapshot), ["dead", "live", "new"]);
        let dead_row = snapshot.iter().find(|s| s.id == "dead").unwrap();
        assert_eq!(dead_row.status, "dead");

        // Changes and removals of sessions the client never got stay silent.
        session::write_note(&bs, "old", "look").await?;
        fs::remove_dir_all(bs.session_dir("gone"))?;
        session::mark_registry_removed(&bs).await?;
        let (registry, changed, removed) = registry.scan(&bs, true).await?;
        assert!(changed.is_empty(), "{changed:?}");
        assert!(removed.is_empty(), "{removed:?}");

        // A live session that ends is reported ending.
        owner.kill()?;
        owner.wait()?;
        write("live", owner.id(), session::State::Exited, Utc::now()).await?;
        let (registry, changed, _) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "exited");

        // A finished session that becomes recent again (a restart) appears.
        write("old", 1, session::State::Exited, Utc::now()).await?;
        session::mark_session_changed(&bs, "old").await?;
        let (registry, changed, _) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["old"]);
        assert_eq!(changed[0].note.as_deref(), Some("look"));

        // Reported sessions that age out keep streaming changes and removal.
        let mut registry = registry.recent(Some(chrono::Duration::zero()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (next, changed, removed) = registry.scan(&bs, true).await?;
        assert!(changed.is_empty() && removed.is_empty());
        registry = next;
        session::write_title(&bs, "new", "renamed").await?;
        let (next, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["new"]);
        assert_eq!(changed[0].title.as_deref(), Some("renamed"));
        registry = next;
        fs::remove_dir_all(bs.session_dir("new"))?;
        session::mark_registry_removed(&bs).await?;
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["new"]);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn registry_sees_an_id_reused_after_prune() -> Result<()> {
        let root = temp_root("registry-reuse");
        let bs = Babysit::new(&root);
        write_session(&bs, "job", 1, session::State::Exited).await?;
        write_session(&bs, "other", 1, session::State::Exited).await?;
        let (registry, snapshot, _) = Registry::default().scan(&bs, false).await?;
        assert_eq!(ids(&snapshot), ["job", "other"]);

        // Prune, then start a new session under the same id before the next
        // scan. Even if the new directory gets the old inode number back, the
        // marker written by `prune` makes the stream re-check it.
        bs.prune(&NamespaceFilter::All, None, false, true).await?;
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "job", owner.id(), session::State::Running).await?;
        let (registry, changed, removed) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["job"]);
        assert_eq!(changed[0].status, "running");
        assert_eq!(removed, ["other"]);

        // The new session is live, so it is checked every scan.
        owner.kill()?;
        owner.wait()?;
        let (_, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["job"]);
        assert_eq!(changed[0].status, "dead");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn registry_reports_the_activity_of_live_sessions_only() -> Result<()> {
        let root = temp_root("registry-activity");
        let bs = Babysit::new(&root);
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "live", owner.id(), session::State::Running).await?;
        write_session(&bs, "done", 1, session::State::Exited).await?;
        session::write_activity(&bs, "live", Activity::Idle).await?;
        session::write_activity(&bs, "done", Activity::Busy).await?;
        let (mut registry, snapshot, _) = Registry::default().scan(&bs, false).await?;
        let activity = |sessions: &[Arc<SessionInfo>], id: &str| {
            sessions.iter().find(|s| s.id == id).unwrap().activity
        };
        assert_eq!(activity(&snapshot, "live"), Some(Activity::Idle));
        // A finished session reports none, whatever is stored, and its
        // activity file is never read.
        assert_eq!(activity(&snapshot, "done"), None);
        assert_eq!(registry.counters.reads, 4 + 1 + 4);
        // Absent from the JSON, not null.
        let done = serde_json::to_value(&**snapshot.iter().find(|s| s.id == "done").unwrap())?;
        assert!(done.get("activity").is_none(), "{done}");
        let live = serde_json::to_value(&**snapshot.iter().find(|s| s.id == "live").unwrap())?;
        assert_eq!(live["activity"], "idle");

        // Set, replaced and cleared on a live session, without marking the
        // registry: the next plain scan reports each change.
        for stored in [Some(Activity::Busy), Some(Activity::Idle), None] {
            match stored {
                Some(activity) => session::write_activity(&bs, "live", activity).await?,
                None => session::clear_activity(&bs, "live").await?,
            }
            let (next, changed, removed) = registry.scan(&bs, false).await?;
            assert_eq!(ids(&changed), ["live"]);
            assert_eq!(changed[0].activity, stored);
            assert!(removed.is_empty());
            registry = next;
        }
        // An unchanged activity file is neither re-read nor reported.
        session::write_activity(&bs, "live", Activity::Busy).await?;
        let (next, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(changed[0].activity, Some(Activity::Busy));
        let before = next.counters;
        let (next, changed, _) = next.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(next.counters.reads, before.reads);
        // Rewriting the same value is not a change either.
        session::write_activity(&bs, "live", Activity::Busy).await?;
        let (next, changed, _) = next.scan(&bs, false).await?;
        assert!(changed.is_empty());
        // A finished session's activity changes are not reported.
        session::write_activity(&bs, "done", Activity::Idle).await?;
        let (next, changed, _) = next.scan(&bs, true).await?;
        assert!(changed.is_empty());

        // Once the owner dies, the stored activity is no longer reported.
        owner.kill()?;
        owner.wait()?;
        let (next, changed, _) = next.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "dead");
        assert_eq!(changed[0].activity, None);
        session::write_activity(&bs, "live", Activity::Idle).await?;
        let (_, changed, _) = next.scan(&bs, false).await?;
        assert!(changed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// With a kernel watch on the sessions directory, the cost of a scan,
    /// sync or not, does not grow with sessions outside the stream's scope.
    #[tokio::test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn registry_rechecks_only_sessions_in_scope() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let root = temp_root("registry-scope");
        let bs = Babysit::new(&root);
        let write = |id: &str, namespace: &str, state: session::State| {
            let meta = Meta {
                id: id.into(),
                cmd: vec!["cmd".into(), id.into()],
                babysit_pid: 1,
                babysit_start: None,
                started_at: Utc::now(),
                namespace: Some(namespace.into()),
                parent: None,
                cwd: None,
            };
            let status = Status {
                state,
                exit_code: state.is_terminal().then_some(0),
                ..Status::starting()
            };
            let (bs, id) = (bs.clone(), id.to_string());
            async move {
                session::write_meta(&bs, &meta).await?;
                session::write_status(&bs, &id, &status).await
            }
        };
        for id in ["mine-1", "mine-2"] {
            write(id, "pi/a", session::State::Exited).await?;
        }
        for n in 0..20 {
            write(&format!("other-{n}"), "pi/b", session::State::Exited).await?;
        }
        let filter = NamespaceFilter::Exact("pi/a".into());
        let (registry, snapshot, _) = Registry::new(filter).scan(&bs, true).await?;
        assert_eq!(ids(&snapshot), ["mine-1", "mine-2"]);
        assert_eq!(registry.excluded.len(), 20);
        assert!(registry.watch.is_some());

        // A sync neither lists the directory nor checks finished sessions.
        let before = registry.counters;
        let (registry, changed, removed) = registry.scan(&bs, true).await?;
        assert!(changed.is_empty() && removed.is_empty());
        assert_eq!(registry.counters.listings, before.listings);
        assert_eq!(registry.counters.stats, before.stats);
        assert_eq!(registry.counters.reads, before.reads);
        // Nor does the title of a session out of scope.
        session::write_title(&bs, "other-3", "elsewhere").await?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(registry.counters.stats, before.stats);

        // A title in scope checks the files of that session alone.
        session::write_title(&bs, "mine-1", "here").await?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["mine-1"]);
        assert_eq!(changed[0].title.as_deref(), Some("here"));
        assert_eq!(registry.counters.stats - before.stats, 4);

        // A new session is listed at once, and the directory is not listed
        // again while unchanged, although its stamp is too recent to trust.
        write("mine-3", "pi/a", session::State::Running).await?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["mine-3"]);
        assert_eq!(registry.counters.listings, before.listings + 1);
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(registry.counters.listings, before.listings + 1);

        // An out-of-scope session replaced without a mark by one in scope
        // under the same id, here with its inode number reused: a sync sees
        // it, since the directory changed since out-of-scope sessions were
        // last checked.
        fs::remove_dir_all(bs.session_dir("other-7"))?;
        write("other-7", "pi/a", session::State::Exited).await?;
        let mut registry = registry;
        registry.excluded.get_mut("other-7").unwrap().dir =
            fs::metadata(bs.session_dir("other-7"))?.ino();
        let (registry, changed, removed) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["other-7"]);
        assert_eq!(changed[0].namespace.as_deref(), Some("pi/a"));
        assert!(removed.is_empty());
        // That check is not repeated while the directory stays unchanged.
        let before = registry.counters;
        let (registry, _, _) = registry.scan(&bs, true).await?;
        assert_eq!(registry.counters.listings, before.listings);
        // Only the live session's files and its activity (mine-3).
        assert_eq!(registry.counters.stats - before.stats, 4 + 1);

        // A removal by babysit marks it, so even a stream that is not syncing
        // re-checks out-of-scope sessions.
        fs::remove_dir_all(bs.session_dir("other-8"))?;
        write("other-8", "pi/a", session::State::Exited).await?;
        let mut registry = registry;
        registry.excluded.get_mut("other-8").unwrap().dir =
            fs::metadata(bs.session_dir("other-8"))?.ino();
        // (Consume the directory change first, as an earlier scan would.)
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        session::mark_registry_removed(&bs).await?;
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert_eq!(ids(&changed), ["other-8"]);
        assert!(removed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test]
    async fn registry_lists_the_directory_only_after_it_changes() -> Result<()> {
        let root = temp_root("registry-listing");
        let bs = Babysit::new(&root);
        for id in ["a", "b"] {
            write_session(&bs, id, 1, session::State::Killed).await?;
        }
        session::write_title(&bs, "a", "cached title").await?;
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "live", owner.id(), session::State::Running).await?;
        // Let every stamp become old enough to trust.
        tokio::time::sleep(crate::cache::RACY_MARGIN + Duration::from_millis(200)).await;

        // `list` caches the finished sessions; a new stream's snapshot then
        // reads only the live one, and matches `list` (titles included).
        let listed = bs.list_sessions().await?;
        assert_eq!(ListCache::load(&bs).len(), 2);
        let (registry, snapshot, _) = Registry::default().scan(&bs, true).await?;
        assert!(snapshot.iter().map(|info| &**info).eq(&listed));
        let a = snapshot.iter().find(|s| s.id == "a").unwrap();
        assert_eq!(a.title.as_deref(), Some("cached title"));
        assert_eq!(
            registry.counters.reads, 4,
            "meta, status, note and title of the live session"
        );
        assert_eq!(registry.counters.listings, 1);

        // The listing was trusted, so an unchanged directory is not listed
        // again, while the live session is still checked.
        owner.kill()?;
        owner.wait()?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(registry.counters.listings, before.listings);
        // Its four files, its activity, and its status again after the owner
        // was found dead.
        assert_eq!(registry.counters.stats - before.stats, 6);
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "dead");

        // A new session changes the directory, which is listed again at once.
        write_session(&bs, "new", 1, session::State::Exited).await?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert_eq!(registry.counters.listings, before.listings + 1);
        assert_eq!(ids(&changed), ["new"]);
        // So is a removal, even in the same tick as the last listing.
        fs::remove_dir_all(bs.session_dir("a"))?;
        let (_, changed, removed) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["a"]);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
