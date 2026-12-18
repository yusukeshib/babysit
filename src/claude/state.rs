//! Session state shared by the processes of one Claude Code process: its MCP
//! server (the babysit tools and the poller) and its hook handlers.
//!
//! Key: the Claude Code process, as `<pid>-<start time>`. The MCP server is a
//! direct child of Claude Code (its parent pid) and hooks get `$CLAUDE_PID`
//! (or run as its children), so both derive the same key without a
//! handshake. The start time keeps a reused pid from inheriting a dead
//! process's state. A key whose process is gone is stale and removed by the
//! next MCP server.
//!
//! Files in a state directory:
//!   activity          "busy" or "idle": whether Claude is running a turn.
//!   session.json      the Claude session (id, model, transcript), from SessionStart.
//!   mcp.pid           the MCP server's pid.
//!   sessions/<id>.json  the babysit sessions this Claude started or addressed (Meta).
//!   notify/*.json     pending notifications (process exits, settled agents),
//!                     written by the MCP server, claimed once by rename.
//!   claims/           one-time claims (a settle collected or notified once).
//!   waiter            the one hook process that waits to wake Claude.
//!   usage.jsonl       usage charged to this session for agents it started.
//!   limits.json       an agent's own task counters (agent side, hooks).
//!   exiting           present once an agent is stopping itself.
//!   reaper            token of an agent's armed idle-reap timer process.
//!   shutdown-request  babysit_kill { id: "self" }: stop after the reply.
//!   quit-done         SessionEnd ran the quit cleanup.

use super::util::{js_num, random_hex};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STATE_ROOT_ENV: &str = "BABYSIT_CLAUDE_STATE_DIR";

pub fn state_root() -> PathBuf {
    if let Some(dir) = std::env::var_os(STATE_ROOT_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into());
    home.join(".babysit").join("claude-state")
}

/// Start time of `pid` (epoch seconds), or None when it is not running.
pub fn process_start_time(pid: i32) -> Option<i64> {
    if pid <= 1 {
        return None;
    }
    let output = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_lstart(String::from_utf8_lossy(&output.stdout).trim())
}

/// `ps -o lstart` text (`Fri Dec 18 06:14:43 2026`, local time) as epoch seconds.
pub fn parse_lstart(text: &str) -> Option<i64> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() != 5 {
        return None;
    }
    let normalized = words[1..].join(" ");
    let naive = chrono::NaiveDateTime::parse_from_str(&normalized, "%b %d %H:%M:%S %Y").ok()?;
    use chrono::TimeZone;
    chrono::Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|t| t.timestamp())
}

/// The exact arguments of `pid` (argv, the program first), or None when
/// they cannot be read.
pub fn process_args(pid: i32) -> Option<Vec<String>> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let raw = raw.strip_suffix(b"\0").unwrap_or(&raw);
        if raw.is_empty() {
            return None;
        }
        Some(
            raw.split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    }
    #[cfg(target_os = "macos")]
    {
        use nix::libc;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        // SAFETY: a size query (no output buffer) on a valid three-word name.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` holds `size` bytes, which the kernel fills at most.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        parse_procargs2(&buf[..size.min(buf.len())])
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// macOS `KERN_PROCARGS2`: argc (a native int), the executable path, NUL
/// padding, then argc NUL-terminated arguments (the environment follows).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    let rest = &buf[4..];
    let path_end = rest.iter().position(|b| *b == 0)?;
    let mut rest = &rest[path_end..];
    while let [0, tail @ ..] = rest {
        rest = tail;
    }
    let mut args = Vec::with_capacity(argc);
    for _ in 0..argc {
        let end = rest.iter().position(|b| *b == 0)?;
        args.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        rest = &rest[end + 1..];
    }
    Some(args)
}

pub fn state_key(pid: i32) -> Option<String> {
    process_start_time(pid).map(|start| format!("{pid}-{start}"))
}

pub fn state_dir_for(pid: i32) -> Option<PathBuf> {
    let key = state_key(pid)?;
    let dir = state_root().join("state").join(key);
    for sub in ["notify", "sessions", "claims"] {
        std::fs::create_dir_all(dir.join(sub)).ok()?;
    }
    Some(dir)
}

pub fn is_alive(pid: i32) -> bool {
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
        Ok(()) => true,
        Err(err) => err == nix::errno::Errno::EPERM,
    }
}

/// Remove state directories of Claude processes that are gone.
pub fn remove_stale_states() {
    let dir = state_root().join("state");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let pattern = regex::Regex::new(r"^(\d+)-(\d+)$").expect("valid");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(captures) = pattern.captures(&name) else {
            continue;
        };
        let Ok(pid) = captures[1].parse::<i32>() else {
            continue;
        };
        if is_alive(pid) && state_key(pid).as_deref() == Some(name.as_str()) {
            continue;
        }
        let _ = std::fs::remove_dir_all(dir.join(&name));
    }
}

pub fn write_atomic(file: &Path, content: &str) -> std::io::Result<()> {
    let temp = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        file.display(),
        std::process::id(),
        random_hex(16)
    ));
    std::fs::write(&temp, content)?;
    std::fs::rename(&temp, file).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

pub fn read_text(file: &Path) -> Option<String> {
    std::fs::read_to_string(file).ok()
}

pub fn read_json<T: DeserializeOwned>(file: &Path) -> Option<T> {
    serde_json::from_str(&read_text(file)?).ok()
}

fn claim_file(dir: &Path, key: &str) -> PathBuf {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join("claims").join(safe)
}

/// Claim `key` once across processes; true for the one claimant.
pub fn claim_once(dir: &Path, key: &str) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(claim_file(dir, key))
        .is_ok()
}

pub fn is_claimed(dir: &Path, key: &str) -> bool {
    claim_file(dir, key).exists()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Busy,
    Idle,
}

impl Activity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
        }
    }
}

pub fn read_activity(dir: &Path) -> Option<Activity> {
    match read_text(&dir.join("activity"))?.trim() {
        "busy" => Some(Activity::Busy),
        "idle" => Some(Activity::Idle),
        _ => None,
    }
}

pub fn write_activity(dir: &Path, activity: Activity) {
    let _ = write_atomic(&dir.join("activity"), activity.as_str());
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub content: String,
    #[serde(default)]
    pub created_at: i64,
}

pub fn queue_notification(dir: &Path, notification: &Notification) {
    let name = format!("{:015}-{}.json", notification.created_at, random_hex(32));
    if let Ok(text) = serde_json::to_string(notification) {
        let _ = write_atomic(&dir.join("notify").join(name), &text);
    }
}

/// Pending notification files, oldest first.
pub fn pending_notifications(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir.join("notify")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    names
}

/// Claim every pending notification (each exactly once across processes: the
/// rename succeeds for one claimant only) and return them, oldest first.
pub fn claim_notifications(dir: &Path) -> Vec<Notification> {
    let mut claimed = Vec::new();
    for name in pending_notifications(dir) {
        let from = dir.join("notify").join(&name);
        let to = PathBuf::from(format!("{}.claimed-{}", from.display(), std::process::id()));
        if std::fs::rename(&from, &to).is_err() {
            continue;
        }
        let notification = read_json::<Notification>(&to);
        let _ = std::fs::remove_file(&to);
        if let Some(notification) = notification {
            claimed.push(notification);
        }
    }
    claimed
}

/// The text that wakes Claude for `notifications` (self-explanatory: hooks
/// show it as a hook error).
pub fn notification_text(notifications: &[Notification]) -> String {
    let mut parts = vec![
        "babysit notification (not an error; it reports work you started with the babysit tools):"
            .to_string(),
    ];
    parts.extend(notifications.iter().map(|n| n.content.trim().to_string()));
    parts.join("\n\n")
}

// ---------------------------------------------------------------------------
// tracked sessions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SubagentBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_usage_tokens: Option<f64>,
}

impl SubagentBudget {
    pub fn is_empty(&self) -> bool {
        self.max_cost.is_none()
            && self.max_turns.is_none()
            && self.max_tool_calls.is_none()
            && self.max_usage_tokens.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageTotals {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cost: f64,
}

impl UsageTotals {
    pub fn tokens(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

pub fn format_usage(totals: &UsageTotals) -> String {
    format!("${:.4} ({} tokens)", totals.cost, js_num(totals.tokens()))
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// A babysit session this Claude started (or addressed: a reference).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    /// The id the model uses (the name, or a generated one).
    pub id: String,
    /// The session's id in its host's babysit registry.
    pub babysit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// "process" or "subagent".
    pub kind: String,
    /// Not started here: addressed by its babysit id.
    #[serde(default, skip_serializing_if = "is_false")]
    pub reference: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reap_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<SubagentBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_group: Option<String>,
    /// Process: its exit was reported (notification, wait or kill).
    #[serde(default, skip_serializing_if = "is_false")]
    pub notified: bool,
    /// Process: a foreground wait reports its exit (the poller holds back).
    #[serde(default, skip_serializing_if = "is_false")]
    pub waiting_inline: bool,
    /// Process: never notify (killed here).
    #[serde(default, skip_serializing_if = "is_false")]
    pub suppressed: bool,
    /// Agent: start of the window of the answer owed to this session (log offset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_offset: Option<u64>,
    /// Agent: an answer is owed (a task or message sent from here, not yet collected).
    #[serde(default, skip_serializing_if = "is_false")]
    pub owed: bool,
    /// Agent: cumulative usage already charged to this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged: Option<UsageTotals>,
}

impl Meta {
    pub fn is_process(&self) -> bool {
        self.kind == "process"
    }
    pub fn is_agent(&self) -> bool {
        self.kind == "subagent"
    }
    pub fn host_or_local(&self) -> &str {
        self.host.as_deref().unwrap_or(super::bs::LOCAL_HOST)
    }
}

pub fn meta_file(dir: &Path, id: &str) -> PathBuf {
    dir.join("sessions").join(format!("{id}.json"))
}

pub fn read_meta(dir: &Path, id: &str) -> Option<Meta> {
    read_json(&meta_file(dir, id))
}

pub fn write_meta(dir: &Path, meta: &Meta) {
    if let Ok(text) = serde_json::to_string(meta) {
        let _ = write_atomic(&meta_file(dir, &meta.id), &text);
    }
}

pub fn update_meta(dir: &Path, id: &str, update: impl FnOnce(&mut Meta)) -> Option<Meta> {
    let mut meta = read_meta(dir, id)?;
    update(&mut meta);
    write_meta(dir, &meta);
    Some(meta)
}

pub fn all_meta(dir: &Path) -> Vec<Meta> {
    let Ok(entries) = std::fs::read_dir(dir.join("sessions")) else {
        return Vec::new();
    };
    let mut metas: Vec<Meta> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?;
            read_meta(dir, id)
        })
        .collect();
    metas.sort_by_key(|m| m.started_at);
    metas
}

// ---------------------------------------------------------------------------
// usage ledger
// ---------------------------------------------------------------------------

/// Usage charged to a session for one agent's settled work.
pub fn append_usage(dir: &Path, delta: &UsageTotals, id: &str, at: i64) {
    use std::io::Write;
    let mut entry = serde_json::to_value(delta).unwrap_or_default();
    entry["id"] = id.into();
    entry["at"] = at.into();
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("usage.jsonl"))
    {
        let _ = writeln!(file, "{entry}");
    }
}

pub fn usage_totals(dir: Option<&Path>) -> UsageTotals {
    let mut totals = UsageTotals::default();
    let Some(dir) = dir else {
        return totals;
    };
    for line in read_text(&dir.join("usage.jsonl"))
        .unwrap_or_default()
        .lines()
    {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let get = |key: &str| {
            entry[key]
                .as_f64()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0)
        };
        totals.input += get("input");
        totals.output += get("output");
        totals.cache_read += get("cacheRead");
        totals.cache_write += get("cacheWrite");
        totals.cost += get("cost");
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lstart() {
        let a = parse_lstart("Fri Dec 18 06:14:43 2026").unwrap();
        let b = parse_lstart("Fri Dec  5 06:14:43 2026").unwrap();
        assert!(a > b);
        assert!(parse_lstart("garbage").is_none());
        let own = process_start_time(std::process::id() as i32).unwrap();
        assert!((chrono::Utc::now().timestamp() - own).abs() < 3600 * 24);
    }

    #[test]
    fn process_arguments() {
        let mut raw = 3i32.to_ne_bytes().to_vec();
        raw.extend(
            b"/usr/bin/claude\0\0\0claude\0-p\0a prompt with --input-format stream-json\0HOME=/x\0",
        );
        assert_eq!(
            parse_procargs2(&raw).unwrap(),
            ["claude", "-p", "a prompt with --input-format stream-json"]
        );
        assert!(parse_procargs2(&raw[..20]).is_none());
        // This test process: its exact arguments.
        let own = process_args(std::process::id() as i32).unwrap();
        assert_eq!(own, std::env::args().collect::<Vec<_>>());
    }

    #[test]
    fn meta_round_trip_uses_camel_case() {
        let meta = Meta {
            id: "a".into(),
            babysit_id: "a-1".into(),
            kind: "subagent".into(),
            owed: true,
            prompt_offset: Some(12),
            ..Meta::default()
        };
        let text = serde_json::to_string(&meta).unwrap();
        assert!(text.contains("\"babysitId\":\"a-1\"") && text.contains("\"promptOffset\":12"));
        assert!(!text.contains("notified"));
        assert_eq!(serde_json::from_str::<Meta>(&text).unwrap(), meta);
        assert_eq!(
            format_usage(&UsageTotals {
                input: 100.0,
                output: 60_021.0,
                cache_read: 100_000.0,
                cache_write: 0.0,
                cost: 0.00583
            }),
            "$0.0058 (160121 tokens)"
        );
    }
}
