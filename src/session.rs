use crate::paths::Babysit;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Static metadata, written once at session start.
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
    pub cmd: Vec<String>,
    pub state: String,
    pub alive: bool,
    /// What a client should show: `starting`, `running`, `dead` (the owner
    /// died without recording an exit), `exited` or `killed`.
    pub status: String,
    pub exit_code: Option<i32>,
    pub note: Option<String>,
    pub started_at: String,
    pub last_change: String,
}

impl SessionInfo {
    pub(crate) fn from_parts(meta: Meta, status: Status, note: Option<String>) -> Self {
        let alive = is_owner_alive(&meta, &status);
        Self {
            alive,
            status: status_str(status.state, alive).to_string(),
            state: state_str(status.state).to_string(),
            id: meta.id,
            namespace: meta.namespace,
            cmd: meta.cmd,
            exit_code: status.exit_code,
            note,
            started_at: meta.started_at.to_rfc3339(),
            last_change: status.last_change.to_rfc3339(),
        }
    }
}

impl SessionInfo {
    /// Records whether the owner is alive, keeping `status` consistent.
    pub(crate) fn set_alive(&mut self, alive: bool) {
        self.alive = alive;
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
        let ids = list_ids(self).await?;
        let mut entries: Vec<(Meta, Status, Option<String>)> = Vec::new();
        for id in &ids {
            let Ok(meta) = read_meta(self, id).await else {
                continue;
            };
            if !filter.matches(meta.namespace.as_deref()) {
                continue;
            }
            let status = read_status(self, id).await.unwrap_or(Status {
                last_change: meta.started_at,
                ..Status::starting()
            });
            let note = read_note(self, id).await;
            entries.push((meta, status, note));
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.1.last_change));

        Ok(entries
            .into_iter()
            .map(|(m, s, note)| SessionInfo::from_parts(m, s, note))
            .collect())
    }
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
fn validate_id(id: &str) -> Result<()> {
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

/// Generate a short, human-friendly session id ("3a7f"-style).
pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let mix = nanos.wrapping_mul(2862933555777941757).wrapping_add(pid);
    format!("{:04x}", (mix as u16))
}

/// Generate a short id that doesn't collide with an existing session dir.
///
/// The 16-bit space behind `new_id` is small, so without a check two
/// concurrent sessions could hash to the same id and clobber each other's
/// directory (meta/status/socket). Retry until we find a free one; fall
/// back to a raw id if the space is somehow exhausted.
pub async fn new_unique_id(bs: &Babysit) -> String {
    for _ in 0..10_000 {
        let id = new_id();
        if !tokio::fs::try_exists(bs.session_dir(&id))
            .await
            .unwrap_or(false)
        {
            return id;
        }
    }
    new_id()
}

pub async fn write_meta(bs: &Babysit, meta: &Meta) -> Result<()> {
    write_meta_json(bs, meta, serde_json::to_vec_pretty(meta)?).await
}

pub(crate) async fn write_meta_with_tty(bs: &Babysit, meta: &Meta, tty: bool) -> Result<()> {
    let stored = StoredMeta { meta, tty };
    write_meta_json(bs, meta, serde_json::to_vec_pretty(&stored)?).await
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

/// Write an attention note for a session (`babysit flag`). Creates the
/// session dir if needed so it works regardless of the worker's state.
pub async fn write_note(bs: &Babysit, id: &str, message: &str) -> Result<()> {
    tokio::fs::create_dir_all(bs.session_dir(id)).await?;
    tokio::fs::write(bs.note_path(id), message.as_bytes()).await?;
    Ok(())
}

/// Clear a session's attention note (`babysit unflag`). Missing note is fine.
pub async fn clear_note(bs: &Babysit, id: &str) -> Result<()> {
    match tokio::fs::remove_file(bs.note_path(id)).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Read a session's attention note, if flagged. A present-but-empty file
/// still counts as flagged and yields an empty string.
pub async fn read_note(bs: &Babysit, id: &str) -> Option<String> {
    let bytes = tokio::fs::read(bs.note_path(id)).await.ok()?;
    Some(String::from_utf8_lossy(&bytes).trim().to_string())
}

/// Enumerate all session ids by listing `<root>/sessions/`.
pub async fn list_ids(bs: &Babysit) -> Result<Vec<String>> {
    let dir = bs.sessions_dir();
    let mut rd = match tokio::fs::read_dir(&dir).await {
        Ok(rd) => rd,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading registry {}", dir.display()));
        }
    };
    let mut ids = Vec::new();
    while let Some(entry) = rd.next_entry().await? {
        if entry.file_type().await?.is_dir()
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

async fn resolve_one(bs: &Babysit, s: &str) -> Result<String> {
    let ids = list_ids(bs).await?;
    if ids.iter().any(|i| i == s) {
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

        write_meta_with_tty(&bs, &meta, false).await.unwrap();
        assert!(!read_tty(&bs, &meta.id).await.unwrap());
        let restored = read_meta(&bs, &meta.id).await.unwrap();
        assert_eq!(restored.id, meta.id);
        assert_eq!(restored.cmd, meta.cmd);
        assert!(read_tty(&bs, "missing").await.is_err());

        tokio::fs::remove_dir_all(root).await.unwrap();
    }
}
