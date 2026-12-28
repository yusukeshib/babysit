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
    /// When the process `babysit_pid` started, in an OS-specific unit (see
    /// [`process_start_time`]). Lets a liveness check tell the worker from an
    /// unrelated process that reused its pid. Absent in metadata written by
    /// older versions, or where the start time cannot be read; such a session
    /// is alive while any process has its pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub babysit_start: Option<u64>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// `worker_alive` is the result of [`is_worker_alive`] for `meta`, taken
    /// before `status` was read (see [`owner_alive`]).
    pub(crate) fn from_parts(
        meta: Meta,
        status: Status,
        worker_alive: bool,
        note: Option<String>,
        title: Option<String>,
        activity: Option<Activity>,
    ) -> Self {
        let alive = owner_alive(&status, worker_alive);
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
        .map(|(s, f)| {
            SessionInfo::from_parts(f.meta, s, f.worker_alive, f.note, f.title, f.activity)
        })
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
    /// Whether the worker was alive ([`is_worker_alive`]) right before
    /// `status` was read; `false` for a session read from the list cache,
    /// which is finished.
    pub(crate) worker_alive: bool,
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
    read_sessions_probed(bs, filter, since, now, &is_worker_alive)
}

/// [`read_sessions_blocking`] that checks workers with `probe`.
fn read_sessions_probed(
    bs: &Babysit,
    filter: &NamespaceFilter,
    since: Option<DateTime<Utc>>,
    now: std::time::SystemTime,
    probe: &(impl Fn(&Meta) -> bool + Sync),
) -> Result<(Vec<SessionFiles>, usize)> {
    // The cache holds every session, so a recent list does without: loading it
    // takes longer the more sessions were ever run.
    let (ids, mut cache) = match since {
        Some(since) => (crate::index::candidates(bs, since)?, ListCache::default()),
        None => (list_ids_blocking(bs)?, ListCache::load(bs)),
    };
    // A session without a readable status is starting, so always recent.
    let reported = |meta: &Meta, status: Option<&Status>| {
        filter.matches(meta.namespace.as_deref())
            && since
                .zip(status)
                .is_none_or(|(cutoff, status)| is_recent(status, cutoff))
    };
    // Without `since` every session is read, whatever `filter`, so the cache
    // stays complete; only reported ones are copied out.
    let observe = |id: String| -> Observed {
        let stamps = session_stamps(bs, &id);
        if let Some(finished) = cache.get(&id, &stamps) {
            let files = reported(&finished.meta, Some(&finished.status)).then(|| SessionFiles {
                meta: finished.meta.clone(),
                status: Some(finished.status.clone()),
                worker_alive: false,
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
        // Probed before the status is read (see `owner_alive`).
        let worker_alive = probe(&meta);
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
                worker_alive,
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
    let save = since.is_none() && (added || hits != cache.len());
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
pub(crate) fn map_in_parallel<T: Send, U: Send>(
    items: Vec<T>,
    f: &(impl Fn(T) -> U + Sync),
) -> Vec<U> {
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

/// True if a process with `pid` exists (owned by any user).
///
/// Subject to pid reuse: to check a session's worker, use
/// [`is_worker_alive`], which also compares the recorded start time. Pid 0
/// and pids above `i32::MAX` name no single process (`kill` would probe a
/// process group), so they are never alive.
pub fn is_pid_alive(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    raw > 0 && matches!(kill(Pid::from_raw(raw), None), Ok(_) | Err(Errno::EPERM))
}

/// When process `pid` started, as an opaque value that only compares equal
/// for the same process on this host: on Linux the start time in clock ticks
/// since boot (`/proc/<pid>/stat` field 22), on macOS in microseconds since
/// the epoch (`kp_proc.p_starttime` from `sysctl`). Both sources are readable
/// for another user's process. `None` when the process does not exist, the
/// value cannot be read, or the platform has no such source.
pub fn process_start_time(pid: u32) -> Option<u64> {
    let pid = i32::try_from(pid).ok().filter(|&pid| pid > 0)?;
    platform_start_time(pid)
}

#[cfg(target_os = "linux")]
fn platform_start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_start(&stat)
}

/// Field 22 (`starttime`) of a `/proc/<pid>/stat` line. The command name
/// (field 2) is in parentheses and may contain spaces and `)`, so fields are
/// counted from the last `)`: the next field is 3.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_start(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_ascii_whitespace().nth(22 - 3)?.parse().ok()
}

/// `struct kinfo_proc` as `sysctl(KERN_PROC_PID)` fills it, reduced to the
/// one field read here. `libc` does not define it for macOS. Its first
/// member, `kp_proc` (`struct extern_proc`), starts with the union `p_un`,
/// whose `__p_starttime` member (`p_starttime`) is a `struct timeval` at
/// offset 0. The struct is 648 bytes on every 64-bit macOS target.
#[cfg(target_os = "macos")]
#[repr(C)]
struct KinfoProc {
    p_starttime: nix::libc::timeval,
    _rest: [u8; KINFO_PROC_SIZE - std::mem::size_of::<nix::libc::timeval>()],
}

#[cfg(target_os = "macos")]
const KINFO_PROC_SIZE: usize = 648;

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<KinfoProc>() == KINFO_PROC_SIZE);

/// The start time from `sysctl([CTL_KERN, KERN_PROC, KERN_PROC_PID, pid])`,
/// which `ps -o lstart` uses. Unlike `proc_pidinfo(PROC_PIDTBSDINFO)`, it does
/// not require the process to belong to the caller's user, so a worker pid
/// reused by a root daemon is still told apart.
#[cfg(target_os = "macos")]
fn platform_start_time(pid: i32) -> Option<u64> {
    use nix::libc;
    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut info = std::mem::MaybeUninit::<KinfoProc>::zeroed();
    let mut len = std::mem::size_of::<KinfoProc>();
    // SAFETY: `name` holds 4 ints, and `info` is a writable buffer of `len`
    // bytes; the kernel writes at most `len` bytes and stores in `len` how
    // many it wrote. Nothing is written to the kernel (null `newp`).
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            4,
            info.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A pid without a process succeeds with nothing written; a size other
    // than the expected one means the layout above does not apply.
    if result != 0 || len != KINFO_PROC_SIZE {
        return None;
    }
    // SAFETY: the kernel filled the whole struct (checked above), and it is
    // plain old data that was zero-initialized.
    let start = unsafe { info.assume_init() }.p_starttime;
    u64::try_from(start.tv_sec)
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(u64::try_from(start.tv_usec).ok()?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_start_time(_pid: i32) -> Option<u64> {
    None
}

/// True while the session's worker process is running: a process has
/// `meta.babysit_pid`, and, when `meta` records the worker's start time, it
/// started then. A pid reused by another process (after a reboot or a
/// crash) therefore does not keep a dead session alive. When the start time
/// is not recorded (older metadata) or cannot be read now (a platform without
/// a source, or a restricted `/proc`), the pid alone decides.
///
/// Used to tell a session whose worker is still running from one whose
/// worker died (crash, kill -9, reboot) without recording a terminal state.
pub fn is_worker_alive(meta: &Meta) -> bool {
    worker_alive(meta.babysit_pid, meta.babysit_start)
}

/// [`is_worker_alive`] for a worker `pid` that started at `start`, if known.
pub(crate) fn worker_alive(pid: u32, start: Option<u64>) -> bool {
    is_pid_alive(pid)
        && start.is_none_or(|start| process_start_time(pid).is_none_or(|now| now == start))
}

/// True while the wrapped command's babysit owner is still running: a terminal
/// state is never alive; otherwise the worker must be alive
/// ([`is_worker_alive`]).
///
/// This probes after `status` was read, so a worker that records its exit
/// and then exits in between makes a clean exit look `dead`. Babysit's own
/// readers ([`Babysit::list_sessions`], `list`, `events`) probe the worker
/// before they read the status instead.
pub fn is_owner_alive(meta: &Meta, status: &Status) -> bool {
    owner_alive(status, is_worker_alive(meta))
}

/// Whether a session with `status` has a live owner, where `worker_alive`
/// is the result of [`is_worker_alive`] taken *before* `status` was read.
/// Canonical check shared by the CLI (`list`, `status`, namespace
/// operations), `events` and the library API (`list_sessions`).
///
/// A worker records its terminal status and then exits. So a worker found
/// dead before the read had already recorded whatever it was going to
/// record: a non-terminal status read after that probe is final, and the
/// session is `dead`. Probing after the read would race with a clean exit.
pub(crate) fn owner_alive(status: &Status, worker_alive: bool) -> bool {
    !status.state.is_terminal() && worker_alive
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
///
/// The state root and `sessions/` are made private first (see
/// [`ensure_state_dirs`]), and the session directory is created 0700. Files
/// left in `uploads/<id>` by an earlier, pruned session with the same id are
/// removed, so the new session does not inherit them: no `put` can target
/// this id before the claim, since `put` needs the session directory. That
/// removal is best effort: failing the claim would leave a claimed directory
/// without metadata, which blocks the id.
pub(crate) async fn claim_worker_id(bs: &Babysit, id: &str) -> Result<()> {
    validate_id(id)?;
    ensure_state_dirs(bs).await?;
    tokio::fs::DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .create(bs.session_dir(id))
        .await
        .with_context(|| format!("claiming session `{id}`"))?;
    let _ = remove_uploads(bs, id).await;
    Ok(())
}

/// Remove `uploads/<id>` (the files `put` received for session `id`). A
/// missing directory is fine.
pub(crate) async fn remove_uploads(bs: &Babysit, id: &str) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(bs.uploads_dir(id)).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Mode of the state root, `sessions/` and every session directory.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Mode of every file babysit creates in a session directory.
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;

/// Make the state root and `<root>/sessions` private: create each missing
/// one with mode 0700 (the root's missing ancestors get the default mode),
/// and remove group and other permissions from an existing one (best effort:
/// a refused `chmod` is ignored, while a failed creation is an error).
///
/// Session files hold command lines, working directories and output that
/// often contains secrets, so the registry must not be readable by other
/// users whatever the umask. Tightening an existing directory is safe only
/// for a directory the effective user owns, so a directory owned by someone
/// else (a root an embedder shares on purpose) is left as it is; a symlinked
/// root (moved to another disk) is followed.
pub(crate) async fn ensure_state_dirs(bs: &Babysit) -> Result<()> {
    let root = bs.root().to_path_buf();
    let sessions = bs.sessions_dir();
    tokio::task::spawn_blocking(move || -> Result<()> {
        if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        ensure_private_state_dir(&root)?;
        ensure_private_state_dir(&sessions)
    })
    .await?
}

/// See [`ensure_state_dirs`]: `path`'s parent must exist.
fn ensure_private_state_dir(path: &Path) -> Result<()> {
    ensure_private_state_dir_with(path, |path, permissions| {
        std::fs::set_permissions(path, permissions)
    })
}

/// [`ensure_private_state_dir`] that changes modes with `set_permissions`.
fn ensure_private_state_dir_with(
    path: &Path,
    set_permissions: impl FnOnce(&Path, std::fs::Permissions) -> std::io::Result<()>,
) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    match std::fs::DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .create(path)
    {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| format!("creating {}", path.display()));
        }
    }
    let metadata =
        std::fs::metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    anyhow::ensure!(metadata.is_dir(), "{} is not a directory", path.display());
    let mode = metadata.mode() & 0o7777;
    if metadata.uid() == nix::unistd::Uid::effective().as_raw() && mode & 0o077 != 0 {
        // Best effort: a filesystem with fixed permissive modes (vfat, exfat,
        // some FUSE or SMB mounts) refuses `chmod` on every start, and such a
        // root still works. New session directories are created 0700 anyway.
        let _ = set_permissions(path, std::fs::Permissions::from_mode(mode & !0o077));
    }
    Ok(())
}

/// Create session `id`'s directory (mode 0700) if it does not exist yet,
/// making the state directories private first.
async fn ensure_session_dir(bs: &Babysit, id: &str) -> Result<()> {
    let dir = bs.session_dir(id);
    if tokio::fs::metadata(&dir).await.is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    ensure_state_dirs(bs).await?;
    match tokio::fs::DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .create(&dir)
        .await
    {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(error).with_context(|| format!("creating {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Replace the file at `path` with `bytes` atomically: write a private (0600)
/// temp file in the same directory, then rename it over `path`. Readers
/// never see a torn or partial file, a failed write (a full disk) leaves the
/// old file in place and no temp file behind, and every write gets a new
/// inode, so a stamp comparison (`babysit events`, the list cache) always
/// sees it.
pub(crate) async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        anyhow::bail!("cannot write {} by rename", path.display());
    };
    let tmp = unique_temp_path(dir, &name.to_string_lossy());
    let written = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&tmp)
            .await?;
        file.write_all(bytes).await?;
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(error).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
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
    write_atomic(
        &size_path(bs, id),
        &serde_json::to_vec(&TermSize { cols, rows })?,
    )
    .await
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

/// Write `meta.json` atomically, creating the session directory (private)
/// if needed: a reader never sees torn metadata, and a failed write leaves
/// none.
async fn write_meta_json(bs: &Babysit, meta: &Meta, json: Vec<u8>) -> Result<()> {
    ensure_session_dir(bs, &meta.id).await?;
    // Before the metadata, so that a session with metadata is always indexed.
    let indexed = {
        let (bs, id) = (bs.clone(), meta.id.clone());
        tokio::task::spawn_blocking(move || crate::index::add_live(&bs, &id)).await?
    };
    // A spilled session is found in the spill directory.
    if let Err(error) = indexed
        && !crate::spill::is_spilled(bs, &meta.id)
    {
        return Err(error).with_context(|| format!("indexing session {}", meta.id));
    }
    write_atomic(&bs.meta_path(&meta.id), &json).await
}

/// Record a session's live state atomically (temp file + rename).
pub async fn write_status(bs: &Babysit, id: &str, status: &Status) -> Result<()> {
    write_atomic(&bs.status_path(id), &serde_json::to_vec_pretty(status)?).await?;
    if status.state.is_terminal() {
        let (bs, id, at) = (bs.clone(), id.to_owned(), status.last_change);
        // On failure it stays indexed as unfinished, which readers correct.
        let _ = tokio::task::spawn_blocking(move || crate::index::finish(&bs, &id, at)).await?;
    }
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

/// Change only the parent link (`None` removes it: the session becomes
/// top-level). The worker keeps its own session id and control socket.
/// Returns the new parent's host (`ts://<name>`) when it is not this one.
pub(crate) async fn write_parent(
    bs: &Babysit,
    id: &str,
    parent: Option<&str>,
) -> Result<Option<String>> {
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
    let parent_host = match parent {
        Some(parent) => {
            let host = check_new_parent(bs, id, parent).await?;
            stored.insert("parent".into(), parent.into());
            host
        }
        None => {
            stored.remove("parent");
            None
        }
    };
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
    mark_session_changed(bs, id).await?;
    Ok(parent_host)
}

/// A new parent of `id` must be running, and it and its ancestors must not
/// lead back to `id`. Called with the session tree locked, so the links on
/// this host are checked and changed atomically. A parent or ancestor that
/// is not here is looked up on the other babysit hosts ([`OtherHosts`]):
/// a snapshot, as nothing locks their registries, and an error when a host
/// that may have it cannot be read. Returns the parent's host when it is
/// another one.
async fn check_new_parent(bs: &Babysit, id: &str, parent: &str) -> Result<Option<String>> {
    use crate::other_hosts::OtherHosts;

    validate_id(parent)?;
    let mut seen = std::collections::HashSet::from([id.to_owned()]);
    let mut others = OtherHosts::default();
    let mut parent_host = None;
    let mut current = parent.to_owned();
    loop {
        if current == id {
            return Err(anyhow!("parent {parent} would create a cycle"));
        }
        // Concurrent changes on different hosts can leave a cycle above the
        // new parent; `--clear` on one of its links breaks it.
        if !seen.insert(current.clone()) {
            return Err(anyhow!(
                "the ancestors of {parent} already form a cycle at {current}; break it with `babysit parent -s {current} --clear` on its host"
            ));
        }
        let ancestor = if resolve_one(bs, &current).await.is_ok() {
            let meta = read_meta(bs, &current).await?;
            if meta.id != current {
                return Err(anyhow!("no session matching `{current}`"));
            }
            if current == parent && !is_owner_alive(&meta, &read_status(bs, parent).await?) {
                return Err(anyhow!("parent {parent} is not running"));
            }
            meta.parent
        } else {
            let remote = others.find(bs, &current).await.map_err(|why| {
                if current == parent {
                    anyhow!("cannot find parent {parent}: {why}")
                } else {
                    anyhow!("cannot verify ancestor {current} of {parent}: {why}")
                }
            })?;
            if current == parent {
                if !remote.running {
                    return Err(anyhow!("parent {parent} on {} is not running", remote.host));
                }
                parent_host = Some(remote.host);
            }
            remote.parent
        };
        let Some(ancestor) = ancestor else { break };
        current = ancestor;
    }
    Ok(parent_host)
}

/// Write an attention note for a session (`babysit flag`). Creates the
/// session dir if needed so it works regardless of the worker's state.
pub async fn write_note(bs: &Babysit, id: &str, message: &str) -> Result<()> {
    ensure_session_dir(bs, id).await?;
    write_atomic(&bs.note_path(id), message.as_bytes()).await?;
    mark_session_changed(bs, id).await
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
        Ok(()) => mark_session_changed(bs, id).await,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Size from which the registry marker is started over by its next writer.
const MARKER_MAX_BYTES: u64 = 64 * 1024;

/// Tell `babysit events` streams that session `id` changed in a way they do
/// not otherwise watch for: a finished session's note, title or parent. The
/// marker is a journal with a line per change, so that a stream re-checks only
/// the sessions named since it last read it (see [`marked_since`]). Call it
/// after the change itself.
pub(crate) async fn mark_session_changed(bs: &Babysit, id: &str) -> Result<()> {
    store_marker(bs, &bs.registry_marker_path(), marker_line(id), append_line).await
}

/// Like [`mark_session_changed`], for sessions that were deleted.
pub(crate) async fn mark_sessions_removed(bs: &Babysit, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let lines = ids.iter().map(|id| marker_line(id)).collect();
    store_marker(bs, &bs.registry_marker_path(), lines, append_line).await
}

/// What the registry marker says changed between two reads of it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Marked {
    /// Only these sessions (possibly none).
    Sessions(std::collections::HashSet<String>),
    /// Possibly every session.
    All,
}

/// Compare the registry marker's contents with those of an earlier read.
/// Anything but whole lines naming a session appended to the earlier contents
/// means [`Marked::All`]: the journal was started over, or an older babysit,
/// which does not name the session, replaced it.
pub(crate) fn marked_since(before: Option<&[u8]>, now: Option<&[u8]>) -> Marked {
    let Some(added) = now
        .unwrap_or_default()
        .strip_prefix(before.unwrap_or_default())
    else {
        return Marked::All;
    };
    if added.is_empty() {
        return Marked::Sessions(Default::default());
    }
    let Some(lines) = std::str::from_utf8(added)
        .ok()
        .and_then(|added| added.strip_suffix('\n'))
    else {
        return Marked::All;
    };
    lines
        .split('\n')
        .map(|line| match line.split(' ').collect::<Vec<_>>()[..] {
            [_, _, _, id] if !id.is_empty() => Some(id.to_owned()),
            _ => None,
        })
        .collect::<Option<_>>()
        .map_or(Marked::All, Marked::Sessions)
}

/// Where marker `path` is written while the disk is full.
fn spill_marker_path(bs: &Babysit, path: &Path) -> Option<PathBuf> {
    Some(bs.spill_dir()?.join(path.file_name()?))
}

/// The contents of the marker at `path` (see [`mark_session_changed`]): the disk's
/// and the spill directory's, which it is written to while the disk is full.
pub(crate) fn read_marker(bs: &Babysit, path: &Path) -> Option<Vec<u8>> {
    let disk = std::fs::read(path).ok();
    let spill = spill_marker_path(bs, path).and_then(|path| std::fs::read(path).ok());
    match (disk, spill) {
        (None, None) => None,
        (disk, spill) => Some([disk.unwrap_or_default(), spill.unwrap_or_default()].concat()),
    }
}

/// A line no other marker write has: `pid nanos count`, then the session's id.
fn marker_line(id: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = WRITES.fetch_add(1, Ordering::Relaxed);
    format!("{} {nanos} {count} {id}\n", std::process::id())
}

/// Append `line` in one write, so that concurrent writers do not mix. A file
/// that has grown large is emptied first: readers then no longer find what
/// they read before, and re-check everything, including what a concurrent
/// writer appended just before.
fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    if file.metadata()?.len() >= MARKER_MAX_BYTES {
        file.set_len(0)?;
    }
    file.write_all(line.as_bytes())
}

/// Write `line` to the marker at `path` with `write`, or to the spill
/// directory when the disk is full.
async fn store_marker(
    bs: &Babysit,
    path: &Path,
    line: String,
    write: fn(&Path, &str) -> std::io::Result<()>,
) -> Result<()> {
    let path = path.to_path_buf();
    let spill = spill_marker_path(bs, &path);
    tokio::task::spawn_blocking(move || {
        let error = match write(&path, &line) {
            Ok(()) => return Ok(()),
            Err(error) => anyhow::Error::new(error).context(format!("writing {}", path.display())),
        };
        let Some(spill) = spill.filter(|_| crate::spill::is_storage_full(&error)) else {
            return Err(error);
        };
        if let Some(dir) = spill.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        write(&spill, &line).map_err(|_| error)
    })
    .await?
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
    write_atomic(&bs.title_path(id), title.as_bytes())
        .await
        .with_context(|| format!("writing title for {id}"))?;
    // A title can change on a finished session, which `babysit events` only
    // re-checks when the registry is marked.
    mark_session_changed(bs, id).await?;
    Ok(title)
}

/// Remove a session's title. A missing title is fine.
pub async fn clear_title(bs: &Babysit, id: &str) -> Result<()> {
    match tokio::fs::remove_file(bs.title_path(id)).await {
        Ok(()) => mark_session_changed(bs, id).await,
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

/// Set a session's activity (`babysit activity`), with [`write_atomic`]: a
/// private temp file in the session dir, then a rename, so every write gets a
/// new inode and a stamp comparison sees it. The session dir must already
/// exist.
///
/// The registry is not marked: only a live session reports its activity, and
/// `babysit events` re-checks every live session's files on each scan, while a
/// mark would make every stream re-check every finished session on each turn
/// of a busy program.
pub async fn write_activity(bs: &Babysit, id: &str, activity: Activity) -> Result<()> {
    write_atomic(&bs.activity_path(id), activity.as_str().as_bytes())
        .await
        .with_context(|| format!("writing activity for {id}"))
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

pub(crate) fn list_ids_blocking(bs: &Babysit) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for (dir, spill) in registry_dirs(bs) {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            // The spill directory is a fallback: never fail a listing for it.
            Err(_) if spill => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("reading registry {}", dir.display()));
            }
        };
        let first_spilled = ids.len();
        for entry in entries {
            let entry = entry.with_context(|| format!("reading registry {}", dir.display()))?;
            ids.extend(registry_id(
                &entry.file_name(),
                entry.file_type().map(|t| t.is_dir()),
            ));
        }
        if spill {
            // A session on disk is not also listed from the spill directory
            // (it is there only while moving).
            let (disk, spilled) = ids.split_at(first_spilled);
            let disk: std::collections::HashSet<&String> = disk.iter().collect();
            let spilled: Vec<String> = spilled
                .iter()
                .filter(|id| !disk.contains(id))
                .cloned()
                .collect();
            ids.truncate(first_spilled);
            ids.extend(spilled);
        }
    }
    Ok(ids)
}

/// The directories sessions are listed from: `<root>/sessions`, then the
/// spill directory's `sessions` (true) if there is one.
pub(crate) fn registry_dirs(bs: &Babysit) -> Vec<(PathBuf, bool)> {
    let mut dirs = vec![(bs.sessions_dir(), false)];
    dirs.extend(bs.spill_sessions_dir().map(|dir| (dir, true)));
    dirs
}

/// The session id of a registry entry named `name`, given whether it is a
/// directory. An entry whose type cannot be read is skipped like any entry
/// that is not a session: on filesystems without `d_type` the type comes
/// from an `lstat` that fails with `NotFound` when a concurrent `prune`
/// removed the session after the listing, which must not fail the whole
/// listing.
fn registry_id(name: &std::ffi::OsStr, is_dir: std::io::Result<bool>) -> Option<String> {
    match is_dir {
        Ok(true) => name.to_str().map(str::to_string),
        Ok(false) | Err(_) => None,
    }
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
            babysit_start: None,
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
        // No serve here: a parent that is not on this host cannot be looked
        // up elsewhere.
        let bs = Babysit::new(&root).with_sockets_dir(root.join("sockets"));
        for id in ["a", "b", "c"] {
            let mut meta = test_meta(id);
            meta.babysit_pid = std::process::id();
            write_meta_with_tty(&bs, &meta, false, (120, 40))
                .await
                .unwrap();
            write_status(&bs, id, &Status::starting()).await.unwrap();
        }
        tokio::try_join!(
            write_parent(&bs, "b", Some("a")),
            write_parent(&bs, "c", Some("b"))
        )
        .unwrap();
        for parent in ["a", "A", "c", "missing"] {
            assert!(
                write_parent(&bs, "a", Some(parent)).await.is_err(),
                "{parent}"
            );
        }
        assert!(write_parent(&bs, "A", Some("c")).await.is_err());
        assert_eq!(read_meta(&bs, "a").await.unwrap().parent, None);
        write_parent(&bs, "c", Some("a")).await.unwrap();
        assert_eq!(
            read_meta(&bs, "c").await.unwrap().parent.as_deref(),
            Some("a")
        );
        // A missing ancestor may live on another host and lead back to b.
        tokio::fs::remove_dir_all(bs.session_dir("a"))
            .await
            .unwrap();
        let error = write_parent(&bs, "b", Some("c")).await.unwrap_err();
        assert!(error.to_string().contains("ancestor a"));
        let b = read_meta(&bs, "b").await.unwrap();
        assert_eq!(b.parent.as_deref(), Some("a"));

        let mut status = Status::starting();
        status.state = State::Exited;
        write_status(&bs, "b", &status).await.unwrap();
        let error = write_parent(&bs, "c", Some("b")).await.unwrap_err();
        assert!(error.to_string().contains("not running"));
        let file = tokio::fs::metadata(bs.meta_path("c")).await.unwrap();
        assert_eq!(file.permissions().mode() & 0o077, 0);
        assert!(!read_tty(&bs, "c").await.unwrap());
        assert_eq!(read_size(&bs, "c").await, Some((120, 40)));
        // Clearing makes it top-level, whatever its parent's state, and
        // keeps the worker's metadata; clearing again is a no-op.
        write_parent(&bs, "c", None).await.unwrap();
        assert_eq!(read_meta(&bs, "c").await.unwrap().parent, None);
        write_parent(&bs, "c", None).await.unwrap();
        assert!(!read_tty(&bs, "c").await.unwrap());
        assert_eq!(read_size(&bs, "c").await, Some((120, 40)));
        assert!(write_parent(&bs, "missing", None).await.is_err());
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
            let worker_alive = is_worker_alive(&meta);
            let status = read_status(bs, &id).await.unwrap_or(Status {
                last_change: meta.started_at,
                ..Status::starting()
            });
            let note = read_note(bs, &id).await;
            let title = read_title(bs, &id).await;
            let activity = read_activity(bs, &id).await;
            entries.push((meta, status, worker_alive, note, title, activity));
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.1.last_change));
        entries
            .into_iter()
            .map(|(m, s, worker_alive, note, title, activity)| {
                SessionInfo::from_parts(m, s, worker_alive, note, title, activity)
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
                babysit_start: None,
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
            babysit_start: None,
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
                    babysit_start: None,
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
        // Whether or not a full list filled the cache, which it neither reads
        // nor rewrites.
        let later = std::time::SystemTime::now() + 2 * crate::cache::RACY_MARGIN;
        for cached in [0, 5] {
            let (recent, hits) =
                read_sessions_blocking(&bs, &NamespaceFilter::All, since, later).unwrap();
            assert_eq!(hits, 0);
            assert_eq!(ids(recent), expected);
            assert_eq!(ListCache::load(&bs).len(), cached);
            read_sessions_blocking(&bs, &NamespaceFilter::All, None, later).unwrap();
        }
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

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "babysit-session-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ))
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn pids_that_name_no_single_process_are_never_alive() {
        // `kill(0, 0)` would probe our own process group, and a pid above
        // `i32::MAX` a negative (group) pid.
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(u32::MAX));
        assert!(!is_pid_alive(i32::MAX as u32 + 1));
        assert!(is_pid_alive(std::process::id()));
        assert_eq!(process_start_time(0), None);
        assert_eq!(process_start_time(u32::MAX), None);
    }

    /// The start time of another user's process is readable, so a worker
    /// pid reused by a root daemon is not taken for the worker. Pid 1
    /// (`launchd`) belongs to root; `proc_pidinfo(PROC_PIDTBSDINFO)` refuses it
    /// to a normal user.
    #[cfg(target_os = "macos")]
    #[test]
    fn start_time_of_a_root_process_is_readable() {
        let start = process_start_time(1).expect("start time of pid 1");
        // Microseconds since the epoch, after 2001 and not in the future.
        let now = u64::try_from(Utc::now().timestamp_micros()).unwrap();
        assert!(start > 1_000_000_000_000_000 && start <= now, "{start}");
        // Our own process started after launchd.
        let own = process_start_time(std::process::id()).unwrap();
        assert!(own >= start && own <= now, "{own}");
    }

    #[test]
    fn proc_stat_start_time_is_field_22_after_the_command_name() {
        // A command name may contain spaces and parentheses.
        let stat = "42 (a) b (c) S 1 42 42 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 98765 1000 10";
        assert_eq!(parse_proc_stat_start(stat), Some(98765));
        assert_eq!(parse_proc_stat_start("42 (x) S 1 2"), None);
        assert_eq!(parse_proc_stat_start("garbage"), None);
    }

    /// A pid reused by another process does not keep a session alive once
    /// the worker's start time is recorded; metadata without one keeps the
    /// pid-only check.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn worker_liveness_compares_the_recorded_start_time() {
        let pid = std::process::id();
        let start = process_start_time(pid).expect("own start time is readable");
        assert_eq!(process_start_time(pid), Some(start));
        let mut meta = test_meta("w");
        meta.babysit_pid = pid;
        meta.babysit_start = Some(start);
        assert!(is_worker_alive(&meta));
        meta.babysit_start = Some(start + 1);
        assert!(!is_worker_alive(&meta));
        meta.babysit_start = None;
        assert!(is_worker_alive(&meta));
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        meta.babysit_pid = dead.id();
        assert!(!is_worker_alive(&meta));
        // The field is optional on disk, and round-trips.
        meta.babysit_start = Some(start);
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["babysit_start"], start);
        let parsed: Meta = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.babysit_start, Some(start));
        let old: Meta = serde_json::from_str(
            r#"{"id":"a","cmd":["x"],"babysit_pid":1,"started_at":"2025-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(old.babysit_start, None);
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("babysit_start")
                .is_none()
        );
    }

    #[test]
    fn marked_since_names_only_sessions_appended_to_the_journal() {
        let named = |ids: &[&str]| Marked::Sessions(ids.iter().map(|id| id.to_string()).collect());
        let since =
            |before: &str, now: &str| marked_since(Some(before.as_bytes()), Some(now.as_bytes()));
        assert_eq!(marked_since(None, None), named(&[]));
        assert_eq!(marked_since(None, Some(b"1 2 0 a\n")), named(&["a"]));
        assert_eq!(since("1 2 0 a\n", "1 2 0 a\n"), named(&[]));
        assert_eq!(
            since("1 2 0 a\n", "1 2 0 a\n1 3 1 b\n9 4 0 c\n"),
            named(&["b", "c"])
        );
        // Started over, removed, or replaced by a babysit that names no session.
        assert_eq!(since("1 2 0 a\n", "1 3 1 b\n"), Marked::All);
        assert_eq!(since("1 2 0 a\n", ""), Marked::All);
        assert_eq!(marked_since(Some(b"1 2 0 a\n"), None), Marked::All);
        assert_eq!(since("1 2 0 a\n", "1 2 0 a\n1 3 1\n"), Marked::All);
        // A line cut short, and one written after it.
        assert_eq!(since("", "1 2 0 a"), Marked::All);
        assert_eq!(since("", "1 2 0 1 3 1 b\n"), Marked::All);
    }

    #[tokio::test]
    async fn the_registry_marker_keeps_concurrent_changes_and_starts_over_when_large() {
        let root = std::env::temp_dir().join(format!(
            "babysit-marker-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let bs = Babysit::new(&root);
        let path = bs.registry_marker_path();
        let writes: Vec<_> = (0..50)
            .map(|n| {
                let bs = bs.clone();
                tokio::spawn(async move { mark_session_changed(&bs, &format!("s{n}")).await })
            })
            .collect();
        for write in writes {
            write.await.unwrap().unwrap();
        }
        let before = read_marker(&bs, &path);
        let Marked::Sessions(ids) = marked_since(None, before.as_deref()) else {
            panic!("a session is not named");
        };
        assert_eq!(ids.len(), 50);

        let mut large = before.unwrap();
        large.resize(MARKER_MAX_BYTES as usize, b'\n');
        std::fs::write(&path, &large).unwrap();
        mark_session_changed(&bs, "last").await.unwrap();
        let now = read_marker(&bs, &path);
        assert!(now.as_ref().unwrap().len() < 100);
        assert_eq!(marked_since(Some(&large), now.as_deref()), Marked::All);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_recent_list_equals_the_filtered_full_list_with_or_without_an_index() {
        let root = std::env::temp_dir().join(format!(
            "babysit-index-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let bs = Babysit::new(&root);
        let now = Utc::now();
        let write = async |id: &str, state: State, minutes: i64| {
            let meta = Meta {
                id: id.into(),
                cmd: vec!["true".into()],
                babysit_pid: 0x7fff_fff0,
                babysit_start: None,
                started_at: now - chrono::Duration::days(30),
                namespace: None,
                parent: None,
                cwd: None,
            };
            write_meta(&bs, &meta).await.unwrap();
            let status = Status {
                state,
                exit_code: state.is_terminal().then_some(0),
                last_change: now - chrono::Duration::minutes(minutes),
                ..Status::starting()
            };
            write_status(&bs, id, &status).await.unwrap();
        };
        for (n, minutes) in [0, 1, 59, 60, 61, 119, 120, 1439, 1441, 40_000]
            .iter()
            .enumerate()
        {
            write(&format!("done-{n}"), State::Exited, *minutes).await;
        }
        write("dead", State::Running, 50_000).await;
        write("starting", State::Starting, 50_000).await;

        let same = async |bs: &Babysit| {
            for minutes in [0, 2, 60, 120, 1440, 100_000] {
                let cutoff = now - chrono::Duration::minutes(minutes);
                let sorted = |sessions: Vec<SessionFiles>| {
                    let mut ids: Vec<_> = sessions.into_iter().map(|s| s.meta.id).collect();
                    ids.sort();
                    ids
                };
                let all = read_sessions(bs, &NamespaceFilter::All, None)
                    .await
                    .unwrap();
                let expected = sorted(
                    all.into_iter()
                        .filter(|s| is_recent(s.status.as_ref().unwrap(), cutoff))
                        .collect(),
                );
                let recent = read_sessions(bs, &NamespaceFilter::All, Some(cutoff));
                assert_eq!(sorted(recent.await.unwrap()), expected, "{minutes} minutes");
            }
        };
        same(&bs).await;
        // Sessions from before the index.
        std::fs::remove_dir_all(root.join("live")).unwrap();
        std::fs::remove_dir_all(root.join("finished")).unwrap();
        same(&bs).await;
        // A worker without the index finishes a session: only its status changes.
        let status = Status {
            state: State::Exited,
            exit_code: Some(0),
            last_change: now,
            ..Status::starting()
        };
        write_atomic(
            &bs.status_path("dead"),
            &serde_json::to_vec(&status).unwrap(),
        )
        .await
        .unwrap();
        same(&bs).await;
        // A deleted session, still indexed.
        std::fs::remove_dir_all(bs.session_dir("done-0")).unwrap();
        same(&bs).await;

        // Old sessions are not candidates at all.
        let ids = crate::index::candidates(&bs, now).unwrap();
        assert!(!ids.contains(&"done-9".to_string()), "{ids:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn registry_entries_whose_type_cannot_be_read_are_skipped() {
        use std::ffi::OsStr;
        let gone = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(registry_id(OsStr::new("a"), Err(gone)), None);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(registry_id(OsStr::new("a"), Err(denied)), None);
        assert_eq!(registry_id(OsStr::new("a"), Ok(false)), None);
        assert_eq!(registry_id(OsStr::new("a"), Ok(true)), Some("a".into()));
    }

    /// The worker's claim makes the state root, `sessions/` and the session
    /// directory private, and every session file babysit writes is 0600.
    #[tokio::test]
    async fn session_state_is_private() {
        let root = temp_root("private");
        let bs = Babysit::new(&root);
        claim_worker_id(&bs, "p").await.unwrap();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&bs.sessions_dir()), 0o700);
        assert_eq!(mode(&bs.session_dir("p")), 0o700);
        write_meta_with_tty(&bs, &test_meta("p"), true, (80, 24))
            .await
            .unwrap();
        write_status(&bs, "p", &Status::starting()).await.unwrap();
        write_note(&bs, "p", "n").await.unwrap();
        write_title(&bs, "p", "t").await.unwrap();
        write_size(&bs, "p", (100, 30)).await.unwrap();
        write_activity(&bs, "p", Activity::Busy).await.unwrap();
        let mut names = Vec::new();
        for entry in std::fs::read_dir(bs.session_dir("p")).unwrap() {
            let entry = entry.unwrap();
            assert_eq!(mode(&entry.path()), 0o600, "{:?}", entry.file_name());
            names.push(entry.file_name().into_string().unwrap());
        }
        names.sort();
        // No temp file is left behind.
        assert_eq!(
            names,
            [
                "activity",
                "meta.json",
                "note",
                "size",
                "status.json",
                "title"
            ]
        );
        assert_eq!(read_size(&bs, "p").await, Some((100, 30)));
        assert_eq!(read_meta(&bs, "p").await.unwrap().id, "p");
        // A second claim of the same id fails.
        assert!(claim_worker_id(&bs, "p").await.is_err());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    /// An existing root and `sessions/` with group or other permissions are
    /// tightened (keeping the owner's bits), and a symlinked root is
    /// followed, not replaced.
    #[tokio::test]
    async fn existing_state_dirs_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_root("tighten");
        let real = base.join("real");
        std::fs::create_dir_all(real.join("sessions")).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(
            real.join("sessions"),
            std::fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let bs = Babysit::new(&link);
        ensure_state_dirs(&bs).await.unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(mode(&real), 0o700);
        assert_eq!(mode(&real.join("sessions")), 0o700);
        // A refused `chmod` (a filesystem with fixed modes) is not an error.
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut tried = false;
        ensure_private_state_dir_with(&real, |_, permissions| {
            assert_eq!(permissions.mode() & 0o777, 0o700);
            tried = true;
            Err(std::io::Error::from_raw_os_error(nix::libc::EPERM))
        })
        .unwrap();
        assert!(tried);
        assert_eq!(mode(&real), 0o755);
        // A root that is a file is an error, not replaced.
        let file = base.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_state_dirs(&Babysit::new(&file)).await.is_err());
        tokio::fs::remove_dir_all(base).await.unwrap();
    }

    /// A failed atomic write leaves neither the target nor a temp file.
    #[tokio::test]
    async fn failed_atomic_write_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_root("atomic");
        std::fs::create_dir_all(dir.join("target")).unwrap();
        // Renaming a file over a non-empty directory fails after the temp
        // file was written.
        std::fs::write(dir.join("target").join("x"), b"x").unwrap();
        assert!(write_atomic(&dir.join("target"), b"data").await.is_err());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["target"]);
        write_atomic(&dir.join("ok"), b"data").await.unwrap();
        assert_eq!(std::fs::read(dir.join("ok")).unwrap(), b"data");
        assert_eq!(
            std::fs::metadata(dir.join("ok"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    /// A claim removes uploads left by an earlier session with the same id.
    #[tokio::test]
    async fn claim_removes_stale_uploads() {
        let root = temp_root("uploads");
        let bs = Babysit::new(&root);
        std::fs::create_dir_all(bs.uploads_dir("u")).unwrap();
        std::fs::write(bs.uploads_dir("u").join("old"), b"x").unwrap();
        std::fs::create_dir_all(bs.uploads_dir("other")).unwrap();
        claim_worker_id(&bs, "u").await.unwrap();
        assert!(!bs.uploads_dir("u").exists());
        assert!(bs.uploads_dir("other").exists());
        tokio::fs::remove_dir_all(root).await.unwrap();
    }

    /// A listing probes each worker before reading its status: a worker
    /// that records its exit and exits right after the probe is listed as
    /// exited, and one found dead before the read is dead.
    #[tokio::test]
    async fn list_probes_the_worker_before_reading_the_status() {
        let root = temp_root("probe-order");
        let bs = Babysit::new(&root);
        for id in ["exits", "died"] {
            claim_worker_id(&bs, id).await.unwrap();
            write_meta(&bs, &test_meta(id)).await.unwrap();
            let running = Status {
                state: State::Running,
                ..Status::starting()
            };
            write_status(&bs, id, &running).await.unwrap();
        }
        let exited = Status {
            state: State::Exited,
            exit_code: Some(0),
            ..Status::starting()
        };
        let exited_json = serde_json::to_vec(&exited).unwrap();
        // The worker of `exits` finishes cleanly between the probe and the
        // status read; the worker of `died` is already gone.
        let probe = |meta: &Meta| {
            if meta.id == "exits" {
                std::fs::write(bs.status_path(&meta.id), &exited_json).unwrap();
            }
            false
        };
        let (sessions, _) = read_sessions_probed(
            &bs,
            &NamespaceFilter::All,
            None,
            std::time::SystemTime::now(),
            &probe,
        )
        .unwrap();
        let infos = session_infos(sessions);
        let status = |id: &str| {
            let info = infos.iter().find(|info| info.id == id).unwrap();
            (info.status.clone(), info.alive)
        };
        assert_eq!(status("exits"), ("exited".into(), false));
        assert_eq!(status("died"), ("dead".into(), false));
        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
