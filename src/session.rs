use crate::cache::{Finished, ListCache, session_stamps};
use crate::paths::Babysit;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Session metadata. Only the parent can change after launch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub cmd: Vec<String>,
    pub babysit_pid: u32,
    pub started_at: DateTime<Utc>,
    /// Optional grouping label (`run --namespace`, `$BABYSIT_NAMESPACE`).
    /// Fixed for the session's lifetime; absent in pre-namespace metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// The current parent, initially the `$BABYSIT_SESSION_ID` inherited by `run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The working directory the command was started in. Absent in
    /// metadata written before babysit 0.26.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// Maximum namespace length in bytes.
const MAX_NAMESPACE_LEN: usize = 128;

/// Reject namespaces that are empty, overlong, or contain characters outside
/// ASCII letters, digits, `-`, `_`, `.`, `/`, `:`. Keeps them safe to show in
/// tables and to pass through shells and SSH unquoted.
pub fn validate_namespace(namespace: &str) -> Result<()> {
    if namespace.is_empty() {
        return Err(anyhow!("namespace must not be empty"));
    }
    if namespace.len() > MAX_NAMESPACE_LEN {
        return Err(anyhow!(
            "namespace too long (max {MAX_NAMESPACE_LEN} characters)"
        ));
    }
    if !namespace
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
    {
        return Err(anyhow!(
            "namespace may only contain ASCII letters, digits, `-`, `_`, `.`, `/`, `:`"
        ));
    }
    Ok(())
}

/// Selects sessions by namespace. The default matches every session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NamespaceFilter {
    /// Every session, with or without a namespace.
    #[default]
    All,
    /// Sessions whose namespace equals this value.
    Exact(String),
    /// Sessions whose namespace starts with this value.
    Prefix(String),
}

impl NamespaceFilter {
    /// Build a filter from the CLI's mutually exclusive flags.
    pub fn from_flags(exact: Option<String>, prefix: Option<String>) -> Result<Self> {
        match (exact, prefix) {
            (Some(_), Some(_)) => Err(anyhow!(
                "--namespace and --namespace-prefix are mutually exclusive"
            )),
            (Some(namespace), None) => {
                validate_namespace(&namespace)?;
                Ok(Self::Exact(namespace))
            }
            (None, Some(prefix)) => {
                validate_namespace(&prefix)?;
                Ok(Self::Prefix(prefix))
            }
            (None, None) => Ok(Self::All),
        }
    }

    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    pub fn matches(&self, namespace: Option<&str>) -> bool {
        match self {
            Self::All => true,
            Self::Exact(want) => namespace == Some(want.as_str()),
            Self::Prefix(prefix) => namespace.is_some_and(|ns| ns.starts_with(prefix.as_str())),
        }
    }
}

#[derive(Serialize)]
struct StoredMeta<'a> {
    #[serde(flatten)]
    meta: &'a Meta,
    tty: bool,
    /// The initial terminal size; a later resize is in the `size` file.
    size: TermSize,
}

/// A terminal size, as stored in `meta.json` and the `size` file.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct TermSize {
    cols: u16,
    rows: u16,
}

impl TermSize {
    fn valid(self) -> Option<(u16, u16)> {
        (self.cols > 0 && self.rows > 0).then_some((self.cols, self.rows))
    }
}

#[derive(Deserialize)]
struct StoredSize {
    size: Option<TermSize>,
}

#[derive(Deserialize)]
struct StoredTty {
    #[serde(default = "default_tty")]
    tty: bool,
}

fn default_tty() -> bool {
    true
}

/// Live state, updated as the wrapped command transitions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    pub child_pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub last_change: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Starting,
    Running,
    Exited,
    Killed,
}

impl State {
    /// True once the wrapped command has finished (exited or killed). A
    /// terminal state is final: `status`/`log` then read from disk without
    /// needing the worker alive.
    pub fn is_terminal(self) -> bool {
        matches!(self, State::Exited | State::Killed)
    }
}

impl Status {
    pub fn starting() -> Self {
        Self {
            state: State::Starting,
            child_pid: None,
            exit_code: None,
            last_change: Utc::now(),
        }
    }
}

/// A single session, flattened to plain data (no printing, no exit codes). The
/// in-process equivalent of one row of `babysit ls --json`, returned by
/// [`Babysit::list_sessions`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub namespace: Option<String>,
    /// The current parent, if any (see [`Meta::parent`]).
    pub parent: Option<String>,
    /// Where the command was started, if recorded (see [`Meta::cwd`]).
    pub cwd: Option<PathBuf>,
    pub cmd: Vec<String>,
    pub state: String,
    pub alive: bool,
    /// What a client should show: `starting`, `running`, `dead` (the owner
    /// died without recording an exit), `exited` or `killed`.
    pub status: String,
    pub exit_code: Option<i32>,
    pub note: Option<String>,
    /// Human-readable title (`run --title`, `babysit title`), if set.
    pub title: Option<String>,
    /// What the session's program last reported with `babysit activity`.
    /// Only a live session (`alive`) reports one; absent from JSON otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<Activity>,
    pub started_at: String,
    pub last_change: String,
}

impl SessionInfo {
    pub(crate) fn from_parts(
        meta: Meta,
        status: Status,
        note: Option<String>,
        title: Option<String>,
        activity: Option<Activity>,
    ) -> Self {
        let alive = is_owner_alive(&meta, &status);
        Self {
            activity: live_activity(activity, alive),
            alive,
            status: status_str(status.state, alive).to_string(),
            state: state_str(status.state).to_string(),
            id: meta.id,
            namespace: meta.namespace,
            parent: meta.parent,
            cwd: meta.cwd,
            cmd: meta.cmd,
            exit_code: status.exit_code,
            note,
            title,
            started_at: meta.started_at.to_rfc3339(),
            last_change: status.last_change.to_rfc3339(),
        }
    }
}

/// Shorten every element of `cmd` longer than `max` bytes: cut at the last
/// UTF-8 character boundary at or before `max` and append `…`. The number of
/// elements is kept, so a client can still tell the program and its first
/// arguments (`list --cmd-max`, `events --cmd-max`).
pub fn truncate_cmd(cmd: &mut [String], max: usize) {
    for arg in cmd {
        if arg.len() > max {
            let mut end = max;
            while !arg.is_char_boundary(end) {
                end -= 1;
            }
            arg.truncate(end);
            arg.push('…');
        }
    }
}

impl SessionInfo {
    /// Shortens [`Self::cmd`] as [`truncate_cmd`] does, when `max` is set.
    pub fn truncate_cmd(&mut self, max: Option<usize>) {
        if let Some(max) = max {
            truncate_cmd(&mut self.cmd, max);
        }
    }

    /// Records whether the owner is alive, keeping `status` consistent.
    /// `activity` is the stored one, reported only while alive.
    pub(crate) fn set_alive(&mut self, alive: bool, activity: Option<Activity>) {
        self.alive = alive;
        self.activity = live_activity(activity, alive);
        if matches!(self.state.as_str(), "starting" | "running") {
            self.status = if alive {
                self.state.clone()
            } else {
                "dead".into()
            };
        }
    }
}

/// The status a client shows: a live state, `dead` when its owner is gone,
/// or the terminal state.
pub fn status_str(s: State, alive: bool) -> &'static str {
    match s {
        State::Starting | State::Running if !alive => "dead",
        s => state_str(s),
    }
}

fn state_str(s: State) -> &'static str {
    match s {
        State::Starting => "starting",
        State::Running => "running",
        State::Exited => "exited",
        State::Killed => "killed",
    }
}

impl Babysit {
    /// List all sessions in this root, most-recently-active first — the curated,
    /// data-first surface for embedding. Sessions whose metadata can't be read
    /// (mid-write, corrupt) are skipped, exactly like the CLI.
    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.list_sessions_in(&NamespaceFilter::All).await
    }

    /// [`list_sessions`](Self::list_sessions) restricted to `filter`.
    pub async fn list_sessions_in(&self, filter: &NamespaceFilter) -> Result<Vec<SessionInfo>> {
        Ok(session_infos(read_sessions(self, filter, None).await?))
    }
}

/// Parse an age such as `3d` or `12h`, as `prune --older-than` and
/// `--recent` take it.
pub fn parse_age(raw: &str) -> Result<chrono::Duration> {
    Ok(chrono::Duration::from_std(crate::run::parse_duration(
        raw,
    )?)?)
}

/// Whether `list --recent` and `events --recent` report a session with
/// `status` when the window starts at `cutoff`: one that has not finished
/// (starting or running, including a dead one whose owner never recorded an
/// exit), or whose last state change is at or after `cutoff`.
pub fn is_recent(status: &Status, cutoff: DateTime<Utc>) -> bool {
    !status.state.is_terminal() || status.last_change >= cutoff
}

/// The rows of `sessions`, most-recently-active first.
fn session_infos(sessions: Vec<SessionFiles>) -> Vec<SessionInfo> {
    let mut entries: Vec<(Status, SessionFiles)> = sessions
        .into_iter()
        .map(|mut files| {
            let status = status_or_starting(files.status.take(), &files.meta);
            (status, files)
        })
        .collect();
    entries.sort_by_key(|e| std::cmp::Reverse(e.0.last_change));
    entries
        .into_iter()
        .map(|(s, f)| SessionInfo::from_parts(f.meta, s, f.note, f.title, f.activity))
        .collect()
}

/// The status to report for a session whose `status.json` is `status`: a
/// session without one (still starting, or its worker died before writing
/// it) is `starting` as of its start time, so it neither sorts as the most
/// recent session nor changes on every read. Shared by every listing.
pub(crate) fn status_or_starting(status: Option<Status>, meta: &Meta) -> Status {
    status.unwrap_or(Status {
        last_change: meta.started_at,
        ..Status::starting()
    })
}

/// One session as read from disk.
pub(crate) struct SessionFiles {
    pub(crate) meta: Meta,
    /// Absent or unreadable while starting.
    pub(crate) status: Option<Status>,
    pub(crate) note: Option<String>,
    pub(crate) title: Option<String>,
    /// The stored activity, read only for an unfinished session (a finished
    /// one never reports it).
    pub(crate) activity: Option<Activity>,
}

/// Sessions per reader thread below which `read_sessions` stays on one thread.
const SESSIONS_PER_READER: usize = 256;
/// Upper bound on reader threads; the reads are short syscalls, so more threads
/// mostly add contention.
const MAX_READERS: usize = 8;

/// Read every session matching `filter`, in registry (directory) order.
/// With `since`, only sessions [recent](is_recent) as of that cutoff.
/// Sessions whose metadata can't be read (mid-write, corrupt) are skipped.
///
/// All file I/O runs in one blocking task, split across a few threads for
/// large registries: awaiting one `tokio::fs` call per file costs a handoff to
/// the blocking pool per file, which dominated `list` on a loaded host.
/// Finished sessions come from the list cache while their files' stamps match
/// (see `cache.rs`), which avoids opening their files; the cache is rewritten
/// when sessions finished, changed or were removed since.
pub(crate) async fn read_sessions(
    bs: &Babysit,
    filter: &NamespaceFilter,
    since: Option<DateTime<Utc>>,
) -> Result<Vec<SessionFiles>> {
    let bs = bs.clone();
    let filter = filter.clone();
    let (sessions, _cache_hits) = tokio::task::spawn_blocking(move || {
        read_sessions_blocking(&bs, &filter, since, std::time::SystemTime::now())
    })
    .await??;
    Ok(sessions)
}

/// One session directory after a read.
struct Observed {
    id: String,
    /// Its files, if readable and reported.
    files: Option<SessionFiles>,
    /// Its cache entry: the old one on a hit, else a new one if cacheable.
    finished: Option<Finished>,
    hit: bool,
}

/// The sessions matching `filter` (and recent as of `since`, if given), and
/// how many sessions came from the cache.
///
/// `now` must be taken before this call, so that no stat precedes it: a
/// stamp is only cached if it is at least `RACY_MARGIN` older than `now`.
fn read_sessions_blocking(
    bs: &Babysit,
    filter: &NamespaceFilter,
    since: Option<DateTime<Utc>>,
    now: std::time::SystemTime,
) -> Result<(Vec<SessionFiles>, usize)> {
    let ids = list_ids_blocking(bs)?;
    let mut cache = ListCache::load(bs);
    // A session without a readable status is starting, so always recent.
    let reported = |meta: &Meta, status: Option<&Status>| {
        filter.matches(meta.namespace.as_deref())
            && since
                .zip(status)
                .is_none_or(|(cutoff, status)| is_recent(status, cutoff))
    };
    // Every session is read, whatever `filter`, so the cache stays complete;
    // only reported ones are copied out.
    let observe = |id: String| -> Observed {
        let stamps = session_stamps(bs, &id);
        if let Some(finished) = cache.get(&id, &stamps) {
            let files = reported(&finished.meta, Some(&finished.status)).then(|| SessionFiles {
                meta: finished.meta.clone(),
                status: Some(finished.status.clone()),
                note: finished.note.clone(),
                title: finished.title.clone(),
                activity: None,
            });
            return Observed {
                id,
                files,
                finished: None,
                hit: true,
            };
        }
        let Some(meta) = std::fs::read(bs.meta_path(&id))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok())
        else {
            return Observed {
                id,
                files: None,
                finished: None,
                hit: false,
            };
        };
        let status = std::fs::read(bs.status_path(&id))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Status>(&bytes).ok());
        let note = std::fs::read(bs.note_path(&id))
            .ok()
            .map(|bytes| note_text(&bytes));
        // `None` when unreadable, `Some(None)` when read but blank.
        let title = std::fs::read(bs.title_path(&id))
            .ok()
            .map(|bytes| title_from_bytes(&bytes));
        // Only an unfinished session can report its activity, so a finished
        // one costs no extra open.
        let activity = status
            .as_ref()
            .is_none_or(|status| !status.state.is_terminal())
            .then(|| std::fs::read(bs.activity_path(&id)).ok())
            .flatten()
            .and_then(|bytes| Activity::from_bytes(&bytes));
        let finished = Finished::new(
            stamps,
            now,
            &meta,
            status.as_ref(),
            note.as_ref(),
            title.as_ref().map(Option::as_ref),
        );
        Observed {
            id,
            files: reported(&meta, status.as_ref()).then(|| SessionFiles {
                meta,
                status,
                note,
                title: title.flatten(),
                activity,
            }),
            finished,
            hit: false,
        }
    };
    let observed = map_in_parallel(ids, &observe);

    let hits = observed.iter().filter(|o| o.hit).count();
    let added = observed.iter().any(|o| o.finished.is_some());
    // Rewrite when a session finished, or a cached one was removed or changed.
    let save = added || hits != cache.len();
    let mut sessions = Vec::with_capacity(observed.len());
    let mut finished = HashMap::new();
    for observed in observed {
        if save {
            let entry = if observed.hit {
                cache.take(&observed.id)
            } else {
                observed.finished
            };
            if let Some(entry) = entry {
                finished.insert(observed.id, entry);
            }
        }
        sessions.extend(observed.files);
    }
    if save {
        // Best effort: a read-only root still lists, just without the cache.
        let _ = ListCache::new(finished).save(bs);
    }
    Ok((sessions, hits))
}

/// `items.map(f)` in order, split across a few scoped threads when there are
/// many items.
fn map_in_parallel<T: Send, U: Send>(items: Vec<T>, f: &(impl Fn(T) -> U + Sync)) -> Vec<U> {
    let readers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(MAX_READERS)
        .min(items.len().div_ceil(SESSIONS_PER_READER))
        .max(1);
    if readers == 1 {
        return items.into_iter().map(f).collect();
    }
    let per_reader = items.len().div_ceil(readers);
    let mut chunks = Vec::with_capacity(readers);
    let mut items = items.into_iter();
    loop {
        let chunk: Vec<T> = items.by_ref().take(per_reader).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push(chunk);
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| scope.spawn(move || chunk.into_iter().map(f).collect::<Vec<_>>()))
            .collect();
        // Joined in chunk order, so the result keeps the input order.
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// True if `pid` corresponds to a process this user can see.
///
/// Used to distinguish a session whose babysit owner is still running from
/// one whose owner died (crash, kill -9, reboot) without writing a terminal
/// state. Subject to PID reuse, but in practice good enough for display.
pub fn is_pid_alive(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    matches!(
        kill(Pid::from_raw(pid as i32), None),
        Ok(_) | Err(Errno::EPERM)
    )
}

/// True while the wrapped command's babysit owner is still running: a terminal
/// state is never alive; otherwise the owner pid must exist. Canonical check
/// shared by the CLI (`sub::list`) and the library API (`list_sessions`) so the
/// two can never drift.
pub fn is_owner_alive(meta: &Meta, status: &Status) -> bool {
    matches!(status.state, State::Starting | State::Running) && is_pid_alive(meta.babysit_pid)
}

/// Resolve the session id for a new run: validate a user-supplied `--id`,
/// or auto-generate a unique one when none was given.
pub async fn make_id(bs: &Babysit, requested: Option<String>) -> Result<String> {
    match requested {
        Some(id) => {
            validate_id(&id)?;
            let dir = bs.session_dir(&id);
            if tokio::fs::try_exists(&dir).await.unwrap_or(false) {
                return Err(anyhow!(
                    "session `{id}` already exists; pick another --id or run `babysit prune`"
                ));
            }
            Ok(id)
        }
        None => Ok(new_unique_id(bs).await),
    }
}

/// Only the detached worker that atomically claims the directory may start a child.
pub(crate) async fn claim_worker_id(bs: &Babysit, id: &str) -> Result<()> {
    validate_id(id)?;
    tokio::fs::create_dir_all(bs.sessions_dir()).await?;
    tokio::fs::create_dir(bs.session_dir(id))
        .await
        .with_context(|| format!("claiming session `{id}`"))
}

/// Reject ids that aren't safe as a directory name. Keeps a user-supplied
/// `--id` from escaping the sessions directory (path traversal).
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(anyhow!("session id must not be empty"));
    }
    if id.len() > 64 {
        return Err(anyhow!("session id too long (max 64 characters)"));
    }
    if id == "." || id == ".." {
        return Err(anyhow!("`.` and `..` are not valid session ids"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(anyhow!(
            "session id may only contain ASCII letters, digits, `-`, `_`, `.`"
        ));
    }
    Ok(())
}

/// Length of a generated session id.
const ID_LEN: usize = 12;
/// The characters of a generated session id: lowercase letters and digits,
/// easy to read and to type, and never taken for an option.
const ID_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Generate a random session id, unique across hosts in practice (36^12
/// ids, as nanoid does with a custom alphabet): a session's `parent` names
/// it by its id alone.
pub fn new_id() -> String {
    let mut out = String::with_capacity(ID_LEN);
    while out.len() < ID_LEN {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).expect("the OS random source is available");
        // Bytes past the largest multiple of 36 are dropped, so every
        // character is equally likely.
        for b in bytes {
            if out.len() < ID_LEN && usize::from(b) < 252 {
                out.push(ID_ALPHABET[usize::from(b) % 36] as char);
            }
        }
    }
    out
}

/// Generate an id that no session directory here has (a collision is
/// practically impossible, but would clobber another session's files).
pub async fn new_unique_id(bs: &Babysit) -> String {
    loop {
        let id = new_id();
        if !tokio::fs::try_exists(bs.session_dir(&id))
            .await
            .unwrap_or(false)
        {
            return id;
        }
    }
}

pub async fn write_meta(bs: &Babysit, meta: &Meta) -> Result<()> {
    write_meta_json(bs, meta, serde_json::to_vec_pretty(meta)?).await
}

/// Write a worker's `meta.json`: `meta`, whether the command has a PTY, and
/// its initial terminal size `(cols, rows)`.
pub(crate) async fn write_meta_with_tty(
    bs: &Babysit,
    meta: &Meta,
    tty: bool,
    (cols, rows): (u16, u16),
) -> Result<()> {
    let stored = StoredMeta {
        meta,
        tty,
        size: TermSize { cols, rows },
    };
    write_meta_json(bs, meta, serde_json::to_vec_pretty(&stored)?).await
}

/// `<session_dir>/size`: the terminal size after the last resize.
fn size_path(bs: &Babysit, id: &str) -> PathBuf {
    bs.session_dir(id).join("size")
}

/// Record a resize of a session's terminal to `(cols, rows)`, so a screenshot
/// rendered from the log after the worker is gone uses the size the command
/// last drew at. Written atomically (temp file + rename).
pub(crate) async fn write_size(bs: &Babysit, id: &str, (cols, rows): (u16, u16)) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let path = size_path(bs, id);
    let tmp = bs.session_dir(id).join(format!(
        ".size.{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    tokio::fs::write(&tmp, serde_json::to_vec(&TermSize { cols, rows })?).await?;
    if let Err(error) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error.into());
    }
    Ok(())
}

/// A session's last terminal size `(cols, rows)`: the last recorded resize,
/// else the initial size from `meta.json`. `None` when neither is recorded
/// (sessions started by older versions).
pub async fn read_size(bs: &Babysit, id: &str) -> Option<(u16, u16)> {
    if let Ok(bytes) = tokio::fs::read(size_path(bs, id)).await
        && let Some(size) = serde_json::from_slice::<TermSize>(&bytes)
            .ok()
            .and_then(TermSize::valid)
    {
        return Some(size);
    }
    let bytes = read_meta_bytes(bs, id).await.ok()?;
    serde_json::from_slice::<StoredSize>(&bytes)
        .ok()?
        .size?
        .valid()
}

async fn write_meta_json(bs: &Babysit, meta: &Meta, json: Vec<u8>) -> Result<()> {
    let dir = bs.session_dir(&meta.id);
    tokio::fs::create_dir_all(&dir).await?;
    tokio::fs::write(bs.meta_path(&meta.id), json).await?;
    Ok(())
}

pub async fn write_status(bs: &Babysit, id: &str, status: &Status) -> Result<()> {
    let path = bs.status_path(id);
    let json = serde_json::to_vec_pretty(status)?;
    // Write atomically via rename to avoid torn reads.
    let tmp = path.with_extension("json.tmp");
    tokio::fs::write(&tmp, json).await?;
    tokio::fs::rename(&tmp, &path).await?;
    Ok(())
}

pub async fn read_meta(bs: &Babysit, id: &str) -> Result<Meta> {
    let bytes = read_meta_bytes(bs, id).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(crate) async fn read_tty(bs: &Babysit, id: &str) -> Result<bool> {
    let bytes = read_meta_bytes(bs, id).await?;
    Ok(serde_json::from_slice::<StoredTty>(&bytes)?.tty)
}

async fn read_meta_bytes(bs: &Babysit, id: &str) -> Result<Vec<u8>> {
    tokio::fs::read(bs.meta_path(id))
        .await
        .with_context(|| format!("reading meta for {id}"))
}

pub async fn read_status(bs: &Babysit, id: &str) -> Result<Status> {
    let bytes = tokio::fs::read(bs.status_path(id))
        .await
        .with_context(|| format!("reading status for {id}"))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Change only the parent link. The worker keeps its own session id and control socket.
pub(crate) async fn write_parent(bs: &Babysit, id: &str, parent: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;

    // Two concurrent changes must not each pass the cycle check against the old tree.
    let dir = bs.sessions_dir();
    let _registry = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let registry = std::fs::File::open(dir)?;
        registry.lock()?;
        Ok(registry)
    })
    .await?
    .context("locking the session tree")?;

    // Check the stored ids too: a case-insensitive filesystem accepts aliases.
    // Meta omits stored fields such as tty and size. Keep those and unknown fields.
    let mut stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&read_meta_bytes(bs, id).await?)?;
    if stored.get("id").is_none_or(|value| value != id) {
        return Err(anyhow!("no session matching `{id}`"));
    }
    let mut seen = std::collections::HashSet::from([id.to_owned()]);
    let mut current = resolve_one(bs, parent).await?;
    loop {
        if !seen.insert(current.clone()) {
            return Err(anyhow!("parent {parent} would create a cycle"));
        }
        let meta = read_meta(bs, &current).await?;
        if meta.id != current {
            return Err(anyhow!("no session matching `{current}`"));
        }
        if current == parent && !is_owner_alive(&meta, &read_status(bs, parent).await?) {
            return Err(anyhow!("parent {parent} is not running"));
        }
        let Some(ancestor) = meta.parent else { break };
        current = resolve_one(bs, &ancestor)
            .await
            .with_context(|| format!("cannot verify ancestor {ancestor} of {parent} locally"))?;
    }
    stored.insert("parent".into(), parent.into());
    let bytes = serde_json::to_vec_pretty(&stored)?;
    let tmp = unique_temp_path(&bs.session_dir(id), "meta.json");
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .await?;
    let written = async {
        file.write_all(&bytes).await?;
        file.flush().await?;
        tokio::fs::rename(&tmp, bs.meta_path(id)).await
    }
    .await;
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error).with_context(|| format!("writing parent for {id}"));
    }
    mark_registry_changed(bs).await
}

/// Write an attention note for a session (`babysit flag`). Creates the
/// session dir if needed so it works regardless of the worker's state.
pub async fn write_note(bs: &Babysit, id: &str, message: &str) -> Result<()> {
    tokio::fs::create_dir_all(bs.session_dir(id)).await?;
    // By rename: readers never see a torn note, and every write gets a new
    // inode, so a stamp comparison (`babysit events`, the list cache) always
    // sees it.
    let path = bs.note_path(id);
    let tmp = unique_temp_path(&bs.session_dir(id), "note");
    tokio::fs::write(&tmp, message.as_bytes()).await?;
    if let Err(error) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error.into());
    }
    mark_registry_changed(bs).await
}

/// A temp file name in `dir` for writing `name` by rename, unique across
/// processes (pid) and across concurrent writers in one process (counter), so
/// two writers never share, truncate, or rename away each other's temp file.
fn unique_temp_path(dir: &Path, name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = Utc::now().timestamp_nanos_opt().unwrap_or_default();
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(
        ".{name}.{}.{nanos}.{count}.tmp",
        std::process::id()
    ))
}

/// Clear a session's attention note (`babysit unflag`). Missing note is fine.
pub async fn clear_note(bs: &Babysit, id: &str) -> Result<()> {
    match tokio::fs::remove_file(bs.note_path(id)).await {
        Ok(()) => mark_registry_changed(bs).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Tell `babysit events` streams that a session may have changed in a way they
/// do not otherwise watch for: a finished session's note or title, or a removal (the
/// directory listing shows removals, but not an id reused by a directory with
/// the same inode number). Streams re-check finished sessions when the
/// marker's contents change, so each write stores unique contents. Call it
/// after the change itself.
pub(crate) async fn mark_registry_changed(bs: &Babysit) -> Result<()> {
    write_marker(&bs.registry_marker_path()).await
}

/// Like [`mark_registry_changed`], after removing sessions: streams then also
/// re-check sessions outside their namespace, one of which a new session may
/// have replaced under the same id (and inode number) in the meantime.
pub(crate) async fn mark_registry_removed(bs: &Babysit) -> Result<()> {
    write_marker(&bs.registry_removal_marker_path()).await?;
    mark_registry_changed(bs).await
}

/// Store unique contents in a marker file.
async fn write_marker(path: &Path) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = WRITES.fetch_add(1, Ordering::Relaxed);
    tokio::fs::write(path, format!("{} {nanos} {count}\n", std::process::id()))
        .await
        .with_context(|| format!("writing {}", path.display()))
}

/// Read a session's attention note, if flagged. A present-but-empty file
/// still counts as flagged and yields an empty string.
pub async fn read_note(bs: &Babysit, id: &str) -> Option<String> {
    let bytes = tokio::fs::read(bs.note_path(id)).await.ok()?;
    Some(note_text(&bytes))
}

pub(crate) fn note_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Maximum title length in characters (Unicode scalar values).
pub const MAX_TITLE_CHARS: usize = 200;

/// Normalize a session title so it is safe to show on one line: every control
/// character (including newlines and tabs) becomes a space, runs of whitespace
/// collapse to one space, the ends are trimmed, and the result is cut to
/// [`MAX_TITLE_CHARS`] characters (199 plus `…` when cut). Returns `None` when
/// nothing is left. Idempotent, so every writer and reader can apply it.
pub fn normalize_title(title: &str) -> Option<String> {
    let mut out = String::with_capacity(title.len());
    for word in title
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > MAX_TITLE_CHARS {
        let mut cut: String = out.chars().take(MAX_TITLE_CHARS - 1).collect();
        cut.push('\u{2026}');
        out = cut;
    }
    Some(out)
}

/// Normalize `title`, failing when nothing is left (use [`clear_title`] to
/// remove a title).
pub fn require_title(title: &str) -> Result<String> {
    normalize_title(title).ok_or_else(|| anyhow!("title must not be empty"))
}

/// Set a session's title (`run --title`, `babysit title`). The title is
/// normalized with [`normalize_title`] (empty is an error) and written
/// atomically: a temp file in the session dir, then a rename. The session dir
/// must already exist. Returns the stored title.
pub async fn write_title(bs: &Babysit, id: &str, title: &str) -> Result<String> {
    let title = require_title(title)?;
    let path = bs.title_path(id);
    let tmp = unique_temp_path(&bs.session_dir(id), "title");
    tokio::fs::write(&tmp, title.as_bytes())
        .await
        .with_context(|| format!("writing title for {id}"))?;
    if let Err(error) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error).with_context(|| format!("writing title for {id}"));
    }
    // A title can change on a finished session, which `babysit events` only
    // re-checks when the registry is marked.
    mark_registry_changed(bs).await?;
    Ok(title)
}

/// Remove a session's title. A missing title is fine.
pub async fn clear_title(bs: &Babysit, id: &str) -> Result<()> {
    match tokio::fs::remove_file(bs.title_path(id)).await {
        Ok(()) => mark_registry_changed(bs).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Read a session's title, if set. A missing (or blank) file means no title.
pub async fn read_title(bs: &Babysit, id: &str) -> Option<String> {
    title_from_bytes(&tokio::fs::read(bs.title_path(id)).await.ok()?)
}

/// Decode a stored title: lossy UTF-8, then [`normalize_title`] so a
/// hand-edited file still shows on one line.
pub(crate) fn title_from_bytes(bytes: &[u8]) -> Option<String> {
    normalize_title(&String::from_utf8_lossy(bytes))
}

/// What a session's program reports it is doing (`babysit activity`). babysit
/// stores it and does not interpret it: the program sets `busy` while it
/// works and `idle` while it waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Busy,
    Idle,
}

impl Activity {
    pub fn as_str(self) -> &'static str {
        match self {
            Activity::Busy => "busy",
            Activity::Idle => "idle",
        }
    }

    /// Decode a stored activity; anything else (a hand edit) is none.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match String::from_utf8_lossy(bytes).trim() {
            "busy" => Some(Activity::Busy),
            "idle" => Some(Activity::Idle),
            _ => None,
        }
    }
}

/// The activity a session reports: the stored one while its owner is alive,
/// else none (a finished or dead session is doing nothing, whatever it last
/// stored).
pub(crate) fn live_activity(stored: Option<Activity>, alive: bool) -> Option<Activity> {
    stored.filter(|_| alive)
}

/// Set a session's activity (`babysit activity`), atomically: a temp file in
/// the session dir, then a rename, so every write gets a new inode and a stamp
/// comparison sees it. The session dir must already exist.
///
/// The registry is not marked: only a live session reports its activity, and
/// `babysit events` re-checks every live session's files on each scan, while a
/// mark would make every stream re-check every finished session on each turn
/// of a busy program.
pub async fn write_activity(bs: &Babysit, id: &str, activity: Activity) -> Result<()> {
    let path = bs.activity_path(id);
    let tmp = unique_temp_path(&bs.session_dir(id), "activity");
    tokio::fs::write(&tmp, activity.as_str().as_bytes())
        .await
        .with_context(|| format!("writing activity for {id}"))?;
    if let Err(error) = tokio::fs::rename(&tmp, &path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error).with_context(|| format!("writing activity for {id}"));
    }
    Ok(())
}

/// Remove a session's activity. A missing one is fine.
pub async fn clear_activity(bs: &Babysit, id: &str) -> Result<()> {
    match tokio::fs::remove_file(bs.activity_path(id)).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("clearing activity for {id}")),
    }
}

/// Read a session's stored activity, if set (whether or not it is live).
pub async fn read_activity(bs: &Babysit, id: &str) -> Option<Activity> {
    Activity::from_bytes(&tokio::fs::read(bs.activity_path(id)).await.ok()?)
}

/// Enumerate all session ids by listing `<root>/sessions/`.
pub async fn list_ids(bs: &Babysit) -> Result<Vec<String>> {
    let bs = bs.clone();
    tokio::task::spawn_blocking(move || list_ids_blocking(&bs)).await?
}

fn list_ids_blocking(bs: &Babysit) -> Result<Vec<String>> {
    let dir = bs.sessions_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading registry {}", dir.display()));
        }
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            ids.push(name.to_string());
        }
    }
    Ok(ids)
}

/// Resolve a user-supplied session reference into an id.
///
/// Resolution order:
/// 1. The explicit argument, if Some.
/// 2. `$BABYSIT_SESSION_ID`, if set (the session-selector env babysit exports
///    INTO the wrapped command, so nested `babysit` calls can omit `-s`). This
///    is a runtime *selector*, not the state-root config — the root always
///    comes from the `Babysit` context.
///
/// There is intentionally no "most recently active" fallback: an agent that
/// drives several sessions must name the one it means, so a forgotten `-s`
/// fails loudly instead of silently operating on the wrong session.
pub async fn resolve(bs: &Babysit, session: Option<String>) -> Result<String> {
    if let Some(s) = session {
        return resolve_one(bs, &s).await;
    }
    if let Ok(env_id) = std::env::var("BABYSIT_SESSION_ID")
        && !env_id.is_empty()
    {
        return resolve_one(bs, &env_id).await;
    }
    Err(anyhow!(
        "no session selected: pass -s <id> or set $BABYSIT_SESSION_ID (list ids with `babysit ls`)"
    ))
}

/// `s` if it names an existing session directory. One `lstat` of that
/// directory, not a listing of the whole registry: this runs on every
/// command. A string that is not a valid id never names a session (and must
/// not be joined to the sessions path).
async fn resolve_one(bs: &Babysit, s: &str) -> Result<String> {
    if validate_id(s).is_ok()
        && tokio::fs::symlink_metadata(bs.session_dir(s))
            .await
            .is_ok_and(|m| m.is_dir())
    {
        return Ok(s.to_string());
    }
    Err(anyhow!("no session matching `{s}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta(id: &str) -> Meta {
        Meta {
            id: id.to_string(),
            cmd: vec!["pi".to_string()],
            babysit_pid: 123,
            started_at: "2025-01-01T00:00:00Z".parse().unwrap(),
            namespace: None,
            parent: None,
            cwd: None,
        }
    }

    #[test]
    fn namespace_filter_matches_exact_prefix_and_all() {
        let exact = NamespaceFilter::from_flags(Some("pi/a".into()), None).unwrap();
        let prefix = NamespaceFilter::from_flags(None, Some("pi/".into())).unwrap();
        let all = NamespaceFilter::from_flags(None, None).unwrap();
        assert!(exact.matches(Some("pi/a")));
        assert!(!exact.matches(Some("pi/ab")));
        assert!(!exact.matches(None));
        assert!(prefix.matches(Some("pi/ab")));
        assert!(!prefix.matches(Some("other")));
        assert!(!prefix.matches(None));
        assert!(all.matches(None) && all.matches(Some("x")));
        assert!(NamespaceFilter::from_flags(Some("a".into()), Some("b".into())).is_err());
        assert!(validate_namespace("").is_err());
        assert!(validate_namespace("a b").is_err());
        assert!(validate_namespace(&"a".repeat(129)).is_err());
        assert!(validate_namespace("pi/0193-ab:x_y.z").is_ok());
    }

    #[test]
    fn normalize_title_makes_one_trimmed_line() {
        assert_eq!(
            normalize_title("  build\tand\r\ntest\u{7}  now ").as_deref(),
            Some("build and test now")
        );
        assert_eq!(normalize_title("a   b\n\n\nc").as_deref(), Some("a b c"));
        assert_eq!(normalize_title("\u{1b}[31mred").as_deref(), Some("[31mred"));
        assert_eq!(
            normalize_title("日本語 タイトル").as_deref(),
            Some("日本語 タイトル")
        );
        assert_eq!(normalize_title(""), None);
        assert_eq!(normalize_title(" \n\t\u{0}\r "), None);
    }

    #[test]
    fn normalize_title_truncates_by_chars_with_ellipsis() {
        let exact = "あ".repeat(MAX_TITLE_CHARS);
        assert_eq!(normalize_title(&exact).as_deref(), Some(exact.as_str()));

        let long = "あ".repeat(MAX_TITLE_CHARS + 1);
        let cut = normalize_title(&long).unwrap();
        assert_eq!(cut.chars().count(), MAX_TITLE_CHARS);
        assert!(cut.ends_with('\u{2026}'));
        assert_eq!(
            cut.chars().take(MAX_TITLE_CHARS - 1).collect::<String>(),
            "あ".repeat(MAX_TITLE_CHARS - 1)
        );
        // Idempotent: normalizing again changes nothing.
        assert_eq!(normalize_title(&cut).as_deref(), Some(cut.as_str()));
        // Whitespace collapses before the length is measured.
        let spaced = format!("{}{}", " ".repeat(500), "x");
        assert_eq!(normalize_title(&spaced).as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn resolve_accepts_only_existing_session_directories() {
        let root = std::env::temp_dir().join(format!(
            "babysit-session-resolve-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        tokio::fs::create_dir_all(bs.session_dir("live"))
            .await
            .unwrap();
        tokio::fs::write(bs.sessions_dir().join("file"), b"x")
            .await
            .unwrap();
        std::os::unix::fs::symlink(bs.session_dir("live"), bs.sessions_dir().join("link")).unwrap();
        assert_eq!(resolve(&bs, Some("live".into())).await.unwrap(), "live");
        for bad in ["missing", "file", "link", "..", "../sessions/live", ""] {
            assert!(resolve(&bs, Some(bad.into())).await.is_err(), "{bad}");
        }
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }

    #[tokio::test]
    async fn parent_changes_preserve_worker_metadata_and_reject_cycles() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = std::env::temp_dir().join(format!("babysit-parent-{}", new_id()));
        let bs = Babysit::new(&root);
        for id in ["a", "b", "c"] {
            let mut meta = test_meta(id);
            meta.babysit_pid = std::process::id();
            write_meta_with_tty(&bs, &meta, false, (120, 40))
                .await
                .unwrap();
            write_status(&bs, id, &Status::starting()).await.unwrap();
        }
        tokio::try_join!(write_parent(&bs, "b", "a"), write_parent(&bs, "c", "b")).unwrap();
        for parent in ["a", "A", "c", "missing"] {
            assert!(write_parent(&bs, "a", parent).await.is_err(), "{parent}");
        }
        assert!(write_parent(&bs, "A", "c").await.is_err());
        assert_eq!(read_meta(&bs, "a").await.unwrap().parent, None);
        write_parent(&bs, "c", "a").await.unwrap();
        assert_eq!(
            read_meta(&bs, "c").await.unwrap().parent.as_deref(),
            Some("a")
        );
        // A missing ancestor may live on another host and lead back to b.
        tokio::fs::remove_dir_all(bs.session_dir("a"))
            .await
            .unwrap();
        let error = write_parent(&bs, "b", "c").await.unwrap_err();
        assert!(error.to_string().contains("ancestor a"));
        let b = read_meta(&bs, "b").await.unwrap();
        assert_eq!(b.parent.as_deref(), Some("a"));

        let mut status = Status::starting();
        status.state = State::Exited;
        write_status(&bs, "b", &status).await.unwrap();
        let error = write_parent(&bs, "c", "b").await.unwrap_err();
        assert!(error.to_string().contains("not running"));
        let file = tokio::fs::metadata(bs.meta_path("c")).await.unwrap();
        assert_eq!(file.permissions().mode() & 0o077, 0);
        assert!(!read_tty(&bs, "c").await.unwrap());
        assert_eq!(read_size(&bs, "c").await, Some((120, 40)));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn title_file_round_trips_and_clears() {
        let root = std::env::temp_dir().join(format!(
            "babysit-session-title-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        tokio::fs::create_dir_all(bs.session_dir("t"))
            .await
            .unwrap();
        assert_eq!(read_title(&bs, "t").await, None);
        assert!(write_title(&bs, "t", " \n ").await.is_err());
        assert_eq!(
            write_title(&bs, "t", "first\nline").await.unwrap(),
            "first line"
        );
        assert_eq!(read_title(&bs, "t").await.as_deref(), Some("first line"));
        write_title(&bs, "t", "second").await.unwrap();
        assert_eq!(read_title(&bs, "t").await.as_deref(), Some("second"));
        // Only the title file is left behind (no temp files).
        let mut names = Vec::new();
        let mut rd = tokio::fs::read_dir(bs.session_dir("t")).await.unwrap();
        while let Some(entry) = rd.next_entry().await.unwrap() {
            names.push(entry.file_name().into_string().unwrap());
        }
        assert_eq!(names, ["title"]);
        // Invalid UTF-8 is read lossily.
        tokio::fs::write(bs.title_path("t"), b"a\xffb")
            .await
            .unwrap();
        assert_eq!(read_title(&bs, "t").await.as_deref(), Some("a\u{fffd}b"));
        clear_title(&bs, "t").await.unwrap();
        clear_title(&bs, "t").await.unwrap();
        assert_eq!(read_title(&bs, "t").await, None);
        // The session dir must exist; a title never creates one.
        assert!(write_title(&bs, "missing", "x").await.is_err());
        assert!(!bs.session_dir("missing").exists());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn activity_file_round_trips_and_clears() {
        let root = std::env::temp_dir().join(format!(
            "babysit-session-activity-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        tokio::fs::create_dir_all(bs.session_dir("a"))
            .await
            .unwrap();
        assert_eq!(read_activity(&bs, "a").await, None);
        write_activity(&bs, "a", Activity::Busy).await.unwrap();
        assert_eq!(read_activity(&bs, "a").await, Some(Activity::Busy));
        write_activity(&bs, "a", Activity::Idle).await.unwrap();
        assert_eq!(read_activity(&bs, "a").await, Some(Activity::Idle));
        // Only the activity file is left behind (no temp files), and the
        // registry is not marked.
        let mut names = Vec::new();
        let mut rd = tokio::fs::read_dir(bs.session_dir("a")).await.unwrap();
        while let Some(entry) = rd.next_entry().await.unwrap() {
            names.push(entry.file_name().into_string().unwrap());
        }
        assert_eq!(names, ["activity"]);
        assert!(!bs.registry_marker_path().exists());
        // A hand edit is trimmed; anything unknown reads as none.
        tokio::fs::write(bs.activity_path("a"), b" busy\n")
            .await
            .unwrap();
        assert_eq!(read_activity(&bs, "a").await, Some(Activity::Busy));
        tokio::fs::write(bs.activity_path("a"), b"working")
            .await
            .unwrap();
        assert_eq!(read_activity(&bs, "a").await, None);
        clear_activity(&bs, "a").await.unwrap();
        clear_activity(&bs, "a").await.unwrap();
        assert_eq!(read_activity(&bs, "a").await, None);
        // The session dir must exist; an activity never creates one.
        assert!(
            write_activity(&bs, "missing", Activity::Busy)
                .await
                .is_err()
        );
        assert!(!bs.session_dir("missing").exists());
        // Serialized as the CLI takes it.
        assert_eq!(serde_json::json!(Activity::Busy), "busy");
        assert_eq!(serde_json::json!(Activity::Idle), "idle");
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    /// Concurrent notes from one process (an embedder, or the worker racing a
    /// `flag`) each write their own temp file, so every write succeeds whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_notes_in_one_process_do_not_collide() {
        let root = std::env::temp_dir().join(format!(
            "babysit-session-note-race-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        tokio::fs::create_dir_all(bs.session_dir("n"))
            .await
            .unwrap();
        let messages: Vec<String> = (0..64)
            .map(|i| format!("note {i} {}", "x".repeat(4096)))
            .collect();
        let writes = messages.iter().map(|message| {
            let bs = bs.clone();
            let message = message.clone();
            tokio::spawn(async move { write_note(&bs, "n", &message).await })
        });
        for write in writes.collect::<Vec<_>>() {
            write.await.unwrap().unwrap();
        }
        let note = read_note(&bs, "n").await.unwrap();
        assert!(messages.contains(&note), "torn note");
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[test]
    fn truncate_cmd_cuts_long_elements_at_a_char_boundary() {
        let mut cmd = vec![
            "bash".to_string(),
            "-c".to_string(),
            "echo hello world".to_string(),
            // `é` is 2 bytes at 4..6, so a cut at 5 falls inside it.
            "abcdéfgh".to_string(),
            "12345".to_string(),
            String::new(),
        ];
        truncate_cmd(&mut cmd, 5);
        assert_eq!(
            cmd,
            ["bash", "-c", "echo …", "abcd…", "12345", ""],
            "elements of at most 5 bytes are kept and the count is unchanged"
        );
        let mut cmd = vec!["あいう".to_string()];
        truncate_cmd(&mut cmd, 0);
        assert_eq!(cmd, ["…"]);
        let mut cmd = vec!["あいう".to_string()];
        truncate_cmd(&mut cmd, 7);
        assert_eq!(cmd, ["あい…"]);
    }

    #[test]
    fn meta_without_namespace_still_parses() {
        let json = r#"{"id":"a","cmd":["x"],"babysit_pid":1,"started_at":"2025-01-01T00:00:00Z"}"#;
        let meta: Meta = serde_json::from_str(json).unwrap();
        assert_eq!(meta.namespace, None);
        assert!(!serde_json::to_string(&meta).unwrap().contains("namespace"));
    }

    #[tokio::test]
    async fn public_meta_shape_and_persisted_tty_remain_compatible() {
        let root = std::env::temp_dir().join(format!(
            "babysit-session-meta-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        let meta = test_meta("compat");

        write_meta(&bs, &meta).await.unwrap();
        assert!(read_tty(&bs, &meta.id).await.unwrap());
        let legacy_json = tokio::fs::read_to_string(bs.meta_path(&meta.id))
            .await
            .unwrap();
        assert!(!legacy_json.contains("\"tty\""));

        assert_eq!(read_size(&bs, &meta.id).await, None);
        write_meta_with_tty(&bs, &meta, false, (120, 40))
            .await
            .unwrap();
        assert!(!read_tty(&bs, &meta.id).await.unwrap());
        assert_eq!(read_size(&bs, &meta.id).await, Some((120, 40)));
        write_size(&bs, &meta.id, (200, 50)).await.unwrap();
        assert_eq!(read_size(&bs, &meta.id).await, Some((200, 50)));
        let restored = read_meta(&bs, &meta.id).await.unwrap();
        assert_eq!(restored.id, meta.id);
        assert_eq!(restored.cmd, meta.cmd);
        assert!(read_tty(&bs, "missing").await.is_err());

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    /// `list_sessions` as it was before batched reads: one `tokio::fs` call
    /// per file.
    async fn list_by_reading_every_file(bs: &Babysit) -> Vec<SessionInfo> {
        let mut entries = Vec::new();
        for id in list_ids(bs).await.unwrap() {
            let Ok(meta) = read_meta(bs, &id).await else {
                continue;
            };
            let status = read_status(bs, &id).await.unwrap_or(Status {
                last_change: meta.started_at,
                ..Status::starting()
            });
            let note = read_note(bs, &id).await;
            let title = read_title(bs, &id).await;
            let activity = read_activity(bs, &id).await;
            entries.push((meta, status, note, title, activity));
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.1.last_change));
        entries
            .into_iter()
            .map(|(m, s, note, title, activity)| {
                SessionInfo::from_parts(m, s, note, title, activity)
            })
            .collect()
    }

    /// `list_sessions_in` as of `now`, and how many sessions came from the
    /// cache: a stamp is cached only if it is `RACY_MARGIN` older than `now`,
    /// whatever the time the listing actually takes.
    fn list_at(
        bs: &Babysit,
        filter: &NamespaceFilter,
        now: std::time::SystemTime,
    ) -> (Vec<SessionInfo>, usize) {
        let (sessions, hits) = read_sessions_blocking(bs, filter, None, now).unwrap();
        (session_infos(sessions), hits)
    }

    #[tokio::test]
    async fn batched_list_matches_per_file_reads() {
        let root = std::env::temp_dir().join(format!(
            "babysit-list-batched-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        // Every file below changes after this, however long writing them takes.
        let created = std::time::SystemTime::now();
        // Enough sessions for several reader threads, in every state.
        for n in 0..600u32 {
            let id = format!("s{n:03}");
            let meta = Meta {
                id: id.clone(),
                cmd: vec!["cmd".into(), id.clone()],
                babysit_pid: if n % 7 == 0 {
                    dead.id()
                } else {
                    std::process::id()
                },
                started_at: Utc::now(),
                namespace: (n % 3 == 0).then(|| format!("ns/{}", n % 2)),
                parent: None,
                cwd: None,
            };
            write_meta(&bs, &meta).await.unwrap();
            let state = match n % 4 {
                0 => State::Exited,
                1 => State::Killed,
                2 => State::Running,
                _ => State::Starting,
            };
            match n % 50 {
                // No status yet.
                10 => {}
                // Torn or corrupt status.
                11 => tokio::fs::write(bs.status_path(&id), b"{").await.unwrap(),
                _ => {
                    let status = Status {
                        state,
                        exit_code: state.is_terminal().then_some((n % 3) as i32),
                        ..Status::starting()
                    };
                    write_status(&bs, &id, &status).await.unwrap();
                }
            }
            if n % 5 == 0 {
                write_note(&bs, &id, &format!("note {n}")).await.unwrap();
            }
            if n % 6 == 1 {
                write_title(&bs, &id, &format!("title {n}")).await.unwrap();
            }
            // Stored on sessions in every state; reported only by live ones.
            match n % 9 {
                1 => write_activity(&bs, &id, Activity::Busy).await.unwrap(),
                2 => write_activity(&bs, &id, Activity::Idle).await.unwrap(),
                _ => {}
            }
        }
        // Unreadable metadata is skipped.
        tokio::fs::create_dir_all(bs.session_dir("partial"))
            .await
            .unwrap();
        tokio::fs::write(bs.meta_path("partial"), b"{\"id\":")
            .await
            .unwrap();

        // Fresh files are not cached yet: their stamps are too recent. A
        // listing as of `created` sees them all fresh, even when writing them
        // took longer than `RACY_MARGIN` on a slow host.
        let expected = list_by_reading_every_file(&bs).await;
        assert_eq!(expected.len(), 600);
        assert_eq!(
            expected.iter().find(|s| s.id == "s013").unwrap().title,
            Some("title 13".into())
        );
        let activity = |id: &str| expected.iter().find(|s| s.id == id).unwrap().activity;
        // s002 (running) and s019 (starting) have a live owner; s001 was
        // killed, s091 has a dead owner, and s006 has none stored.
        assert_eq!(activity("s006"), None);
        assert_eq!(activity("s002"), Some(Activity::Idle));
        assert_eq!(activity("s019"), Some(Activity::Busy));
        assert_eq!(activity("s001"), None);
        assert_eq!(activity("s091"), None);
        assert_eq!(
            list_at(&bs, &NamespaceFilter::All, created),
            (expected.clone(), 0)
        );
        assert_eq!(ListCache::load(&bs).len(), 0);
        tokio::time::sleep(crate::cache::RACY_MARGIN + std::time::Duration::from_millis(200)).await;
        assert_eq!(bs.list_sessions().await.unwrap(), expected);
        // Finished sessions whose files were all read; the rest (live, or with
        // a torn status) are read every time.
        let finished = (0..600u32)
            .filter(|n| n % 4 < 2 && n % 50 != 10 && n % 50 != 11)
            .count();
        assert_eq!(ListCache::load(&bs).len(), finished);
        // Served from the cache without opening those sessions' files: same
        // rows, same order, and the filter applies.
        let (_, hits) = read_sessions_blocking(
            &bs,
            &NamespaceFilter::All,
            None,
            std::time::SystemTime::now(),
        )
        .unwrap();
        assert_eq!(hits, finished);
        assert_eq!(bs.list_sessions().await.unwrap(), expected);
        let filter = NamespaceFilter::Exact("ns/0".into());
        let filtered: Vec<_> = expected
            .iter()
            .filter(|s| s.namespace.as_deref() == Some("ns/0"))
            .cloned()
            .collect();
        assert!(!filtered.is_empty());
        assert_eq!(bs.list_sessions_in(&filter).await.unwrap(), filtered);

        // A cache never hides a change: a status rewrite, notes by rename, an
        // in-place note edit by a writer that does not rename, a title set,
        // cleared or replaced, a removal. Listings as of `changed` see these
        // changes as recent, however long they take.
        let changed = std::time::SystemTime::now();
        let mut status = read_status(&bs, "s000").await.unwrap();
        status.exit_code = Some(42);
        write_status(&bs, "s000", &status).await.unwrap();
        write_note(&bs, "s004", "flagged later").await.unwrap();
        clear_note(&bs, "s005").await.unwrap();
        tokio::fs::write(bs.note_path("s015"), b"edited in place")
            .await
            .unwrap();
        write_title(&bs, "s008", "titled later").await.unwrap();
        clear_title(&bs, "s013").await.unwrap();
        write_title(&bs, "s025", "renamed").await.unwrap();
        tokio::fs::remove_dir_all(bs.session_dir("s001"))
            .await
            .unwrap();
        let (listed, _) = list_at(&bs, &NamespaceFilter::All, changed);
        assert_eq!(listed, list_by_reading_every_file(&bs).await);
        let row = |id: &str| listed.iter().find(|s| s.id == id).cloned();
        assert_eq!(row("s000").unwrap().exit_code, Some(42));
        assert_eq!(row("s004").unwrap().note.as_deref(), Some("flagged later"));
        assert_eq!(row("s005").unwrap().note, None);
        assert_eq!(
            row("s015").unwrap().note.as_deref(),
            Some("edited in place")
        );
        assert_eq!(row("s008").unwrap().title.as_deref(), Some("titled later"));
        assert_eq!(row("s013").unwrap().title, None);
        assert_eq!(row("s025").unwrap().title.as_deref(), Some("renamed"));
        assert!(row("s001").is_none());
        // Cached sessions with a recent change (s000, s004, s008, s025) or
        // removed (s001) left the cache. s005 and s013 were re-cached at once:
        // their remaining files are old, and a note or title created later
        // would change their stamps.
        let (_, hits) = read_sessions_blocking(&bs, &NamespaceFilter::All, None, changed).unwrap();
        assert_eq!(hits, finished - 5);
        // The cache serves the new titles once they are cached.
        tokio::time::sleep(crate::cache::RACY_MARGIN + std::time::Duration::from_millis(200)).await;
        assert_eq!(bs.list_sessions().await.unwrap(), listed);
        let (sessions, hits) = read_sessions_blocking(
            &bs,
            &NamespaceFilter::All,
            None,
            std::time::SystemTime::now(),
        )
        .unwrap();
        assert_eq!(hits, finished - 1);
        let title = |id: &str| {
            sessions
                .iter()
                .find(|s| s.meta.id == id)
                .and_then(|s| s.title.clone())
        };
        assert_eq!(title("s008").as_deref(), Some("titled later"));
        assert_eq!(title("s013"), None);
        assert_eq!(title("s025").as_deref(), Some("renamed"));

        // An id reused after prune is read afresh.
        bs.prune(&NamespaceFilter::Exact("ns/0".into()), None, false, true)
            .await
            .unwrap();
        let reused = Meta {
            id: "s000".into(),
            cmd: vec!["reused".into()],
            babysit_pid: std::process::id(),
            started_at: Utc::now(),
            namespace: None,
            parent: None,
            cwd: None,
        };
        write_meta(&bs, &reused).await.unwrap();
        let listed = bs.list_sessions().await.unwrap();
        assert_eq!(listed, list_by_reading_every_file(&bs).await);
        let row = listed.iter().find(|s| s.id == "s000").unwrap();
        assert_eq!(row.cmd, ["reused"]);
        assert_eq!(row.state, "starting");

        // A corrupt cache is ignored and rebuilt.
        tokio::fs::write(bs.list_cache_path(), b"not json")
            .await
            .unwrap();
        assert_eq!(
            bs.list_sessions().await.unwrap(),
            list_by_reading_every_file(&bs).await
        );

        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    #[tokio::test]
    async fn recent_list_keeps_unfinished_and_recently_changed_sessions() {
        let root = std::env::temp_dir().join(format!(
            "babysit-list-recent-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let bs = Babysit::new(&root);
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        let now = Utc::now();
        let old = now - chrono::Duration::days(3);
        let write = |id: &'static str, state: Option<State>, changed, owner: u32| {
            let bs = bs.clone();
            async move {
                let meta = Meta {
                    id: id.into(),
                    cmd: vec!["cmd".into()],
                    babysit_pid: owner,
                    started_at: old,
                    namespace: Some(if id.ends_with("-b") { "b" } else { "a" }.into()),
                    parent: None,
                    cwd: None,
                };
                write_meta(&bs, &meta).await.unwrap();
                if let Some(state) = state {
                    let status = Status {
                        state,
                        child_pid: None,
                        exit_code: state.is_terminal().then_some(0),
                        last_change: changed,
                    };
                    write_status(&bs, id, &status).await.unwrap();
                }
            }
        };
        let me = std::process::id();
        write("old-exited", Some(State::Exited), old, me).await;
        write("old-killed", Some(State::Killed), old, me).await;
        write("old-exited-b", Some(State::Exited), old, me).await;
        write("new-exited", Some(State::Exited), now, me).await;
        write("new-exited-b", Some(State::Exited), now, me).await;
        write("old-running", Some(State::Running), old, me).await;
        // Dead without a recorded exit: still shown, as `dead`.
        write("old-dead", Some(State::Running), old, dead.id()).await;
        // No status yet: starting.
        write("no-status", None, old, me).await;

        let since = Some(now - chrono::Duration::days(1));
        let ids = |sessions: Vec<SessionFiles>| {
            let mut ids: Vec<String> = sessions.into_iter().map(|s| s.meta.id).collect();
            ids.sort();
            ids
        };
        let expected = [
            "new-exited",
            "new-exited-b",
            "no-status",
            "old-dead",
            "old-running",
        ];
        // Read from the files, then (stamps trusted, as of a later `now`)
        // from the cache: the same sessions either way.
        let later = std::time::SystemTime::now() + 2 * crate::cache::RACY_MARGIN;
        let (fresh, hits) =
            read_sessions_blocking(&bs, &NamespaceFilter::All, since, later).unwrap();
        assert_eq!(hits, 0);
        assert_eq!(ids(fresh), expected);
        // The cache still covers every finished session, reported or not.
        assert_eq!(ListCache::load(&bs).len(), 5);
        let (cached, hits) =
            read_sessions_blocking(&bs, &NamespaceFilter::All, since, later).unwrap();
        assert_eq!(hits, 5);
        assert_eq!(ids(cached), expected);
        // Namespaces still apply.
        let (in_a, _) =
            read_sessions_blocking(&bs, &NamespaceFilter::Exact("a".into()), since, later).unwrap();
        assert_eq!(
            ids(in_a),
            ["new-exited", "no-status", "old-dead", "old-running"]
        );
        // Without a window, everything.
        let (all, _) = read_sessions_blocking(&bs, &NamespaceFilter::All, None, later).unwrap();
        assert_eq!(all.len(), 8);
        let dead_row = session_infos(
            read_sessions_blocking(&bs, &NamespaceFilter::All, since, later)
                .unwrap()
                .0,
        )
        .into_iter()
        .find(|s| s.id == "old-dead")
        .unwrap();
        assert_eq!(dead_row.status, "dead");

        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
