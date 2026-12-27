//! One warm session registry in `babysit serve`, shared by every
//! `babysit events` stream on the machine.
//!
//! A stream that scans the registry itself starts by checking the files of
//! every session ever run, so connecting took longer the more history there
//! was. serve scans once and keeps the rows in memory: a stream that
//! subscribes gets its snapshot from the last completed scan, without
//! waiting for one, and then whatever later scans change.

use crate::Babysit;
use crate::events::{Registry, SyncRequest, emit};
use crate::session::{NamespaceFilter, SessionInfo};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

/// How often serve scans. A stream with a shorter interval scans itself.
pub(crate) const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// How long a stream waits for serve to accept its subscription before it
/// scans the registry itself.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(1);

/// What a stream subscribes to (see [`Babysit::events`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EventsRequest {
    /// The client's babysit version: serve only answers its own, so that
    /// rows always have the fields of the version that asked for them.
    pub version: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub namespace_prefix: Option<String>,
    #[serde(default)]
    pub recent_ms: Option<i64>,
    #[serde(default)]
    pub cmd_max: Option<usize>,
    pub interval_ms: u64,
}

impl EventsRequest {
    pub(crate) fn new(
        filter: &NamespaceFilter,
        recent: Option<chrono::Duration>,
        cmd_max: Option<usize>,
        interval: Duration,
    ) -> Self {
        let (namespace, namespace_prefix) = match filter {
            NamespaceFilter::All => (None, None),
            NamespaceFilter::Exact(name) => (Some(name.clone()), None),
            NamespaceFilter::Prefix(prefix) => (None, Some(prefix.clone())),
        };
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            namespace,
            namespace_prefix,
            recent_ms: recent.map(|window| window.num_milliseconds()),
            cmd_max,
            interval_ms: u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
        }
    }
}

struct Row {
    /// The [`State::version`] that last changed it.
    version: u64,
    finished: bool,
    last_change: DateTime<Utc>,
    info: Arc<SessionInfo>,
}

#[derive(Default)]
struct State {
    rows: HashMap<String, Row>,
    /// Incremented by every scan that changed something.
    version: u64,
    /// Whether a first scan completed.
    loaded: bool,
    /// The last sync ticket a completed scan covers.
    synced: u64,
}

impl State {
    /// Takes over the result of a scan. With `full`, `changed` is every
    /// session there is. A row that did not change keeps its version.
    fn apply(&mut self, changed: Vec<Arc<SessionInfo>>, removed: Vec<String>, full: bool) {
        let version = self.version + 1;
        let mut dirty = false;
        for id in removed {
            dirty |= self.rows.remove(&id).is_some();
        }
        if full {
            let present: HashSet<&str> = changed.iter().map(|info| info.id.as_str()).collect();
            let before = self.rows.len();
            self.rows.retain(|id, _| present.contains(id.as_str()));
            dirty |= self.rows.len() != before;
        }
        for info in changed {
            if self.rows.get(&info.id).is_some_and(|row| row.info == info) {
                continue;
            }
            dirty = true;
            let last_change = DateTime::parse_from_rfc3339(&info.last_change)
                .map_or_else(|_| Utc::now(), |at| at.with_timezone(&Utc));
            self.rows.insert(
                info.id.clone(),
                Row {
                    version,
                    finished: !matches!(info.state.as_str(), "starting" | "running"),
                    last_change,
                    info,
                },
            );
        }
        if dirty {
            self.version = version;
        }
        self.loaded = true;
    }
}

/// The shared registry. [`Feed::run`] keeps it up to date.
pub(crate) struct Feed {
    state: Mutex<State>,
    /// Incremented after every scan.
    scans: watch::Sender<u64>,
    /// The last sync ticket handed out: a scan that starts after it
    /// re-checks every session.
    syncs: watch::Sender<u64>,
}

impl Feed {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::default(),
            scans: watch::Sender::new(0),
            syncs: watch::Sender::new(0),
        }
    }

    /// Scans the registry forever.
    pub(crate) async fn run(&self, bs: &Babysit, log: impl Fn(String)) {
        let mut syncs = self.syncs.subscribe();
        let mut registry = None;
        let mut failing = false;
        loop {
            let ticket = *syncs.borrow_and_update();
            let sync = ticket > self.state.lock().unwrap().synced;
            // A failed scan loses the registry: the next one starts over,
            // and its result is every session.
            let full = registry.is_none();
            let current: Registry = registry.take().unwrap_or_default();
            match current.scan(bs, full || sync).await {
                Ok((next, changed, removed)) => {
                    registry = Some(next);
                    failing = false;
                    let mut state = self.state.lock().unwrap();
                    state.apply(changed, removed, full);
                    state.synced = ticket;
                    drop(state);
                    self.scans.send_modify(|scans| *scans += 1);
                }
                Err(error) => {
                    if !failing {
                        log(format!("scanning the sessions failed: {error:#}; retrying"));
                    }
                    failing = true;
                    tokio::time::sleep(SCAN_INTERVAL).await;
                    continue;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(SCAN_INTERVAL) => {}
                _ = syncs.changed() => {}
            }
        }
    }

    /// Why `request` cannot be served from here, if so.
    pub(crate) fn refuses(&self, request: &EventsRequest) -> Option<String> {
        if request.version != env!("CARGO_PKG_VERSION") {
            return Some(format!("serve is babysit {}", env!("CARGO_PKG_VERSION")));
        }
        (!self.state.lock().unwrap().loaded).then(|| "the sessions are not loaded yet".into())
    }

    /// Returns once a scan that started after this call re-checked every
    /// session.
    async fn sync(&self) {
        let mut scans = self.scans.subscribe();
        let mut ticket = 0;
        self.syncs.send_modify(|last| {
            *last += 1;
            ticket = *last;
        });
        while self.state.lock().unwrap().synced < ticket {
            if scans.changed().await.is_err() {
                return;
            }
        }
    }

    /// Streams the snapshot and then the changes `request` asks for to
    /// `client`, until it closes its side.
    pub(crate) async fn serve<S>(&self, client: S, request: &EventsRequest) -> Result<()>
    where
        S: AsyncRead + AsyncWrite,
    {
        let (input, mut output) = tokio::io::split(client);
        let mut input = BufReader::new(input).lines();
        let mut cursor = Cursor::new(request)?;
        let (snapshot, _) = cursor.advance(&self.state.lock().unwrap());
        emit(
            &mut output,
            json!({"type": "snapshot", "sessions": cursor.shorten(snapshot)}),
        )
        .await?;
        let period = Duration::from_millis(request.interval_ms).max(SCAN_INTERVAL);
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
            if sync.is_some() {
                self.sync().await;
            }
            let (changed, removed) = cursor.advance(&self.state.lock().unwrap());
            for session in cursor.shorten(changed) {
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

/// What one stream has been told.
struct Cursor {
    filter: NamespaceFilter,
    recent: Option<chrono::Duration>,
    cmd_max: Option<usize>,
    /// The [`State::version`] it is up to date with.
    version: Option<u64>,
    reported: HashSet<String>,
}

impl Cursor {
    fn new(request: &EventsRequest) -> Result<Self> {
        Ok(Self {
            filter: NamespaceFilter::from_flags(
                request.namespace.clone(),
                request.namespace_prefix.clone(),
            )?,
            recent: request.recent_ms.map(chrono::Duration::milliseconds),
            cmd_max: request.cmd_max,
            version: None,
            reported: HashSet::new(),
        })
    }

    /// The sessions to report as changed (most recently active first) and as
    /// removed since the last call. A session once reported stays reported
    /// after it leaves the recent window.
    fn advance(&mut self, state: &State) -> (Vec<Arc<SessionInfo>>, Vec<String>) {
        if self.version == Some(state.version) {
            return Default::default();
        }
        let cutoff = self.recent.map(|window| Utc::now() - window);
        let in_scope = |row: &Row| self.filter.matches(row.info.namespace.as_deref());
        let removed: Vec<String> = self
            .reported
            .iter()
            .filter(|id| !state.rows.get(*id).is_some_and(in_scope))
            .cloned()
            .collect();
        let mut changed: Vec<&Row> = state
            .rows
            .iter()
            .filter(|(id, row)| {
                self.version.is_none_or(|seen| row.version > seen)
                    && in_scope(row)
                    && (!row.finished
                        || cutoff.is_none_or(|cutoff| row.last_change >= cutoff)
                        || self.reported.contains(*id))
            })
            .map(|(_, row)| row)
            .collect();
        changed.sort_by_key(|row| std::cmp::Reverse(row.last_change));
        let changed: Vec<_> = changed.into_iter().map(|row| row.info.clone()).collect();
        for id in &removed {
            self.reported.remove(id);
        }
        self.reported
            .extend(changed.iter().map(|info| info.id.clone()));
        self.version = Some(state.version);
        (changed, removed)
    }

    fn shorten(&self, sessions: Vec<Arc<SessionInfo>>) -> Vec<SessionInfo> {
        sessions
            .into_iter()
            .map(|info| {
                let mut info = Arc::unwrap_or_clone(info);
                info.truncate_cmd(self.cmd_max);
                info
            })
            .collect()
    }
}

/// Subscribes to the local serve. Fails when there is none, or it cannot
/// answer `request` (another version, or still loading).
pub(crate) async fn subscribe(bs: &Babysit, request: EventsRequest) -> Result<UnixStream> {
    use crate::tailnet::{ExecReply, LocalRequest, frame};
    let subscribe = async {
        let mut stream = UnixStream::connect(bs.serve_socket_path()).await?;
        frame::write_line(&mut stream, &LocalRequest::Events(request)).await?;
        let Some(line) = frame::read_line(&mut stream).await? else {
            bail!("serve does not know this request");
        };
        let reply: ExecReply = serde_json::from_str(&line)?;
        if !reply.ok {
            bail!(reply.error.unwrap_or_default());
        }
        Ok(stream)
    };
    tokio::time::timeout(SUBSCRIBE_TIMEOUT, subscribe).await?
}

/// Copies the events of a subscription to `output` and the requests on
/// `input` to serve, until either ends or babysit is replaced on disk (see
/// [`Babysit::events`]). When serve goes away the stream ends like after an
/// upgrade, and the client reconnects.
pub(crate) async fn relay<R, W>(
    stream: UnixStream,
    input: &mut tokio::io::Lines<R>,
    output: &mut W,
) -> Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut events, mut requests) = stream.into_split();
    let exe = crate::exe::ExeWatch::new();
    let mut ticker = tokio::time::interval(SCAN_INTERVAL);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if exe.replaced() {
                    return Ok(());
                }
            }
            read = events.read(&mut buffer) => {
                let n = read.unwrap_or(0);
                if n == 0 {
                    return Ok(());
                }
                output.write_all(&buffer[..n]).await?;
                output.flush().await?;
            }
            line = input.next_line() => {
                let Some(line) = line? else { return Ok(()); };
                if requests.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, state: &str, age_secs: i64) -> Arc<SessionInfo> {
        let at = (Utc::now() - chrono::Duration::seconds(age_secs)).to_rfc3339();
        Arc::new(SessionInfo {
            id: id.into(),
            namespace: Some(format!("ns/{id}")),
            parent: None,
            cwd: None,
            cmd: vec!["a long command".into()],
            state: state.into(),
            alive: state == "running",
            status: state.into(),
            exit_code: None,
            note: None,
            title: None,
            activity: None,
            started_at: at.clone(),
            last_change: at,
        })
    }

    fn noted(info: &Arc<SessionInfo>) -> Arc<SessionInfo> {
        let mut info = SessionInfo::clone(info);
        info.note = Some("note".into());
        Arc::new(info)
    }

    fn request() -> EventsRequest {
        EventsRequest::new(&NamespaceFilter::All, None, None, SCAN_INTERVAL)
    }

    fn ids(sessions: &[Arc<SessionInfo>]) -> Vec<&str> {
        sessions.iter().map(|info| info.id.as_str()).collect()
    }

    #[test]
    fn a_cursor_reports_each_change_once() {
        let mut state = State::default();
        let (old, new) = (info("old", "exited", 100), info("new", "running", 1));
        state.apply(vec![old.clone(), new.clone()], vec![], true);
        let mut cursor = Cursor::new(&request()).unwrap();
        assert_eq!(ids(&cursor.advance(&state).0), ["new", "old"]);
        assert_eq!(cursor.advance(&state), (vec![], vec![]));

        // Two scans between two calls: both changes are reported.
        state.apply(vec![noted(&old)], vec![], false);
        state.apply(vec![noted(&new)], vec![], false);
        assert_eq!(ids(&cursor.advance(&state).0), ["new", "old"]);

        state.apply(vec![], vec!["old".into()], false);
        assert_eq!(cursor.advance(&state), (vec![], vec!["old".to_string()]));
        assert_eq!(cursor.advance(&state), (vec![], vec![]));
    }

    #[test]
    fn a_rescan_from_scratch_reports_only_differences() {
        let mut state = State::default();
        let (a, b) = (info("a", "exited", 2), info("b", "exited", 1));
        state.apply(vec![a.clone(), b], vec![], true);
        let mut cursor = Cursor::new(&request()).unwrap();
        cursor.advance(&state);
        state.apply(vec![a, info("c", "running", 0)], vec![], true);
        let (changed, removed) = cursor.advance(&state);
        assert_eq!(ids(&changed), ["c"]);
        assert_eq!(removed, ["b"]);
    }

    #[test]
    fn the_recent_window_leaves_out_old_finished_sessions() {
        let mut state = State::default();
        let old = info("old", "exited", 100);
        state.apply(
            vec![
                old.clone(),
                info("dead", "running", 100),
                info("new", "exited", 1),
            ],
            vec![],
            true,
        );
        let mut cursor = Cursor::new(&EventsRequest {
            recent_ms: Some(10_000),
            ..request()
        })
        .unwrap();
        assert_eq!(ids(&cursor.advance(&state).0), ["new", "dead"]);
        // Neither a note on a session never reported nor its removal shows.
        state.apply(vec![noted(&old)], vec![], false);
        assert_eq!(cursor.advance(&state), (vec![], vec![]));
        state.apply(vec![], vec!["old".into()], false);
        assert_eq!(cursor.advance(&state), (vec![], vec![]));
        // A reported session stays reported once it is old.
        state.apply(vec![info("dead", "exited", 90)], vec![], false);
        assert_eq!(ids(&cursor.advance(&state).0), ["dead"]);
    }

    #[test]
    fn the_namespace_filter_and_cmd_max_apply() {
        let mut state = State::default();
        state.apply(
            vec![info("a", "running", 1), info("b", "running", 1)],
            vec![],
            true,
        );
        let mut cursor = Cursor::new(&EventsRequest {
            namespace: Some("ns/a".into()),
            cmd_max: Some(1),
            ..request()
        })
        .unwrap();
        let (changed, _) = cursor.advance(&state);
        assert_eq!(ids(&changed), ["a"]);
        assert_eq!(cursor.shorten(changed)[0].cmd, ["a…"]);
    }

    #[tokio::test]
    async fn a_feed_streams_a_registry() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "babysit-feed-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap(),
        ));
        let bs = Babysit::new(&root);
        let write = async |id: &str| {
            let meta = crate::session::Meta {
                id: id.into(),
                cmd: vec!["true".into()],
                babysit_pid: std::process::id(),
                babysit_start: None,
                started_at: Utc::now(),
                namespace: None,
                parent: None,
                cwd: None,
            };
            crate::session::write_meta(&bs, &meta).await?;
            let mut status = crate::session::Status::starting();
            status.state = crate::session::State::Exited;
            status.exit_code = Some(0);
            crate::session::write_status(&bs, id, &status).await
        };
        write("first").await?;

        let feed = Arc::new(Feed::new());
        assert!(feed.refuses(&request()).is_some(), "not loaded yet");
        let runner = tokio::spawn({
            let (feed, bs) = (feed.clone(), bs.clone());
            async move { feed.run(&bs, |_| {}).await }
        });
        let mut scans = feed.scans.subscribe();
        scans.wait_for(|scans| *scans > 0).await?;
        assert!(feed.refuses(&request()).is_none());
        assert!(
            feed.refuses(&EventsRequest {
                version: "0.0.0".into(),
                ..request()
            })
            .is_some()
        );

        let (client, server) = tokio::io::duplex(64 * 1024);
        let serving = tokio::spawn({
            let feed = feed.clone();
            async move { feed.serve(server, &request()).await }
        });
        let (events, mut requests) = tokio::io::split(client);
        let mut events = BufReader::new(events).lines();
        let mut next = async || -> Result<serde_json::Value> {
            Ok(serde_json::from_str(&events.next_line().await?.unwrap())?)
        };
        let snapshot = next().await?;
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["sessions"][0]["id"], "first");

        // A sync covers what was written before it.
        write("second").await?;
        requests.write_all(b"{\"sync\":7}\n").await?;
        let changed = next().await?;
        assert_eq!(changed["type"], "changed");
        assert_eq!(changed["session"]["id"], "second");
        assert_eq!(next().await?, json!({"type": "synced", "sync": 7}));

        requests.shutdown().await?;
        serving.await??;
        runner.abort();
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
