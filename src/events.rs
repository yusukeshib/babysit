//! Machine-readable registry observation over a single local or SSH connection.

use crate::cache::{FileStamp, ListCache, Stamps, session_paths};
use crate::session::{self, Meta, NamespaceFilter, Status};
use crate::{Babysit, SessionInfo, run};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::DirEntryExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const EVENTS_PROTOCOL: u32 = 1;

#[derive(Deserialize)]
struct SyncRequest {
    sync: u64,
}

impl Babysit {
    pub async fn events(&self, filter: &NamespaceFilter, interval: &str) -> Result<()> {
        let period = run::parse_duration(interval)?;
        ensure!(!period.is_zero(), "events interval must be positive");
        let mut input = BufReader::new(tokio::io::stdin()).lines();
        let mut output = tokio::io::stdout();
        emit(&mut output, json!({"type": "hello", "protocol": EVENTS_PROTOCOL, "version": env!("CARGO_PKG_VERSION")})).await?;

        let (mut registry, sessions, _) = Registry::new(filter.clone()).scan(self, true).await?;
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
            // A sync re-checks every session, so that `synced` covers any
            // change made before the request, marked or not.
            let (next, changed, removed) = registry.scan(self, sync.is_some()).await?;
            registry = next;
            for session in changed {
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
/// live sessions:
/// - A finished session (terminal state, files read successfully) is settled.
///   Its files only change through a note, a title or a removal, so a scan
///   skips it without any syscall. Notes, titles and removals rewrite the
///   registry marker
///   ([`session::mark_registry_changed`]); a changed marker, a sync request,
///   and a periodic sweep re-check every settled session's file stamps.
/// - The sessions directory is listed only when its own stamp changed (a
///   session was added or removed) or is too recent to trust. A directory
///   replaced under the same id shows as a new inode in the listing.
/// - Live sessions are checked every scan: their file stamps, and whether the
///   owner died without updating status.json.
///
/// A session's namespace is fixed in its metadata, so a session outside
/// `filter` is remembered by its directory and never re-read.
struct Registry {
    sessions: HashMap<String, CachedSession>,
    /// Sessions outside `filter`.
    excluded: HashMap<String, Excluded>,
    /// Directories without readable metadata yet, retried every scan.
    pending: HashMap<String, Pending>,
    filter: NamespaceFilter,
    /// Stamp of the sessions directory at the last listing, once it is old
    /// enough that any later change alters it.
    listing: Option<FileStamp>,
    /// Contents of the registry marker at the last scan.
    marker: Option<Vec<u8>>,
    /// When every session's stamps were last checked (`None` before the
    /// first scan).
    swept_at: Option<Instant>,
    /// Incremented per scan; entries not seen in a listing were removed.
    generation: u64,
    /// `list`'s cache of finished sessions, during the first scan.
    seed: Option<ListCache>,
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
    info: SessionInfo,
    last_change: DateTime<Utc>,
    owner: Option<u32>,
    cacheable: bool,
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
    changed: Vec<(DateTime<Utc>, SessionInfo)>,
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
            listing: None,
            marker: None,
            swept_at: None,
            generation: 0,
            seed: None,
            counters: Counters::default(),
        }
    }

    /// Bring the registry up to date. `full` lists the directory and
    /// re-checks every session's stamps, as the first scan always does.
    async fn scan(self, bs: &Babysit, full: bool) -> Result<(Self, Vec<SessionInfo>, Vec<String>)> {
        // Batch filesystem work instead of dispatching each operation to the
        // blocking pool separately.
        let bs = bs.clone();
        tokio::task::spawn_blocking(move || self.scan_disk(&bs, full)).await?
    }

    fn scan_disk(
        mut self,
        bs: &Babysit,
        full: bool,
    ) -> Result<(Self, Vec<SessionInfo>, Vec<String>)> {
        self.generation += 1;
        // Read the marker before any session: a note written after this read
        // changes the marker again, so the next scan sees it.
        let marker = fs::read(bs.registry_marker_path()).ok();
        let sweep = full
            || marker != self.marker
            || self
                .swept_at
                .is_none_or(|at| at.elapsed() >= SWEEP_INTERVAL);
        self.marker = marker;
        if sweep {
            self.swept_at = Some(Instant::now());
        }
        // Stat the directory before listing it, so a change during the
        // listing shows as a new stamp next scan.
        let dir = bs.sessions_dir();
        let listing = listing_stamp(&dir);
        let unchanged = !sweep && listing.is_some_and(|(stamp, _)| self.listing == Some(stamp));
        self.listing = listing.and_then(|(stamp, trusted)| trusted.then_some(stamp));

        // Only the first scan reads every session; seed it from `list`'s cache.
        self.seed = (self.generation == 1).then(|| ListCache::load(bs));
        let mut changes = Changes::default();
        if unchanged {
            // No session was added or removed: only live sessions and
            // directories still missing metadata can change.
            let ids: Vec<(String, u64)> = self
                .sessions
                .iter()
                .filter(|(_, session)| !session.settled())
                .map(|(id, session)| (id.clone(), session.dir))
                .chain(self.pending.iter().map(|(id, dir)| (id.clone(), dir.dir)))
                .collect();
            for (id, dir) in ids {
                self.observe(bs, id, dir, false, &mut changes);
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
            for entry in entries.into_iter().flatten() {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let Ok(id) = entry.file_name().into_string() else {
                    continue;
                };
                self.observe(bs, id, entry.ino(), sweep, &mut changes);
            }
            let generation = self.generation;
            self.sessions.retain(|id, session| {
                let present = session.seen == generation;
                if !present {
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

    /// Bring one session directory up to date. `dir` is its inode; `verify`
    /// re-checks the stamps of settled and out-of-scope sessions too.
    fn observe(&mut self, bs: &Babysit, id: String, dir: u64, verify: bool, changes: &mut Changes) {
        let generation = self.generation;
        if let Some(excluded) = self.excluded.get_mut(&id) {
            if excluded.dir == dir
                && (!verify || stamp(&mut self.counters, &bs.meta_path(&id)) == Some(excluded.meta))
            {
                excluded.seen = generation;
                return;
            }
            self.excluded.remove(&id);
        }
        if let Some(old) = self.sessions.get_mut(&id)
            && old.dir == dir
            && old.settled()
            && !verify
        {
            old.seen = generation;
            return;
        }

        let paths = session_paths(bs, &id);
        let files = paths.each_ref().map(|path| stamp(&mut self.counters, path));
        if let Some(old) = self.sessions.get_mut(&id)
            && old.dir == dir
            && old.files == files
            && old.cacheable
        {
            // The worker can die without updating status.json.
            let alive = old.owner.is_some_and(session::is_pid_alive);
            if old.info.alive != alive {
                old.info.set_alive(alive);
                changes.changed.push((old.last_change, old.info.clone()));
            }
            old.seen = generation;
            return;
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
            if let Some(old) = previous {
                changes.removed.push(old.info.id);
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
        let owner = (!status.state.is_terminal()).then_some(meta.babysit_pid);
        let last_change = status.last_change;
        let info = SessionInfo::from_parts(meta, status, note, title);
        if previous.as_ref().is_none_or(|old| old.info != info) {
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
                cacheable,
                seen: generation,
            },
        );
    }
}

async fn emit(output: &mut (impl AsyncWrite + Unpin), event: serde_json::Value) -> Result<()> {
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
            started_at: Utc::now(),
            namespace: None,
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
                started_at: Utc::now(),
                namespace: namespace.map(Into::into),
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
            started_at: Utc::now(),
            namespace: None,
        };
        session::write_meta(bs, &meta).await?;
        let status = Status {
            state,
            exit_code: state.is_terminal().then_some(0),
            ..Status::starting()
        };
        session::write_status(bs, id, &status).await
    }

    fn ids(sessions: &[SessionInfo]) -> Vec<&str> {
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
            4,
            "only the live session's files"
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
        // the next re-check of settled sessions, which covers the title.
        fs::write(bs.title_path("c"), "by hand\n")?;
        let (registry, changed, _) = registry.scan(&bs, false).await?;
        assert!(changed.is_empty());
        let (registry, changed, _) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["c"]);
        assert_eq!(changed[0].title.as_deref(), Some("by hand"));

        // A sync request (a full scan) catches unmarked changes...
        status.exit_code = Some(9);
        session::write_status(&bs, "a", &status).await?;
        let (registry, changed, removed) = registry.scan(&bs, true).await?;
        assert_eq!(ids(&changed), ["a"]);
        assert_eq!(changed[0].exit_code, Some(9));
        assert!(removed.is_empty());
        // ...and so does the periodic sweep.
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
        assert_eq!(snapshot, listed);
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
        assert_eq!(registry.counters.stats - before.stats, 4);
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
