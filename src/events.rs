//! Machine-readable registry observation over a single local or SSH connection.

use crate::session::{self, Meta, NamespaceFilter, Status};
use crate::{Babysit, SessionInfo, run};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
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

        let (mut registry, sessions, _) = Registry::new(filter.clone()).scan(self).await?;
        emit(
            &mut output,
            json!({"type": "snapshot", "sessions": sessions}),
        )
        .await?;
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let sync = tokio::select! {
                _ = ticker.tick() => None,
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
            let (next, changed, removed) = registry.scan(self).await?;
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

/// Cached sessions matching `filter`. A session's namespace is fixed in its
/// metadata, so a cache hit (unchanged stamps) never needs re-filtering.
#[derive(Default)]
struct Registry {
    sessions: HashMap<String, CachedSession>,
    /// Sessions outside `filter`, keyed by id with their meta.json stamp, so
    /// a shared root does not re-read other namespaces' metadata every scan.
    excluded: HashMap<String, FileStamp>,
    filter: NamespaceFilter,
}

struct CachedSession {
    files: [Option<FileStamp>; 4],
    info: SessionInfo,
    last_change: DateTime<Utc>,
    owner: Option<u32>,
    cacheable: bool,
}

// ctime catches in-place edits even when mtime is preserved; device and inode
// distinguish replacements (including prune followed by reusing an ID).
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp(u64, u64, i64, i64);

fn stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    Some(FileStamp(
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

impl Registry {
    fn new(filter: NamespaceFilter) -> Self {
        Self {
            sessions: HashMap::new(),
            excluded: HashMap::new(),
            filter,
        }
    }

    async fn scan(self, bs: &Babysit) -> Result<(Self, Vec<SessionInfo>, Vec<String>)> {
        // Batch filesystem work instead of dispatching each operation to the
        // blocking pool separately, and only read files when a stamp changes.
        let bs = bs.clone();
        tokio::task::spawn_blocking(move || self.scan_disk(&bs)).await?
    }

    fn scan_disk(mut self, bs: &Babysit) -> Result<(Self, Vec<SessionInfo>, Vec<String>)> {
        let dir = bs.sessions_dir();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading registry {}", dir.display()));
            }
        };
        let mut next = HashMap::with_capacity(self.sessions.len());
        let mut excluded = HashMap::new();
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        for entry in entries.into_iter().flatten() {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            let paths = [
                bs.meta_path(&id),
                bs.status_path(&id),
                bs.note_path(&id),
                bs.title_path(&id),
            ];
            let files = paths.each_ref().map(|path| stamp(path));
            if let Some(old) = self.excluded.remove(&id)
                && files[0].as_ref() == Some(&old)
            {
                excluded.insert(id, old);
                continue;
            }
            let previous = self.sessions.remove(&id);
            let cached = match previous {
                Some(mut old) if old.files == files && old.cacheable => {
                    // The worker can die without updating status.json.
                    let alive = old.owner.is_some_and(session::is_pid_alive);
                    if old.info.alive != alive {
                        old.info.set_alive(alive);
                        changed.push((old.last_change, old.info.clone()));
                    }
                    next.insert(id, old);
                    continue;
                }
                previous => {
                    let Some(meta) = read_json::<Meta>(&paths[0]) else {
                        if let Some(old) = previous {
                            removed.push(old.info.id);
                        }
                        continue;
                    };
                    if !self.filter.matches(meta.namespace.as_deref()) {
                        // Out of scope (possibly a replacement that reused an
                        // id from a matching session).
                        if let Some(old) = previous {
                            removed.push(old.info.id);
                        }
                        // Stamp taken before the read: a concurrent rewrite
                        // only causes one extra read next scan.
                        if let Some(meta_stamp) = files[0] {
                            excluded.insert(id, meta_stamp);
                        }
                        continue;
                    }
                    let status = read_json::<Status>(&paths[1]);
                    let note = fs::read(&paths[2])
                        .ok()
                        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string());
                    let title_bytes = fs::read(&paths[3]).ok();
                    // Retry failed reads of files that exist (e.g. a concurrent write).
                    let cacheable = (status.is_some() || files[1].is_none())
                        && (note.is_some() || files[2].is_none())
                        && (title_bytes.is_some() || files[3].is_none());
                    let title = title_bytes.and_then(|bytes| session::title_from_bytes(&bytes));
                    let status = status.unwrap_or(Status {
                        last_change: meta.started_at,
                        ..Status::starting()
                    });
                    let owner = (!status.state.is_terminal()).then_some(meta.babysit_pid);
                    let last_change = status.last_change;
                    let info = SessionInfo::from_parts(meta, status, note, title);
                    if previous.as_ref().is_none_or(|old| old.info != info) {
                        changed.push((last_change, info.clone()));
                    }
                    CachedSession {
                        files,
                        info,
                        last_change,
                        owner,
                        cacheable,
                    }
                }
            };
            next.insert(id, cached);
        }
        removed.extend(self.sessions.into_values().map(|old| old.info.id));
        changed.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
        Ok((
            Self {
                sessions: next,
                excluded,
                filter: self.filter,
            },
            changed.into_iter().map(|(_, info)| info).collect(),
            removed,
        ))
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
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

        fs::remove_dir_all(bs.session_dir(id))?;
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
        let (registry, snapshot, _) = Registry::new(filter).scan(&bs).await?;
        let ids: Vec<_> = snapshot.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["mine"]);
        assert_eq!(snapshot[0].namespace.as_deref(), Some("pi/a"));
        assert_eq!(registry.excluded.len(), 2);

        // Unchanged out-of-scope sessions stay cached and silent.
        let (registry, changed, removed) = registry.scan(&bs).await?;
        assert!(changed.is_empty() && removed.is_empty());

        // An id reused by another namespace leaves the stream as `removed`.
        fs::remove_dir_all(bs.session_dir("mine"))?;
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
}
