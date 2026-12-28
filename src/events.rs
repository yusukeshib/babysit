//! Machine-readable registry observation over a single local or SSH connection.

use crate::cache::{FileStamp, ListCache, Stamps, session_paths};
use crate::session::{self, Activity, Marked, Meta, NamespaceFilter, Status};
use crate::watch::{DirEvent, DirWatch};
use crate::{Babysit, SessionInfo, index, run};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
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

        // serve keeps the recent sessions in memory for every stream.
        #[cfg(feature = "tailnet")]
        if period >= crate::feed::SCAN_INTERVAL {
            let request = crate::feed::EventsRequest::new(filter, recent, cmd_max, period);
            if let Ok(stream) = crate::feed::subscribe(self, request).await {
                return crate::feed::relay(stream, &mut input, &mut output).await;
            }
        }

        let (mut registry, sessions, _) = Registry::new(filter.clone())
            .recent(recent)
            .scan(self)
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
            let (next, changed, removed) = registry.scan(self).await?;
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

/// How much earlier than a scan a session it missed may say it finished: the
/// time is taken before the status is written and the session indexed.
const FINISH_MARGIN: chrono::Duration = chrono::Duration::hours(1);

/// Sessions matching `filter`. The first scan reads them all, or with a
/// `recent` window those in it (see [`index::candidates`]). Later scans cost
/// in proportion to the unfinished sessions and to what changed, not to the
/// sessions ever run. They check:
/// - Unfinished sessions, every scan: their file stamps (the activity file's
///   included, which `babysit activity` writes without marking the registry),
///   and whether the owner died without updating status.json.
/// - The sessions named in the registry marker since the last scan
///   ([`session::mark_session_changed`]): a finished session's files only
///   change through a note, a title, a parent or a removal, which babysit
///   names there. When the marker was started over, every known session.
/// - When the index of unfinished sessions changed, as reported by a kernel
///   watch ([`DirWatch`]) or else by the directory's stamp: the sessions in
///   it, and those that finished since the last scan.
/// - The sessions in the spill directory (started while the disk was full).
///
/// So a finished session's files changed or deleted by hand are not noticed.
///
/// With a `recent` window, sessions in scope that are neither unfinished nor
/// changed within it are left out until they become recent. A reported
/// session stays reported after it ages out, so the client keeps getting its
/// changes and its removal.
pub(crate) struct Registry {
    sessions: HashMap<String, CachedSession>,
    /// The ones in `sessions` to check every scan.
    unsettled: HashSet<String>,
    /// Sessions outside `filter`, by the stamp of their metadata, which is
    /// where their namespace is.
    excluded: HashMap<String, FileStamp>,
    /// Sessions without readable metadata yet, retried every scan.
    pending: HashSet<String>,
    filter: NamespaceFilter,
    /// Report only sessions recent within this window (see
    /// [`session::is_recent`]).
    recent: Option<chrono::Duration>,
    /// Start of the `recent` window, as of the current scan.
    cutoff: Option<DateTime<Utc>>,
    /// Watch on the index of unfinished sessions, while one could be set up.
    watch: Option<DirWatch>,
    /// Without a watch: the stamp of that directory at the last scan, once it
    /// is old enough that any later change alters it.
    listing: Option<FileStamp>,
    /// Contents of the registry marker at the last scan.
    marker: Option<Vec<u8>>,
    /// When the last scan started (`None` before the first).
    scanned_at: Option<DateTime<Utc>>,
    /// `list`'s cache of finished sessions, during a first scan of them all.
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
}

impl CachedSession {
    /// A finished session whose files were all read: nothing left to watch
    /// but notes, titles and removals.
    fn settled(&self) -> bool {
        self.cacheable && self.owner.is_none()
    }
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
            unsettled: HashSet::new(),
            excluded: HashMap::new(),
            pending: HashSet::new(),
            filter,
            recent: None,
            cutoff: None,
            watch: None,
            listing: None,
            marker: None,
            scanned_at: None,
            seed: None,
            probe: session::worker_alive,
            counters: Counters::default(),
        }
    }

    /// Report only sessions recent within `window`, if given.
    pub(crate) fn recent(mut self, window: Option<chrono::Duration>) -> Self {
        self.recent = window;
        self
    }

    /// Whether a session is recent as of this scan; `finished` when its
    /// recorded state is terminal.
    fn is_recent(&self, finished: bool, last_change: DateTime<Utc>) -> bool {
        !finished || self.cutoff.is_none_or(|cutoff| last_change >= cutoff)
    }

    /// Bring the registry up to date with every change babysit made before the
    /// call. Returns the changed sessions, most recently active first, and
    /// the removed ones.
    pub(crate) async fn scan(
        self,
        bs: &Babysit,
    ) -> Result<(Self, Vec<Arc<SessionInfo>>, Vec<String>)> {
        // Batch filesystem work instead of dispatching each operation to the
        // blocking pool separately.
        let bs = bs.clone();
        tokio::task::spawn_blocking(move || self.scan_disk(&bs)).await?
    }

    fn scan_disk(mut self, bs: &Babysit) -> Result<(Self, Vec<Arc<SessionInfo>>, Vec<String>)> {
        let now = Utc::now();
        self.cutoff = self.recent.map(|window| now - window);
        // Read the marker before any session: a note written after this read
        // changes the marker again, so the next scan sees it. Likewise, watch
        // the index before reading it.
        let marker = session::read_marker(bs, &bs.registry_marker_path());
        let mut marked = session::marked_since(self.marker.as_deref(), marker.as_deref());
        self.marker = marker;
        let index_event = self.poll_index(&index::live_dir(bs));
        if matches!(index_event, DirEvent::Lost) {
            // The whole registry may have been deleted.
            marked = Marked::All;
        }

        let ids: HashSet<String> = match self.scanned_at {
            None => {
                self.counters.listings += 1;
                match self.cutoff {
                    Some(cutoff) => index::candidates(bs, cutoff)?,
                    None => {
                        self.seed = Some(ListCache::load(bs));
                        session::list_ids_blocking(bs)?
                    }
                }
                .into_iter()
                .collect()
            }
            Some(scanned_at) => {
                let mut ids: HashSet<String> =
                    self.unsettled.union(&self.pending).cloned().collect();
                match marked {
                    Marked::Sessions(marked) => ids.extend(marked),
                    Marked::All => {
                        ids.extend(self.sessions.keys().cloned());
                        ids.extend(self.excluded.keys().cloned());
                    }
                }
                let mut found = index::spilled(bs);
                if !matches!(index_event, DirEvent::Unchanged) {
                    self.counters.listings += 1;
                    // In this order: a session that finishes in between is
                    // then in the second.
                    ids.extend(index::live(bs)?);
                    let since = scanned_at - FINISH_MARGIN;
                    let since = self.cutoff.map_or(since, |cutoff| cutoff.max(since));
                    found.extend(index::finished_since(bs, since)?);
                }
                ids.extend(found.into_iter().filter(|id| {
                    !self.sessions.contains_key(id) && !self.excluded.contains_key(id)
                }));
                ids
            }
        };
        self.scanned_at = Some(now);
        let mut changes = Changes::default();
        for id in ids {
            self.observe(bs, id, &mut changes);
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

    /// Whether entries may have been added to or removed from `dir` since the
    /// previous scan, or it was replaced.
    fn poll_index(&mut self, dir: &Path) -> DirEvent {
        match self.watch.as_mut().map(DirWatch::poll) {
            Some(DirEvent::Unchanged) => return DirEvent::Unchanged,
            Some(DirEvent::Changed) => return DirEvent::Changed,
            Some(DirEvent::Lost) => {
                self.watch = None;
                self.listing = None;
                return DirEvent::Lost;
            }
            None => {}
        }
        // Watch before the listing that follows, so that any change after it
        // is reported.
        if let Some(watch) = DirWatch::new(dir) {
            self.watch = Some(watch);
            return DirEvent::Changed;
        }
        let listing = listing_stamp(dir);
        let unchanged = listing.is_some_and(|(stamp, _)| self.listing == Some(stamp));
        self.listing = listing.and_then(|(stamp, trusted)| trusted.then_some(stamp));
        if unchanged {
            DirEvent::Unchanged
        } else {
            DirEvent::Changed
        }
    }

    /// Bring one session up to date with its files.
    fn observe(&mut self, bs: &Babysit, id: String, changes: &mut Changes) {
        if let Some(excluded) = self.excluded.get(&id) {
            if stamp(&mut self.counters, &bs.meta_path(&id)) == Some(*excluded) {
                return;
            }
            self.excluded.remove(&id);
        }

        let paths = session_paths(bs, &id);
        let mut files = paths.each_ref().map(|path| stamp(&mut self.counters, path));
        if let Some(old) = self.sessions.get_mut(&id)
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
                    changes.changed.push((old.last_change, old.info.clone()));
                }
                return;
            }
        }

        let previous = self.sessions.remove(&id);
        self.unsettled.remove(&id);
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
            if previous.is_some() {
                changes.removed.push(id.clone());
            }
            match (meta, files[0]) {
                // Stamp taken before the read: a concurrent rewrite only
                // causes one extra read at the next check.
                (Some(_), Some(meta)) => {
                    self.excluded.insert(id, meta);
                }
                _ if bs.session_dir(&id).is_dir() => {
                    self.pending.insert(id);
                }
                // Deleted.
                _ => {}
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
        if previous.is_none() && !recent {
            return;
        }
        if previous.is_none_or(|old| old.info != info) {
            changes.changed.push((last_change, info.clone()));
        }
        let session = CachedSession {
            files,
            info,
            last_change,
            owner,
            activity,
            activity_stamp,
            cacheable,
        };
        if !session.settled() {
            self.unsettled.insert(id.clone());
        }
        self.sessions.insert(id, session);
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
        let (registry, snapshot, _) = Registry::default().scan(&bs).await?;
        owner.kill()?;
        owner.wait()?;
        assert!(snapshot[0].alive);
        assert_eq!(snapshot[0].status, "running");
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(changed.len(), 1);
        assert!(!changed[0].alive);
        assert_eq!(changed[0].status, "dead");

        status.state = session::State::Exited;
        status.exit_code = Some(0);
        session::write_status(&bs, id, &status).await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(changed[0].state, "exited");
        assert_eq!(changed[0].status, "exited");
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty() && removed.is_empty());

        let mut registry = registry;
        for note in [Some("first"), Some("other"), None] {
            if let Some(note) = note {
                session::write_note(&bs, id, note).await?;
            } else {
                session::clear_note(&bs, id).await?;
            }
            let (next, changed, _) = registry.scan(&bs).await?;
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
            let (next, changed, _) = registry.scan(&bs).await?;
            assert_eq!(changed.len(), 1);
            assert_eq!(changed[0].title.as_deref(), title);
            registry = next;
        }

        // A finished session replaced within one interval.
        delete(&bs, id).await?;
        let replacement = Meta {
            cmd: vec!["replacement".into()],
            ..meta
        };
        session::write_meta(&bs, &replacement).await?;
        let (_, changed, removed) = registry.scan(&bs).await?;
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
        let (registry, snapshot, _) = Registry::new(filter).scan(&bs).await?;
        let ids: Vec<_> = snapshot.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["mine"]);
        assert_eq!(snapshot[0].namespace.as_deref(), Some("pi/a"));
        assert_eq!(registry.excluded.len(), 2);

        // Unchanged out-of-scope sessions stay cached and silent.
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty() && removed.is_empty());

        // An id reused by another namespace leaves the stream as `removed`.
        delete(&bs, "mine").await?;
        write("mine", Some("pi/b")).await?;
        let (_, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["mine"]);

        let (_, prefixed, _) = Registry::new(NamespaceFilter::Prefix("pi/".into()))
            .scan(&bs)
            .await?;
        assert_eq!(prefixed.len(), 2);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Delete a session like `prune` does.
    async fn delete(bs: &Babysit, id: &str) -> Result<()> {
        fs::remove_dir_all(bs.session_dir(id))?;
        index::settle(bs, id)?;
        session::mark_sessions_removed(bs, &[id.to_string()]).await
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
        let (mut registry, snapshot, _) = Registry::default().scan(&bs).await?;
        assert_eq!(snapshot[0].status, "running");
        registry.probe = finishing_probe;
        finish("seen");
        let (registry, changed, _) = registry.scan(&bs).await?;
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
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["new"]);
        assert_eq!(
            (changed[0].status.as_str(), changed[0].alive),
            ("exited", false)
        );

        // A worker that is gone without recording an exit is dead.
        write_session(&bs, "died", 1, session::State::Running).await?;
        let (_, changed, _) = registry.scan(&bs).await?;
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
        let (registry, snapshot, _) = Registry::default().scan(&bs).await?;
        assert_eq!(ids(&snapshot), ["a", "b", "c"]);

        // A finished session is neither re-read nor re-statted.
        let before = registry.counters;
        let (mut registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty() && removed.is_empty());
        assert_eq!(
            (registry.counters.stats, registry.counters.reads),
            (before.stats, before.reads)
        );
        // Until the marker names it, or is started over.
        for (code, start_over) in [(7, false), (100, true)] {
            let mut status = session::read_status(&bs, "a").await?;
            status.exit_code = Some(code);
            fs::write(bs.status_path("a"), serde_json::to_vec(&status)?)?;
            let (next, changed, _) = registry.scan(&bs).await?;
            assert!(changed.is_empty());
            if start_over {
                fs::write(bs.registry_marker_path(), "")?;
            } else {
                session::mark_session_changed(&bs, "a").await?;
            }
            let (next, changed, _) = next.scan(&bs).await?;
            assert_eq!(ids(&changed), ["a"]);
            assert_eq!(changed[0].exit_code, Some(code));
            registry = next;
        }

        // A new live session is found and checked every scan, including its
        // owner's death, while the finished ones stay skipped.
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "live", owner.id(), session::State::Running).await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "running");
        owner.kill()?;
        owner.wait()?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs).await?;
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
        delete(&bs, "b").await?;
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty());
        assert_eq!(removed, ["b"]);

        // Notes on finished sessions mark the registry themselves.
        session::write_note(&bs, "c", "look").await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["c"]);
        assert_eq!(changed[0].note.as_deref(), Some("look"));
        session::clear_note(&bs, "c").await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(changed[0].note, None);

        // So do titles, set, replaced or cleared.
        let mut registry = registry;
        for title in [Some("named"), Some("renamed"), None] {
            if let Some(title) = title {
                session::write_title(&bs, "c", title).await?;
            } else {
                session::clear_title(&bs, "c").await?;
            }
            let (next, changed, removed) = registry.scan(&bs).await?;
            assert_eq!(ids(&changed), ["c"]);
            assert_eq!(changed[0].title.as_deref(), title);
            assert!(removed.is_empty());
            registry = next;
        }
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
        let (registry, snapshot, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&snapshot), ["dead", "live", "new"]);
        let dead_row = snapshot.iter().find(|s| s.id == "dead").unwrap();
        assert_eq!(dead_row.status, "dead");

        // Changes and removals of sessions the client never got stay silent.
        session::write_note(&bs, "old", "look").await?;
        delete(&bs, "gone").await?;
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty(), "{changed:?}");
        assert!(removed.is_empty(), "{removed:?}");

        // A live session that ends is reported ending.
        owner.kill()?;
        owner.wait()?;
        write("live", owner.id(), session::State::Exited, Utc::now()).await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "exited");

        // A finished session that becomes recent again (a restart) appears.
        write("old", 1, session::State::Exited, Utc::now()).await?;
        session::mark_session_changed(&bs, "old").await?;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["old"]);
        assert_eq!(changed[0].note.as_deref(), Some("look"));

        // Reported sessions that age out keep streaming changes and removal.
        let mut registry = registry.recent(Some(chrono::Duration::zero()));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (next, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty() && removed.is_empty());
        registry = next;
        session::write_title(&bs, "new", "renamed").await?;
        let (next, changed, _) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["new"]);
        assert_eq!(changed[0].title.as_deref(), Some("renamed"));
        registry = next;
        delete(&bs, "new").await?;
        let (_, changed, removed) = registry.scan(&bs).await?;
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
        let (registry, snapshot, _) = Registry::default().scan(&bs).await?;
        assert_eq!(ids(&snapshot), ["job", "other"]);

        // Prune, then start a new session under the same id before the next
        // scan. Even if the new directory gets the old inode number back, the
        // marker written by `prune` makes the stream re-check it.
        bs.prune(&NamespaceFilter::All, None, false, true).await?;
        let mut owner = std::process::Command::new("sleep").arg("60").spawn()?;
        write_session(&bs, "job", owner.id(), session::State::Running).await?;
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["job"]);
        assert_eq!(changed[0].status, "running");
        assert_eq!(removed, ["other"]);

        // The new session is live, so it is checked every scan.
        owner.kill()?;
        owner.wait()?;
        let (_, changed, _) = registry.scan(&bs).await?;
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
        let (mut registry, snapshot, _) = Registry::default().scan(&bs).await?;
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
            let (next, changed, removed) = registry.scan(&bs).await?;
            assert_eq!(ids(&changed), ["live"]);
            assert_eq!(changed[0].activity, stored);
            assert!(removed.is_empty());
            registry = next;
        }
        // An unchanged activity file is neither re-read nor reported.
        session::write_activity(&bs, "live", Activity::Busy).await?;
        let (next, changed, _) = registry.scan(&bs).await?;
        assert_eq!(changed[0].activity, Some(Activity::Busy));
        let before = next.counters;
        let (next, changed, _) = next.scan(&bs).await?;
        assert!(changed.is_empty());
        assert_eq!(next.counters.reads, before.reads);
        // Rewriting the same value is not a change either.
        session::write_activity(&bs, "live", Activity::Busy).await?;
        let (next, changed, _) = next.scan(&bs).await?;
        assert!(changed.is_empty());
        // A finished session's activity changes are not reported.
        session::write_activity(&bs, "done", Activity::Idle).await?;
        let (next, changed, _) = next.scan(&bs).await?;
        assert!(changed.is_empty());

        // Once the owner dies, the stored activity is no longer reported.
        owner.kill()?;
        owner.wait()?;
        let (next, changed, _) = next.scan(&bs).await?;
        assert_eq!(ids(&changed), ["live"]);
        assert_eq!(changed[0].status, "dead");
        assert_eq!(changed[0].activity, None);
        session::write_activity(&bs, "live", Activity::Idle).await?;
        let (_, changed, _) = next.scan(&bs).await?;
        assert!(changed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Finished sessions, however many, cost a scan nothing: neither when
    /// nothing changed, nor when a session starts, ends, is changed or is
    /// deleted; and with a window, old ones not even the first scan.
    #[tokio::test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    async fn the_cost_of_a_scan_does_not_grow_with_finished_sessions() -> Result<()> {
        async fn work(old: usize, window: Option<chrono::Duration>) -> Result<Vec<Counters>> {
            let root = temp_root(&format!("registry-cost-{old}"));
            let bs = Babysit::new(&root);
            for n in 0..old {
                let id = format!("old-{n}");
                write_session(&bs, &id, 1, session::State::Exited).await?;
                let status = Status {
                    state: session::State::Exited,
                    last_change: Utc::now() - chrono::Duration::days(3),
                    ..Status::starting()
                };
                session::write_status(&bs, &id, &status).await?;
            }
            // As if they had also been started then.
            fs::remove_dir_all(root.join("finished"))?;
            index::rebuild(&bs)?;
            write_session(&bs, "job", 1, session::State::Exited).await?;
            write_session(&bs, "live", 1, session::State::Running).await?;

            let mut work = Vec::new();
            let mut registry = Registry::default().recent(window);
            let mut last = registry.counters;
            for step in 0..7 {
                match step {
                    2 => drop(session::write_title(&bs, "job", "title").await?),
                    3 => write_session(&bs, "new", 1, session::State::Running).await?,
                    4 => write_session(&bs, "new", 1, session::State::Exited).await?,
                    5 => write_session(&bs, "short", 1, session::State::Exited).await?,
                    6 => delete(&bs, "job").await?,
                    _ => {}
                }
                let (next, changed, removed) = registry.scan(&bs).await?;
                registry = next;
                match step {
                    0 if window.is_some() => assert_eq!(ids(&changed), ["job", "live"]),
                    0 => assert_eq!(changed.len(), old + 2),
                    1 => assert!(changed.is_empty()),
                    2 => assert_eq!(ids(&changed), ["job"]),
                    3 | 4 => assert_eq!(ids(&changed), ["new"]),
                    5 => assert_eq!(ids(&changed), ["short"]),
                    _ => assert!(changed.is_empty()),
                }
                assert_eq!(removed, if step == 6 { vec!["job"] } else { vec![] });
                let now = registry.counters;
                work.push(Counters {
                    listings: now.listings - last.listings,
                    stats: now.stats - last.stats,
                    reads: now.reads - last.reads,
                });
                last = now;
            }
            fs::remove_dir_all(root)?;
            Ok(work)
        }
        let day = Some(chrono::Duration::days(1));
        assert_eq!(work(3, day).await?, work(60, day).await?);
        // Without a window the first scan reports them all.
        assert_eq!(work(3, None).await?[1..], work(60, None).await?[1..]);
        Ok(())
    }

    /// Sessions out of scope are remembered, and one replaced by a session in
    /// scope under the same id is noticed.
    #[tokio::test]
    async fn registry_skips_sessions_out_of_scope() -> Result<()> {
        let root = temp_root("registry-scope");
        let bs = Babysit::new(&root);
        let write = async |id: &str, namespace: &str| {
            let meta = Meta {
                id: id.into(),
                cmd: vec!["cmd".into()],
                babysit_pid: 1,
                babysit_start: None,
                started_at: Utc::now(),
                namespace: Some(namespace.into()),
                parent: None,
                cwd: None,
            };
            session::write_meta(&bs, &meta).await?;
            let status = Status {
                state: session::State::Exited,
                exit_code: Some(0),
                ..Status::starting()
            };
            session::write_status(&bs, id, &status).await
        };
        write("mine", "pi/a").await?;
        write("other", "pi/b").await?;
        write("replaced", "pi/b").await?;
        let filter = NamespaceFilter::Exact("pi/a".into());
        let (registry, snapshot, _) = Registry::new(filter).scan(&bs).await?;
        assert_eq!(ids(&snapshot), ["mine"]);
        assert_eq!(registry.excluded.len(), 2);

        session::write_title(&bs, "other", "elsewhere").await?;
        let before = registry.counters;
        let (registry, changed, _) = registry.scan(&bs).await?;
        assert!(changed.is_empty());
        assert_eq!(registry.counters.reads, before.reads);

        delete(&bs, "replaced").await?;
        write("replaced", "pi/a").await?;
        let (_, changed, removed) = registry.scan(&bs).await?;
        assert_eq!(ids(&changed), ["replaced"]);
        assert!(removed.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    /// A stream's snapshot equals `list`, whose cache saves it the reads of
    /// finished sessions.
    #[tokio::test]
    async fn the_first_scan_uses_the_cache_of_list() -> Result<()> {
        let root = temp_root("registry-seed");
        let bs = Babysit::new(&root);
        for id in ["a", "b"] {
            write_session(&bs, id, 1, session::State::Killed).await?;
        }
        session::write_title(&bs, "a", "cached title").await?;
        write_session(&bs, "live", 1, session::State::Running).await?;
        // Let every stamp become old enough to trust.
        tokio::time::sleep(crate::cache::RACY_MARGIN + std::time::Duration::from_millis(200)).await;
        let listed = bs.list_sessions().await?;
        assert_eq!(ListCache::load(&bs).len(), 2);
        let (registry, snapshot, _) = Registry::default().scan(&bs).await?;
        assert!(snapshot.iter().map(|info| &**info).eq(&listed));
        assert_eq!(
            registry.counters.reads, 4,
            "meta, status, note and title of the live session"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
