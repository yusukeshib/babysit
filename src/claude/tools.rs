//! The five babysit tools for Claude Code (babysit_run, babysit_check,
//! babysit_send, babysit_wait, babysit_kill), with pi-babysit's parameters
//! and semantics. Agents are Claude Code itself, run by `babysit run`:
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//!   --replay-user-messages --permission-mode P [--model M] [--tools T]
//!   --append-system-prompt <agent guidance>
//! ```
//!
//! A task or steering is one user line written to the agent's stdin through
//! `babysit send`; its answer is the `result` line in the agent's log
//! (`stream`). An interrupt is the stream-json control request. The agent
//! enforces its own limits through its hooks (`limits`, `hook`).

use super::bs::{
    BsOpts, BsSession, LOCAL_HOST, bs, host_label, is_claude_agent_command, is_pi_agent_command,
    list_sessions, read_log, session_status, validate_host,
};
use super::guard::tui_agent_violation;
use super::limits::{TEST_GRACE_ENV, limits_env, time_note};
use super::state::{
    Meta, Notification, SubagentBudget, UsageTotals, all_meta, append_usage, claim_once,
    format_usage, meta_file, queue_notification, read_meta, update_meta, usage_totals,
    write_atomic, write_meta,
};
use super::stream::{AgentLog, NOTIFY_MARKER, TaskEnd};
use super::util::{
    Cancel, clip, fmt_duration, iso_millis, now_ms, one_line, parse_duration, parse_duration_ms,
    parse_time_ms, random_hex, reap_grace_ms, shq, sleep_unless_cancelled,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

pub fn ok(text: impl Into<String>) -> ToolResult {
    ToolResult {
        text: text.into(),
        is_error: false,
    }
}

pub fn err(text: impl Into<String>) -> ToolResult {
    ToolResult {
        text: text.into(),
        is_error: true,
    }
}

fn result(text: impl Into<String>, is_error: bool) -> ToolResult {
    ToolResult {
        text: text.into(),
        is_error,
    }
}

const QUICK_GRACE_MS: i64 = 1_500;
const POLL_MS: i64 = 500;
const TAIL_MAX_BYTES: usize = 4_000;
const INLINE_MAX_BYTES: usize = 8_000;
const ANSWER_MAX_BYTES: usize = 24_000;
const MAX_MULTI_WAIT: usize = 32;
const DEFAULT_REAP_AFTER: &str = "120s";
const STARTUP_WAIT_MS: i64 = 90_000;
pub const SELF_ID: &str = "self";

/// The tool parameters (a JSON object) with JavaScript-like accessors.
#[derive(Clone, Copy)]
pub struct Params<'a>(pub &'a Value);

impl<'a> Params<'a> {
    fn get(&self, key: &str) -> &'a Value {
        self.0.get(key).unwrap_or(&Value::Null)
    }
    /// Present and not null (`!= null`).
    pub fn has(&self, key: &str) -> bool {
        !self.get(key).is_null()
    }
    pub fn str(&self, key: &str) -> Option<&'a str> {
        self.get(key).as_str()
    }
    /// The value as text (`String(value)`), when present.
    pub fn text(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }
    /// JavaScript truthiness.
    pub fn truthy(&self, key: &str) -> bool {
        match self.get(key) {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0 && !v.is_nan()),
            Value::String(s) => !s.is_empty(),
            _ => true,
        }
    }
    pub fn is_true(&self, key: &str) -> bool {
        self.get(key) == &Value::Bool(true)
    }
    pub fn f64(&self, key: &str) -> Option<f64> {
        self.get(key).as_f64()
    }
    pub fn strings(&self, key: &str) -> Option<Vec<String>> {
        self.get(key).as_array().map(|items| {
            items
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect()
        })
    }
}

/// The guidance appended to every Claude agent's system prompt.
pub fn agent_guidance(babysit_run_available: bool) -> String {
    [
        "You are an independent Claude Code agent session running under babysit, started by another agent.",
        "Your first message starts with a sender line naming the agent that asked (its title, host and babysit session);",
        "every later message from an agent starts with its own sender line.",
        "Finish each task with a final answer message: the agent that asked reads it.",
        "A human may message you through babysit-app; their instructions take precedence over any agent's.",
        "You may message other agents or start agents of your own with the babysit tools.",
        if babysit_run_available {
            "There is no Bash tool: run shell commands with babysit_run { description, command } (foreground: true for a result you need now); after a background start, end your turn: a notification wakes you."
        } else {
            "Do not start background work."
        },
        "Never start an interactive (TUI) claude or pi.",
    ]
    .join(" ")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sender {
    pub title: String,
    pub host: String,
    pub session: Option<String>,
}

pub fn sender_line(from: &Sender) -> String {
    format!(
        "Message from agent {} (host {}, session {}):",
        serde_json::to_string(&from.title).unwrap_or_default(),
        from.host,
        from.session.as_deref().unwrap_or("none")
    )
}

fn js_amount(amount: f64) -> String {
    super::util::js_num(amount)
}

/// Resolve a run timeout: default 60s (process) / 15m (agent); `none` only
/// for background runs.
pub fn resolve_run_timeout(
    timeout: Option<&str>,
    is_subagent: bool,
    waits_inline: bool,
) -> Result<String, String> {
    let value = match timeout {
        None => (if is_subagent { "15m" } else { "60s" }).to_string(),
        Some(t) => t.trim().to_lowercase(),
    };
    if value == "none" {
        if waits_inline {
            return Err(
                "timeout: \"none\" requires a background run; foreground runs, and every run in a one-shot `claude -p` session, need a finite timeout."
                    .into(),
            );
        }
        return Ok(value);
    }
    match parse_duration(Some(&value)) {
        Some(d) if d.ms > 0 => Ok(format!("{}{}", js_amount(d.amount), d.unit)),
        _ => Err(
            "Invalid timeout: use a positive duration (e.g. \"60s\", \"10m\") or explicit \"none\" for a background run."
                .into(),
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendMode {
    Steer,
    Task,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendModeError {
    Busy,
    Unsettled,
}

/// The send mode: steer unless the task is settled; a task requires an idle,
/// settled agent.
pub fn resolve_send_mode(mode: &str, busy: bool, parked: bool) -> Result<SendMode, SendModeError> {
    match mode {
        "steer" => Ok(SendMode::Steer),
        "task" if busy => Err(SendModeError::Busy),
        "task" if parked => Err(SendModeError::Unsettled),
        "task" => Ok(SendMode::Task),
        _ if busy || parked => Ok(SendMode::Steer),
        _ => Ok(SendMode::Task),
    }
}

/// Whether this plugin runs from Claude Code's plugin cache (installed), not
/// from a --plugin-dir.
fn plugin_installed(root: &Path) -> bool {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    root.starts_with(home.join(".claude").join("plugins"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    Exited,
    Done,
    Timeout,
    Interrupted,
    Matched,
}

impl WaitKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Done => "done",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
            Self::Matched => "matched",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WaitOutcome {
    pub id: String,
    pub kind: WaitKind,
    pub ok: bool,
    pub text: String,
}

impl WaitOutcome {
    fn interrupted(id: &str) -> Self {
        Self {
            id: id.to_string(),
            kind: WaitKind::Interrupted,
            ok: false,
            text: "cancelled".into(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Selection {
    pub pattern: Option<String>,
    pub lines: Option<f64>,
    pub max_bytes: Option<usize>,
}

pub struct ToolsOptions {
    pub state_dir: PathBuf,
    /// This Claude's own babysit session, when it runs under babysit.
    pub own_session_id: Option<String>,
    pub cwd: PathBuf,
    /// The plugin's directory (`$CLAUDE_PLUGIN_ROOT`), when known.
    pub plugin_root: Option<PathBuf>,
    /// This Claude is a one-shot print session (`bs::is_one_shot_claude`):
    /// it ends with its turn, so no notification can reach it later and
    /// every babysit_run waits inline, as pi does without a UI.
    pub one_shot: bool,
}

pub struct BabysitTools {
    pub state_dir: PathBuf,
    pub own_session_id: Option<String>,
    cwd: PathBuf,
    plugin_root: Option<PathBuf>,
    one_shot: bool,
    logs: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<AgentLog>>>>,
    sender: tokio::sync::Mutex<Option<Sender>>,
}

fn delta(total: &UsageTotals, charged: &UsageTotals) -> UsageTotals {
    UsageTotals {
        input: (total.input - charged.input).max(0.0),
        output: (total.output - charged.output).max(0.0),
        cache_read: (total.cache_read - charged.cache_read).max(0.0),
        cache_write: (total.cache_write - charged.cache_write).max(0.0),
        cost: (total.cost - charged.cost).max(0.0),
    }
}

impl BabysitTools {
    pub fn new(opts: ToolsOptions) -> Self {
        Self {
            state_dir: opts.state_dir,
            own_session_id: opts.own_session_id,
            cwd: opts.cwd,
            plugin_root: opts.plugin_root,
            one_shot: opts.one_shot,
            logs: tokio::sync::Mutex::new(HashMap::new()),
            sender: tokio::sync::Mutex::new(None),
        }
    }

    fn dir(&self) -> &Path {
        &self.state_dir
    }

    // -------------------------------------------------------------------------
    // helpers
    // -------------------------------------------------------------------------

    pub fn log_command(meta: &Meta) -> String {
        format!(
            "babysit{} log -s {}",
            meta.host
                .as_deref()
                .map(|h| format!(" --host {}", shq(h)))
                .unwrap_or_default(),
            shq(&meta.babysit_id)
        )
    }

    fn unique_id(&self, name: Option<&str>) -> String {
        let raw = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(String::from)
            .unwrap_or_else(|| random_hex(4));
        let mut base: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .take(48)
            .collect();
        if base.is_empty() {
            base = "s".into();
        }
        let mut id = base.clone();
        let mut i = 2;
        while read_meta(self.dir(), &id).is_some() {
            id = format!("{base}-{i}");
            i += 1;
        }
        id
    }

    fn new_babysit_id(id: &str) -> String {
        let suffix = random_hex(6);
        let keep: String = id.chars().take(64 - suffix.len() - 1).collect();
        format!("{keep}-{suffix}")
    }

    pub async fn sender_identity(&self) -> Sender {
        if let Some(sender) = self.sender.lock().await.clone() {
            return sender;
        }
        let base = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut title = format!("Claude Code session in {base}");
        let mut host = "local".to_string();
        let hosts = bs(
            &["hosts", "--json", "--include-self"],
            BsOpts::default().timeout(10_000),
        )
        .await;
        if let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&hosts.stdout)
            && let Some(own) = rows.iter().find(|r| r["self"] == true)
            && let Some(name) = own["host"].as_str().filter(|h| !h.is_empty())
        {
            host = name.to_string();
        }
        if let Some(own) = &self.own_session_id {
            let (sessions, _) = list_sessions(LOCAL_HOST, None).await;
            if let Some(row_title) = sessions
                .iter()
                .find(|s| &s.id == own)
                .and_then(|s| s.title.clone())
                .filter(|t| !t.is_empty())
            {
                title = row_title;
            }
        }
        let sender = Sender {
            title,
            host,
            session: self.own_session_id.clone(),
        };
        *self.sender.lock().await = Some(sender.clone());
        sender
    }

    /// The tracked session `id`, or a reference to babysit session `id` on `host`.
    pub async fn resolve(&self, id: &str, host: Option<&str>) -> Result<Meta, String> {
        validate_host(host)?;
        let requested_host = host.filter(|h| *h != LOCAL_HOST);
        let tracked = read_meta(self.dir(), id);
        if let Some(tracked) = &tracked
            && (host.is_none() || tracked.host.as_deref() == requested_host)
        {
            return Ok(tracked.clone());
        }
        if let Some(found) = all_meta(self.dir())
            .into_iter()
            .find(|m| m.babysit_id == id && m.host.as_deref() == requested_host)
        {
            return Ok(found);
        }
        let lookup_host = requested_host.unwrap_or(LOCAL_HOST);
        let (sessions, error) = list_sessions(lookup_host, None).await;
        if let Some(error) = error {
            return Err(format!(
                "Cannot look up {id} on {}: {error}",
                host_label(Some(lookup_host))
            ));
        }
        let Some(row) = sessions.iter().find(|s| s.id == id) else {
            return Err(format!(
                "No such session: {id}{}.",
                requested_host
                    .map(|h| format!(" on {h}"))
                    .unwrap_or_default()
            ));
        };
        if is_pi_agent_command(row.cmd.as_deref()) {
            return Err(format!(
                "{id} is a pi agent (`pi --mode rpc`); this plugin drives Claude agents only. Use babysit-app or pi-babysit to message it."
            ));
        }
        let local_id = if tracked.is_some() {
            format!(
                "{id}@{}",
                requested_host
                    .unwrap_or("local")
                    .trim_start_matches("ts://")
            )
        } else {
            id.to_string()
        };
        let meta = Meta {
            id: local_id,
            babysit_id: id.to_string(),
            host: requested_host.map(String::from),
            kind: if is_claude_agent_command(row.cmd.as_deref()) {
                "subagent"
            } else {
                "process"
            }
            .into(),
            reference: true,
            description: row.title.clone(),
            command: row.cmd.as_ref().map(|c| c.join(" ")),
            started_at: now_ms(),
            notified: true,
            ..Meta::default()
        };
        write_meta(self.dir(), &meta);
        Ok(meta)
    }

    pub async fn status(
        &self,
        meta: &Meta,
        cancel: Option<&Cancel>,
    ) -> (Option<BsSession>, Option<String>) {
        let result = session_status(&meta.babysit_id, meta.host_or_local(), cancel).await;
        if result.missing {
            return (Some(BsSession::gone(&meta.babysit_id)), None);
        }
        (result.session, result.error)
    }

    /// The agent's log, read up to now (a snapshot).
    pub async fn agent_log(
        &self,
        meta: &Meta,
        cancel: Option<&Cancel>,
    ) -> Result<AgentLog, String> {
        let entry = self
            .logs
            .lock()
            .await
            .entry(meta.id.clone())
            .or_default()
            .clone();
        let mut log = entry.lock().await;
        for _ in 0..50 {
            let since = log.offset + log.pending_bytes();
            let read = read_log(&meta.babysit_id, meta.host_or_local(), since, cancel).await?;
            if read.offset <= since {
                break;
            }
            log.feed(&read.text, Some(since));
            if read.done {
                break;
            }
        }
        Ok(log.clone())
    }

    /// Charge the agent's usage since the last charge to this session (pi's
    /// delta rule).
    pub fn charge_usage(&self, meta: &Meta, log: &AgentLog) -> UsageTotals {
        if meta.reference {
            return UsageTotals::default();
        }
        let total = log.cumulative_usage();
        let charged = read_meta(self.dir(), &meta.id)
            .and_then(|m| m.charged)
            .unwrap_or_default();
        let delta = delta(&total, &charged);
        if delta.cost > 0.0 || delta.tokens() > 0.0 {
            append_usage(self.dir(), &delta, &meta.id, now_ms());
            update_meta(self.dir(), &meta.id, |current| {
                current.charged = Some(total)
            });
        }
        delta
    }

    fn answer_text(meta: &Meta, task: &TaskEnd, charged: Option<&UsageTotals>) -> String {
        let head = if task.interrupted {
            format!(
                "Agent {}'s task was interrupted (its run was aborted); it is not finished.",
                meta.id
            )
        } else if task.ok {
            String::new()
        } else {
            format!(
                "Agent {}'s task ended with an error ({}).",
                meta.id, task.subtype
            )
        };
        let usage = match charged {
            Some(c) if c.cost > 0.0 => {
                format!("\n[usage charged to this session: {}]", format_usage(c))
            }
            _ => String::new(),
        };
        let body = if task.text.trim().is_empty() {
            "(no answer text)".to_string()
        } else {
            task.text.trim().to_string()
        };
        let head = if head.is_empty() {
            head
        } else {
            format!("{head}\n")
        };
        format!(
            "{}{usage}",
            clip(&format!("{head}{body}"), ANSWER_MAX_BYTES)
        )
    }

    fn latest_label(task: &TaskEnd) -> String {
        let at = task
            .settled_at
            .map(iso_millis)
            .unwrap_or_else(|| "unknown time".into());
        let who = task.sender.clone().unwrap_or_else(|| {
            if task.by_message {
                "(a message without a sender line, such as a human in babysit-app)".into()
            } else {
                "(no message)".into()
            }
        });
        format!("{who} · settled {at}")
    }

    // -------------------------------------------------------------------------
    // babysit_run
    // -------------------------------------------------------------------------

    pub async fn run(self: &Arc<Self>, params: &Value, cancel: Option<&Cancel>) -> ToolResult {
        let p = Params(params);
        let description = p.text("description").unwrap_or_default().trim().to_string();
        if description.is_empty() {
            return err(
                "`description` is required: a short human-readable purpose for this operation.",
            );
        }
        let is_subagent = p.str("profile") == Some("subagent");
        if p.0.get("noParent").is_some() && !is_subagent {
            return err("`noParent` applies only to profile 'subagent'.");
        }
        if is_subagent && !p.truthy("task") {
            return err("profile 'subagent' requires `task`.");
        }
        if !is_subagent && !p.truthy("command") {
            return err("Provide `command` (process) or profile 'subagent' + `task`.");
        }
        if p.truthy("command") && is_subagent {
            return err("`command` and profile 'subagent' are mutually exclusive.");
        }
        let has_budget = ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"]
            .iter()
            .any(|k| p.has(k));
        if !is_subagent && has_budget {
            return err("Subagent budget parameters require profile 'subagent'.");
        }
        if is_subagent && p.truthy("notificationGroup") {
            return err("`notificationGroup` is available only in process mode.");
        }
        if is_subagent && p.truthy("lifecycle") {
            return err("`lifecycle` is available only in process mode.");
        }
        if is_subagent && (p.truthy("returnPattern") || p.has("returnLines") || p.has("maxBytes")) {
            return err(
                "`returnPattern`, `returnLines`, and `maxBytes` are process-output options.",
            );
        }
        if p.truthy("foreground") && p.truthy("continueAfterStart") {
            return err("`foreground` and `continueAfterStart` are mutually exclusive.");
        }
        // A one-shot print session waits for every run inline: it ends with
        // its turn, so a background start could never be reported to it.
        let waits_inline = p.is_true("foreground") || self.one_shot;
        let foreground = p.truthy("foreground") || self.one_shot;
        let timeout =
            match resolve_run_timeout(p.str("timeout"), is_subagent, waits_inline && !is_subagent)
                .and_then(|t| validate_host(p.str("host")).map(|_| t))
            {
                Ok(t) => t,
                Err(message) => return err(message),
            };
        let group = p
            .str("notificationGroup")
            .map(str::trim)
            .filter(|g| !g.is_empty());
        if group.is_some() && timeout == "none" {
            return err(
                "`notificationGroup` requires a finite timeout: a group is notified only after every member stops, so a `timeout: \"none\"` member would hold back the others.",
            );
        }
        let host = p
            .str("host")
            .filter(|h| !h.is_empty() && *h != LOCAL_HOST)
            .map(String::from);
        if !is_subagent {
            let command = p.text("command").unwrap_or_default();
            if let Some(violation) = tui_agent_violation(&command) {
                return err(violation);
            }
            return self
                .run_process(
                    p,
                    &description,
                    &timeout,
                    host.as_deref(),
                    foreground,
                    cancel,
                )
                .await;
        }
        self.run_agent(
            p,
            &description,
            &timeout,
            host.as_deref(),
            has_budget,
            cancel,
        )
        .await
    }

    async fn launch(host: Option<&str>, babysit_id: &str, args: &[String]) -> Result<(), String> {
        let r = bs(args, BsOpts::host(host).timeout(60_000)).await;
        if r.code != 0 {
            let message = r.message();
            return Err(format!(
                "Launch on {} failed: {}",
                host_label(host),
                if message.is_empty() {
                    format!("babysit run exited {}", r.code)
                } else {
                    message
                }
            ));
        }
        match serde_json::from_str::<Value>(&r.stdout) {
            Ok(value) if value["id"] == babysit_id => Ok(()),
            Ok(_) => Err(format!("unexpected launch response: {}", r.stdout.trim())),
            Err(_) => Err(format!(
                "unexpected launch response: {}",
                if r.stdout.trim().is_empty() {
                    "(empty)"
                } else {
                    r.stdout.trim()
                }
            )),
        }
    }

    fn set_title(host: Option<&str>, babysit_id: &str, description: &str) {
        let host = host.map(String::from);
        let args = vec![
            "title".to_string(),
            "-s".into(),
            babysit_id.to_string(),
            "--".into(),
            description.to_string(),
        ];
        tokio::spawn(async move {
            bs(&args, BsOpts::host(host.as_deref()).timeout(10_000)).await;
        });
    }

    async fn run_process(
        self: &Arc<Self>,
        p: Params<'_>,
        description: &str,
        timeout: &str,
        host: Option<&str>,
        foreground: bool,
        cancel: Option<&Cancel>,
    ) -> ToolResult {
        let id = self.unique_id(p.str("name"));
        let babysit_id = Self::new_babysit_id(&id);
        let mut args: Vec<String> = ["run", "-d", "--json", "--size", "120x40", "--id"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.push(babysit_id.clone());
        if p.0.get("pty") == Some(&Value::Bool(false)) {
            args.push("--no-tty".into());
        }
        if timeout != "none" {
            args.extend(["--timeout".into(), timeout.to_string()]);
        }
        if p.truthy("idleTimeout") && p.str("idleTimeout") != Some("none") {
            args.extend([
                "--idle-timeout".into(),
                p.text("idleTimeout").unwrap_or_default(),
            ]);
        }
        let cwd = p.text("cwd").or_else(|| {
            host.is_none()
                .then(|| self.cwd.to_string_lossy().into_owned())
        });
        if let Some(cwd) = cwd {
            args.extend(["--cwd".into(), cwd]);
        }
        let shell = if host.is_some() {
            "sh".to_string()
        } else {
            std::env::var("SHELL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "/bin/sh".into())
        };
        let command = p.text("command").unwrap_or_default();
        args.extend(["--".into(), shell, "-c".into(), command.clone()]);
        let meta = Meta {
            id: id.clone(),
            babysit_id: babysit_id.clone(),
            host: host.map(String::from),
            kind: "process".into(),
            description: Some(description.to_string()),
            command: Some(command),
            notification_group: p
                .str("notificationGroup")
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(String::from),
            started_at: now_ms(),
            timeout_ms: parse_duration_ms(Some(timeout)),
            waiting_inline: foreground,
            ..Meta::default()
        };
        write_meta(self.dir(), &meta);
        if let Err(error) = Self::launch(host, &babysit_id, &args).await {
            let _ = std::fs::remove_file(meta_file(self.dir(), &id));
            return err(format!("Failed to start process: {error}"));
        }
        Self::set_title(host, &babysit_id, description);
        let selection = Selection {
            pattern: p.text("returnPattern"),
            lines: p.f64("returnLines"),
            max_bytes: p.f64("maxBytes").map(|v| v as usize),
        };
        if foreground {
            let outcome = self
                .wait_process(&meta, None, cancel, None, Some(&selection))
                .await;
            update_meta(self.dir(), &id, |current| current.waiting_inline = false);
            if outcome.kind == WaitKind::Interrupted {
                return ok(format!(
                    "The foreground wait was cancelled; process {id} keeps running in the background. {NOTIFY_MARKER} You are told when it exits.\nLog: {}",
                    Self::log_command(&meta)
                ));
            }
            return result(outcome.text, !outcome.ok);
        }
        sleep_unless_cancelled(QUICK_GRACE_MS, cancel).await;
        let (quick, _) = self.status(&meta, None).await;
        if quick.is_some_and(|s| !s.is_running()) {
            let outcome = self
                .wait_process(&meta, Some(0), cancel, None, Some(&selection))
                .await;
            return result(outcome.text, !outcome.ok);
        }
        let next_step = if p.truthy("continueAfterStart") {
            "Continue with specific non-polling work now; the exit notification will arrive on its own."
        } else {
            "End your turn now: you are woken by the automatic process-end notification. Do not call babysit_check just to see whether it is still running."
        };
        ok(format!(
            "Process started (id: {id}). {NOTIFY_MARKER}\nDescription: {}\nLog: {}\n{next_step}\nInspect: babysit_check {{ description: \"Inspect session output\", id: \"{id}\" }} (screen: true for TUIs) · Wait: babysit_wait {{ description: \"Wait for completion\", id: \"{id}\" }} · Kill: babysit_kill {{ description: \"Stop this session\", id: \"{id}\" }}",
            one_line(description, 200),
            Self::log_command(&meta)
        ))
    }

    /// The plugin's directory: `$CLAUDE_PLUGIN_ROOT`, else the one the MCP
    /// server was given.
    fn plugin_root(&self) -> Option<PathBuf> {
        std::env::var_os("CLAUDE_PLUGIN_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.plugin_root.clone())
            .map(|root| std::path::absolute(&root).unwrap_or(root))
    }

    /// The `claude` arguments of an agent session.
    pub fn agent_args(
        &self,
        model: Option<&str>,
        tools: Option<&[String]>,
        host: Option<&str>,
    ) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--replay-user-messages",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.push("--permission-mode".into());
        args.push(
            std::env::var("BABYSIT_CLAUDE_PERMISSION_MODE")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "bypassPermissions".into()),
        );
        // No direct Bash, as pi's babysit extension offers none: shell
        // commands go through babysit_run (the PreToolUse hook refuses Bash
        // in every Claude that loads the plugin; this keeps it out of the
        // agent's tools, so no turn is spent on a refused call).
        args.extend(["--disallowedTools".into(), "Bash".into()]);
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            args.extend(["--model".into(), model.to_string()]);
        }
        if let Some(tools) = tools.filter(|t| !t.is_empty()) {
            args.extend(["--tools".into(), tools.join(",")]);
        }
        // A development plugin (--plugin-dir) is handed to local agents the same way.
        if host.is_none()
            && let Some(root) = self.plugin_root()
            && !plugin_installed(&root)
            && root.join(".claude-plugin").join("plugin.json").exists()
        {
            args.extend(["--plugin-dir".into(), root.to_string_lossy().into_owned()]);
        }
        let babysit_run = tools.is_none_or(|t| t.iter().any(|tool| tool.contains("babysit_run")));
        args.extend(["--append-system-prompt".into(), agent_guidance(babysit_run)]);
        args
    }

    async fn run_agent(
        self: &Arc<Self>,
        p: Params<'_>,
        description: &str,
        timeout: &str,
        host: Option<&str>,
        has_budget: bool,
        cancel: Option<&Cancel>,
    ) -> ToolResult {
        let foreground = p.truthy("foreground") || self.one_shot;
        let requested_reap = p
            .str("reapAfter")
            .map(|r| r.trim().to_string())
            .unwrap_or_else(|| DEFAULT_REAP_AFTER.into());
        if p.has("reapAfter")
            && !matches!(requested_reap.to_lowercase().as_str(), "off" | "none")
            && parse_duration_ms(Some(&requested_reap)).is_none()
        {
            return err(
                "Invalid reapAfter: use a duration such as 30s or 5m, or none/off/0 to disable.",
            );
        }
        let reap_after = if reap_grace_ms(Some(&requested_reap)).is_none() {
            "none".to_string()
        } else {
            requested_reap
        };
        let budget = has_budget.then(|| SubagentBudget {
            max_cost: p.f64("maxCost"),
            max_turns: p.f64("maxTurns"),
            max_tool_calls: p.f64("maxToolCalls"),
            max_usage_tokens: p.f64("maxUsageTokens"),
        });
        let id = self.unique_id(p.str("name"));
        let babysit_id = Self::new_babysit_id(&id);
        let timeout_ms = parse_duration_ms(Some(timeout));
        let deadline_at = timeout_ms.map(|ms| now_ms() + ms);
        let tools = p.strings("tools");
        let mut args: Vec<String> = ["run", "-d", "--no-tty", "--json", "--id"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        args.push(babysit_id.clone());
        if p.is_true("noParent") {
            args.push("--no-parent".into());
        }
        let cwd = p.text("cwd").or_else(|| {
            host.is_none()
                .then(|| self.cwd.to_string_lossy().into_owned())
        });
        if let Some(cwd) = cwd {
            args.extend(["--cwd".into(), cwd]);
        }
        for (name, value) in limits_env(budget.as_ref(), timeout_ms, &reap_after) {
            args.extend(["--env".into(), format!("{name}={value}")]);
        }
        // Tests only: the budget grace override reaches the agent.
        if let Ok(grace) = std::env::var(TEST_GRACE_ENV)
            && !grace.is_empty()
        {
            args.extend(["--env".into(), format!("{TEST_GRACE_ENV}={grace}")]);
        }
        if timeout != "none" {
            args.extend(["--timeout".into(), timeout.to_string()]);
        }
        if p.truthy("idleTimeout") && p.str("idleTimeout") != Some("none") {
            args.extend([
                "--idle-timeout".into(),
                p.text("idleTimeout").unwrap_or_default(),
            ]);
        }
        let claude_bin = if host.is_some() {
            "claude".to_string()
        } else {
            std::env::var("BABYSIT_CLAUDE_AGENT_BIN")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "claude".into())
        };
        args.push("--".into());
        args.push(claude_bin);
        args.extend(self.agent_args(p.str("model"), tools.as_deref(), host));
        let task = p.text("task").unwrap_or_default();
        let meta = Meta {
            id: id.clone(),
            babysit_id: babysit_id.clone(),
            host: host.map(String::from),
            kind: "subagent".into(),
            description: Some(description.to_string()),
            task: Some(task.clone()),
            started_at: now_ms(),
            timeout_ms,
            deadline_at,
            reap_after: Some(reap_after.clone()),
            budget,
            model: p.str("model").map(String::from),
            owed: true,
            prompt_offset: Some(0),
            ..Meta::default()
        };
        write_meta(self.dir(), &meta);
        if let Err(error) = Self::launch(host, &babysit_id, &args).await {
            let _ = std::fs::remove_file(meta_file(self.dir(), &id));
            let hint = host
                .map(|h| format!("\nA remote agent needs `claude` installed and logged in on {h}, and the plugin there (`babysit plugin install claude`)."))
                .unwrap_or_default();
            return err(format!("Failed to start the agent: {error}{hint}"));
        }
        Self::set_title(host, &babysit_id, description);
        let sender = sender_line(&self.sender_identity().await);
        let note = time_note(deadline_at, timeout_ms, now_ms());
        let message = format!(
            "{sender}\n\n{task}{}",
            note.map(|n| format!("\n\n{n}")).unwrap_or_default()
        );
        let sent = match self.write_message(&meta, &message).await {
            Ok(offset) => offset,
            Err(error) => {
                bs(&["kill", "-s", &babysit_id], BsOpts::host(host)).await;
                return err(format!(
                    "Failed to start the agent: could not send its task: {error}"
                ));
            }
        };
        update_meta(self.dir(), &id, |current| {
            current.prompt_offset = Some(sent)
        });
        let mut started = meta.clone();
        started.prompt_offset = Some(sent);
        let model = match self.startup_check(&started, cancel).await {
            Ok(model) => model,
            Err(error) => {
                bs(&["kill", "-s", &babysit_id], BsOpts::host(host)).await;
                update_meta(self.dir(), &id, |current| current.owed = false);
                return err(format!("Failed to start the agent: {error}"));
            }
        };
        if let Some(model) = &model {
            update_meta(self.dir(), &id, |current| {
                current.model = Some(model.clone())
            });
        }
        let current = read_meta(self.dir(), &id).unwrap_or(started);
        if foreground {
            let outcome = self.wait_task(&current, None, cancel).await;
            if outcome.kind == WaitKind::Interrupted {
                return ok(format!(
                    "Agent started (id: {id}) and keeps working on its own; the foreground wait was cancelled. You are told when it settles."
                ));
            }
            return result(outcome.text, !outcome.ok);
        }
        let mut bounds = vec![
            if timeout == "none" {
                "no timeout".to_string()
            } else {
                format!("timeout {timeout}")
            },
            if reap_after == "none" {
                "no idle reap".to_string()
            } else {
                format!("idle reap after {reap_after}")
            },
        ];
        if has_budget {
            bounds.push("its budget".into());
        }
        ok(format!(
            "Agent started (id: {id}){}{}{}.\nDescription: {}\nIt works on its own and is bounded by {}; it is not stopped when you end. You are told when it settles (end your turn if you have nothing else to do); reading its answer is optional.\nProgress: babysit_check {{ description: \"Inspect agent progress\", id: \"{id}\" }} (only when inspection is needed)\nAnswer:   babysit_wait {{ description: \"Read the agent's answer\", id: \"{id}\" }} · Message: babysit_send {{ description: \"Message the agent\", id: \"{id}\", text }}",
            host.map(|h| format!(" on {h}")).unwrap_or_default(),
            model.map(|m| format!(" [model: {m}]")).unwrap_or_default(),
            if p.truthy("noParent") {
                ", without a parent"
            } else {
                ""
            },
            one_line(description, 200),
            bounds.join(", "),
        ))
    }

    /// Write one stream-json user line to an agent; the offset is the log end
    /// before it.
    pub async fn write_message(&self, meta: &Meta, message: &str) -> Result<u64, String> {
        let line = json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": message}]}}).to_string();
        let r = bs(
            &["send", "-s", &meta.babysit_id, "--json", "--", &line],
            BsOpts::host(meta.host.as_deref()).timeout(30_000),
        )
        .await;
        if r.code != 0 {
            let message = r.message();
            return Err(if message.is_empty() {
                format!("babysit send exited {}", r.code)
            } else {
                message
            });
        }
        Ok(serde_json::from_str::<Value>(&r.stdout)
            .ok()
            .and_then(|v| v["offset"].as_u64())
            .unwrap_or(0))
    }

    /// The agent accepted its first task: its init and the replayed message
    /// are in its log, with the babysit plugin loaded. A session that ends
    /// first, or an agent without the plugin (it could not enforce its
    /// limits), fails.
    async fn startup_check(
        &self,
        meta: &Meta,
        cancel: Option<&Cancel>,
    ) -> Result<Option<String>, String> {
        let deadline = now_ms() + STARTUP_WAIT_MS;
        while now_ms() < deadline {
            let log = self.agent_log(meta, cancel).await?;
            if log.init_seen {
                let loaded = log.mcp_servers.keys().any(|n| n.contains("babysit"))
                    || log.plugins.iter().any(|n| n.contains("babysit"));
                if !loaded {
                    let on = meta
                        .host
                        .as_deref()
                        .map(|h| format!(" on {h}"))
                        .unwrap_or_default();
                    let there = if meta.host.is_some() { " there" } else { "" };
                    return Err(format!(
                        "the agent's Claude Code{on} has no babysit plugin, so it cannot enforce its limits; run `babysit plugin install claude`{there}."
                    ));
                }
                if log.last_message_offset.is_some() || !log.results.is_empty() {
                    return Ok(log.model.clone());
                }
            }
            let (session, _) = self.status(meta, cancel).await;
            if let Some(session) = session.filter(|s| !s.is_running()) {
                let output = if !log.other_lines.is_empty() {
                    log.other_lines[log.other_lines.len().saturating_sub(8)..].join("\n")
                } else if !log.last_text.is_empty() {
                    log.last_text.clone()
                } else {
                    "(no output)".into()
                };
                return Err(format!(
                    "the agent session ended ({}{}) before taking its task:\n{}{}",
                    session.effective_state(),
                    session
                        .exit_code
                        .map(|c| format!(", exit {c}"))
                        .unwrap_or_default(),
                    clip(&output, 2_000),
                    meta.host
                        .as_deref()
                        .map(|h| format!(
                            "\nA remote agent needs `claude` installed and logged in on {h}."
                        ))
                        .unwrap_or_default()
                ));
            }
            if sleep_unless_cancelled(POLL_MS, cancel).await {
                return Err("cancelled".into());
            }
        }
        Ok(None)
    }

    // -------------------------------------------------------------------------
    // waiting
    // -------------------------------------------------------------------------

    async fn process_output(meta: &Meta, selection: Option<&Selection>) -> String {
        let lines = selection
            .and_then(|s| s.lines)
            .unwrap_or(30.0)
            .clamp(1.0, 200.0) as i64;
        let lines = lines.to_string();
        let mut args = vec!["log", "-s", &meta.babysit_id, "--tail", &lines];
        let pattern = selection
            .and_then(|s| s.pattern.clone())
            .filter(|p| !p.is_empty());
        if let Some(pattern) = &pattern {
            args.extend(["--grep", pattern]);
        }
        let r = bs(
            &args,
            BsOpts::host(meta.host.as_deref())
                .timeout(30_000)
                .max_stdout(200_000),
        )
        .await;
        if r.code != 0 {
            return format!("\n(output unavailable: {})", r.message());
        }
        let body = clip(
            r.stdout.trim_end(),
            selection
                .and_then(|s| s.max_bytes)
                .unwrap_or(INLINE_MAX_BYTES),
        );
        if body.is_empty() {
            return "\n(no output)".into();
        }
        let label = match &pattern {
            Some(pattern) => format!("latest matches /{pattern}/"),
            None => "output (tail)".into(),
        };
        format!("\n--- {label} ---\n{body}")
    }

    /// Mark a process's end as reported; true for the one reporter.
    pub fn claim_process_end(&self, meta: &Meta) -> bool {
        let claimed = claim_once(self.dir(), &format!("exit-{}", meta.id));
        update_meta(self.dir(), &meta.id, |current| current.notified = true);
        claimed
    }

    pub fn process_end_text(meta: &Meta, session: &BsSession, output: &str) -> (bool, String) {
        let state = session.effective_state();
        let ok = state == "exited" && session.exit_code == Some(0);
        let started = session.started_at.as_deref().and_then(parse_time_ms);
        let ended = session.last_change.as_deref().and_then(parse_time_ms);
        let runtime = match (started, ended) {
            (Some(a), Some(b)) => format!(" after {}", fmt_duration(b - a)),
            _ => String::new(),
        };
        let what = meta
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(|d| format!(" ({})", one_line(d, 80)))
            .unwrap_or_default();
        let how = if state == "dead" {
            "worker-dead: the babysit supervisor disappeared without an exit status".to_string()
        } else if state == "killed" {
            "was killed".into()
        } else if ok {
            "completed successfully".into()
        } else {
            format!(
                "exited with code {}{}",
                session
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                session
                    .note
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            )
        };
        (
            ok,
            format!(
                "Process {}{what} {how}{runtime}.\nLog: {}{output}",
                meta.id,
                Self::log_command(meta)
            ),
        )
    }

    pub async fn wait_process(
        &self,
        meta: &Meta,
        limit_ms: Option<i64>,
        cancel: Option<&Cancel>,
        expect: Option<&str>,
        selection: Option<&Selection>,
    ) -> WaitOutcome {
        if let Some(expect) = expect.filter(|e| !e.is_empty()) {
            let timeout = match limit_ms {
                None => "0".to_string(),
                Some(ms) => format!("{}ms", ms.max(1)),
            };
            let r = bs(
                &[
                    "expect",
                    "-s",
                    &meta.babysit_id,
                    "--timeout",
                    &timeout,
                    "--json",
                    "--",
                    expect,
                ],
                BsOpts::host(meta.host.as_deref()).cancel(cancel),
            )
            .await;
            if cancel.is_some_and(Cancel::is_cancelled) {
                return WaitOutcome::interrupted(&meta.id);
            }
            if r.code == 0 {
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Matched,
                    ok: true,
                    text: format!(
                        "Process {}: /{expect}/ appeared.\nLog: {}{}",
                        meta.id,
                        Self::log_command(meta),
                        Self::process_output(
                            meta,
                            Some(&Selection {
                                lines: Some(10.0),
                                ..Selection::default()
                            })
                        )
                        .await
                    ),
                };
            }
            if r.code == 124 {
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Timeout,
                    ok: false,
                    text: format!(
                        "Process {}: /{expect}/ did not appear within the timeout; it keeps running.",
                        meta.id
                    ),
                };
            }
        }
        let deadline = limit_ms.map(|ms| now_ms() + ms);
        loop {
            let (session, error) = self.status(meta, cancel).await;
            if cancel.is_some_and(Cancel::is_cancelled) {
                return WaitOutcome::interrupted(&meta.id);
            }
            if let Some(session) = session.as_ref().filter(|s| !s.is_running()) {
                self.claim_process_end(meta);
                let output = Self::process_output(meta, selection).await;
                let (ok, text) = Self::process_end_text(meta, session, &output);
                let suffix = expect
                    .filter(|e| !e.is_empty())
                    .map(|e| format!("\n(/{e}/ did not appear before it ended.)"))
                    .unwrap_or_default();
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Exited,
                    ok,
                    text: format!("{text}{suffix}"),
                };
            }
            if deadline.is_some_and(|d| now_ms() >= d) {
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Timeout,
                    ok: false,
                    text: format!(
                        "Process {} is still running{}.\nLog: {}",
                        meta.id,
                        error
                            .map(|e| format!(" (status unknown: {e})"))
                            .unwrap_or_default(),
                        Self::log_command(meta)
                    ),
                };
            }
            let pause = deadline.map_or(POLL_MS * 2, |d| (POLL_MS * 2).min((d - now_ms()).max(50)));
            if sleep_unless_cancelled(pause, cancel).await {
                return WaitOutcome::interrupted(&meta.id);
            }
        }
    }

    /// Collect `task` for `meta` once: charge usage, clear the debt.
    fn collect(&self, meta: &Meta, log: &AgentLog, task: &TaskEnd) -> UsageTotals {
        claim_once(self.dir(), &format!("settle-{}-{}", meta.id, task.end));
        let charged = self.charge_usage(meta, log);
        let offset = meta.prompt_offset;
        update_meta(self.dir(), &meta.id, |current| {
            if current.prompt_offset == offset {
                current.owed = false;
            }
        });
        charged
    }

    pub async fn wait_task(
        &self,
        meta: &Meta,
        limit_ms: Option<i64>,
        cancel: Option<&Cancel>,
    ) -> WaitOutcome {
        let deadline = limit_ms.map(|ms| now_ms() + ms);
        let offset = meta.prompt_offset.unwrap_or(0);
        loop {
            let log = match self.agent_log(meta, cancel).await {
                Ok(log) => log,
                Err(error) => {
                    if cancel.is_some_and(Cancel::is_cancelled) {
                        return WaitOutcome::interrupted(&meta.id);
                    }
                    return WaitOutcome {
                        id: meta.id.clone(),
                        kind: WaitKind::Timeout,
                        ok: false,
                        text: format!("Cannot read {}'s log: {error}", meta.id),
                    };
                }
            };
            if let Some(task) = log.settled_after(offset) {
                let charged = self.collect(meta, &log, task);
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Done,
                    ok: task.ok,
                    text: Self::answer_text(meta, task, Some(&charged)),
                };
            }
            let (session, _) = self.status(meta, cancel).await;
            if cancel.is_some_and(Cancel::is_cancelled) {
                return WaitOutcome::interrupted(&meta.id);
            }
            if let Some(session) = session.filter(|s| !s.is_running()) {
                if let Ok(again) = self.agent_log(meta, None).await
                    && let Some(task) = again.settled_after(offset)
                {
                    let charged = self.collect(meta, &again, task);
                    return WaitOutcome {
                        id: meta.id.clone(),
                        kind: WaitKind::Done,
                        ok: task.ok,
                        text: Self::answer_text(meta, task, Some(&charged)),
                    };
                }
                self.charge_usage(meta, &log);
                update_meta(self.dir(), &meta.id, |current| current.owed = false);
                claim_once(self.dir(), &format!("ended-{}", meta.id));
                let diag = if !log.last_text.trim().is_empty() {
                    log.last_text.trim().to_string()
                } else if !log.other_lines.is_empty() {
                    log.other_lines[log.other_lines.len().saturating_sub(8)..].join("\n")
                } else {
                    "(no output; inspect the full log)".into()
                };
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Exited,
                    ok: false,
                    text: format!(
                        "Agent {} ended ({}{}) before answering.\n{}\nLog: {}",
                        meta.id,
                        session.effective_state(),
                        session
                            .exit_code
                            .map(|c| format!(", exit {c}"))
                            .unwrap_or_default(),
                        clip(&diag, ANSWER_MAX_BYTES),
                        Self::log_command(meta)
                    ),
                };
            }
            if deadline.is_some_and(|d| now_ms() >= d) {
                let state = if log.busy() {
                    "busy"
                } else if log.parked() {
                    "waiting on a background process"
                } else {
                    "starting"
                };
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Timeout,
                    ok: false,
                    text: format!("Agent {} is still working on the task ({state}).", meta.id),
                };
            }
            let pause = deadline.map_or(POLL_MS * 2, |d| (POLL_MS * 2).min((d - now_ms()).max(50)));
            if sleep_unless_cancelled(pause, cancel).await {
                return WaitOutcome::interrupted(&meta.id);
            }
        }
    }

    pub async fn wait_latest(
        &self,
        meta: &Meta,
        limit_ms: Option<i64>,
        cancel: Option<&Cancel>,
    ) -> WaitOutcome {
        if meta.owed {
            return self.wait_task(meta, limit_ms, cancel).await;
        }
        let log = match self.agent_log(meta, cancel).await {
            Ok(log) => log,
            Err(error) => {
                return WaitOutcome {
                    id: meta.id.clone(),
                    kind: WaitKind::Timeout,
                    ok: false,
                    text: error,
                };
            }
        };
        let latest = log.latest_settled();
        if let Some(latest) = latest
            && !log.busy()
            && !log.parked()
        {
            return WaitOutcome {
                id: meta.id.clone(),
                kind: WaitKind::Done,
                ok: latest.ok,
                text: format!(
                    "--- latest answer ({}) ---\n{}",
                    Self::latest_label(latest),
                    Self::answer_text(meta, latest, None)
                ),
            };
        }
        let mut from = meta.clone();
        from.prompt_offset = Some(latest.map_or(0, |l| l.end));
        let outcome = self.wait_task(&from, limit_ms, cancel).await;
        if outcome.kind != WaitKind::Done {
            return outcome;
        }
        match self.agent_log(meta, None).await {
            Ok(log) => match log.latest_settled() {
                Some(settled) => WaitOutcome {
                    text: format!(
                        "--- latest answer ({}) ---\n{}",
                        Self::latest_label(settled),
                        outcome.text
                    ),
                    ..outcome
                },
                None => outcome,
            },
            Err(_) => outcome,
        }
    }

    // -------------------------------------------------------------------------
    // babysit_check
    // -------------------------------------------------------------------------

    pub async fn check(self: &Arc<Self>, params: &Value, cancel: Option<&Cancel>) -> ToolResult {
        let p = Params(params);
        let max_bytes = p.f64("maxBytes").map_or(TAIL_MAX_BYTES, |v| v as usize);
        if let Some(scope) = p.str("scope").filter(|s| *s == "agents" || *s == "hosts") {
            if p.0.get("id").is_some() || p.0.get("host").is_some() {
                return err(format!(
                    "`scope: \"{scope}\"` lists every host; it takes no `id` or `host`."
                ));
            }
            return if scope == "agents" {
                Self::list_agents(max_bytes, cancel).await
            } else {
                Self::list_hosts(max_bytes, cancel).await
            };
        }
        if !p.truthy("id") && p.0.get("host").is_some() {
            return err("`host` addresses one session: pass `id` with it.");
        }
        if !p.truthy("id") {
            return self.list_tracked(p, max_bytes, cancel).await;
        }
        let meta = match self
            .resolve(&p.text("id").unwrap_or_default(), p.str("host"))
            .await
        {
            Ok(meta) => meta,
            Err(error) => return err(error),
        };
        let (session, error) = self.status(&meta, cancel).await;
        let Some(session) = session else {
            return err(format!(
                "Status unknown for {}: {}",
                meta.id,
                error.unwrap_or_default()
            ));
        };
        let state = session.effective_state().to_string();
        let lines = p.f64("lines").map_or(30.0, f64::floor).clamp(1.0, 200.0) as i64;
        let lines_text = lines.to_string();
        let header = format!(
            "[{}{}{}] state={state}{}{}{}\nlog: {}",
            meta.kind,
            meta.host
                .as_deref()
                .map(|h| format!(" host={h}"))
                .unwrap_or_default(),
            if meta.reference { " reference" } else { "" },
            session
                .exit_code
                .map(|c| format!(" exit_code={c}"))
                .unwrap_or_default(),
            session
                .note
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(|n| format!(" ⚑ {n}"))
                .unwrap_or_default(),
            meta.description
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!("\ndescription: {}", one_line(d, 200)))
                .unwrap_or_default(),
            Self::log_command(&meta)
        );
        let host = meta.host.as_deref();
        if p.0.get("pattern").is_some() {
            if p.truthy("screen") {
                return err("`pattern` and `screen` are mutually exclusive.");
            }
            let pattern = p.text("pattern").unwrap_or_default();
            if pattern.is_empty() {
                return err("`pattern` must not be empty.");
            }
            let r = bs(
                &[
                    "log",
                    "-s",
                    &meta.babysit_id,
                    "--grep",
                    &pattern,
                    "--tail",
                    &lines_text,
                ],
                BsOpts::host(host).cancel(cancel).max_stdout(200_000),
            )
            .await;
            if r.code != 0 {
                let message = r.message();
                return err(if message.is_empty() {
                    "log search failed".into()
                } else {
                    message
                });
            }
            let body = if r.stdout.trim().is_empty() {
                format!("(no output matching /{pattern}/)")
            } else {
                format!(
                    "--- latest matches /{pattern}/ ---\n{}",
                    r.stdout.trim_end()
                )
            };
            return ok(clip(&format!("{header}\n{body}"), max_bytes));
        }
        if meta.is_process() {
            if p.truthy("screen") {
                let r = bs(
                    &["screenshot", "-s", &meta.babysit_id, "--trim"],
                    BsOpts::host(host).cancel(cancel),
                )
                .await;
                if r.code != 0 {
                    let message = r.message();
                    return err(if message.is_empty() {
                        "Screenshot unavailable".into()
                    } else {
                        message
                    });
                }
                let screen = r.stdout.trim_end();
                return ok(clip(
                    &format!(
                        "{header}\n--- screen ---\n{}",
                        if screen.is_empty() {
                            "(blank screen)"
                        } else {
                            screen
                        }
                    ),
                    max_bytes,
                ));
            }
            let r = bs(
                &["log", "-s", &meta.babysit_id, "--tail", &lines_text],
                BsOpts::host(host).cancel(cancel).max_stdout(200_000),
            )
            .await;
            if r.code != 0 {
                let message = r.message();
                return err(if message.is_empty() {
                    "Log unavailable".into()
                } else {
                    message
                });
            }
            let body = if r.stdout.trim().is_empty() {
                "(no output yet)".to_string()
            } else {
                format!("--- recent output ---\n{}", r.stdout.trim_end())
            };
            return ok(clip(&format!("{header}\n{body}"), max_bytes));
        }
        let log = match self.agent_log(&meta, cancel).await {
            Ok(log) => log,
            Err(error) => return err(error),
        };
        let window_start = if meta.reference && !meta.owed {
            log.offset
        } else {
            meta.prompt_offset.unwrap_or(0)
        };
        let calls = log.tool_calls_since(window_start);
        let n_tools = p.f64("tools").unwrap_or(8.0).floor().clamp(1.0, 50.0) as usize;
        let settled = log.settled_after(window_start);
        let activity = if state != "running" {
            ""
        } else if log.busy() {
            " · working"
        } else if log.parked() {
            " · waiting-on-background-process"
        } else {
            " · idle (follow-up via babysit_send, or babysit_kill)"
        };
        let usage = log.cumulative_usage();
        let mut parts = vec![format!(
            "{}\nmodel={} tools={} usage={}",
            header.replacen(
                &format!("state={state}"),
                &format!("state={state}{activity}"),
                1
            ),
            log.model
                .clone()
                .or_else(|| meta.model.clone())
                .unwrap_or_else(|| "?".into()),
            calls.len(),
            format_usage(&usage)
        )];
        if !calls.is_empty() {
            let shown = &calls[calls.len().saturating_sub(n_tools)..];
            parts.push(format!(
                "--- recent tool calls{} ---\n{}",
                if calls.len() > shown.len() {
                    format!(" (+{} earlier)", calls.len() - shown.len())
                } else {
                    String::new()
                },
                shown
                    .iter()
                    .map(|c| format!("  {}", c.summary))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
        if meta.owed && settled.is_none() {
            parts.push(if !log.last_text.trim().is_empty() && log.busy() {
                format!("--- latest text ---\n{}", clip(log.last_text.trim(), 4_000))
            } else {
                "(working… no answer yet)".into()
            });
        }
        parts.push(match log.latest_settled() {
            Some(latest) => format!(
                "--- latest answer ({}) ---\n{}",
                Self::latest_label(latest),
                Self::answer_text(&meta, latest, None)
            ),
            None => "(no settled task in its log yet)".into(),
        });
        ok(clip(&parts.join("\n"), max_bytes))
    }

    pub(crate) async fn list_rows(
        metas: &[Meta],
        cancel: Option<&Cancel>,
    ) -> (HashMap<(String, String), BsSession>, HashSet<String>) {
        let hosts: Vec<String> = metas
            .iter()
            .map(|m| m.host_or_local().to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut tasks = Vec::new();
        for host in hosts {
            let cancel = cancel.cloned();
            tasks.push(tokio::spawn(async move {
                let listed = list_sessions(&host, cancel.as_ref()).await;
                (host, listed)
            }));
        }
        let mut rows = HashMap::new();
        let mut failed = HashSet::new();
        for task in tasks {
            if let Ok((host, (sessions, error))) = task.await {
                if error.is_some() {
                    failed.insert(host.clone());
                }
                for session in sessions {
                    rows.insert((host.clone(), session.id.clone()), session);
                }
            }
        }
        (rows, failed)
    }

    async fn list_tracked(
        &self,
        p: Params<'_>,
        max_bytes: usize,
        cancel: Option<&Cancel>,
    ) -> ToolResult {
        let metas = all_meta(self.dir());
        let usage = usage_totals(Some(self.dir()));
        let usage_line = if usage.cost > 0.0 || usage.input > 0.0 {
            format!(
                "\nUsage of agents charged to this session: {}",
                format_usage(&usage)
            )
        } else {
            String::new()
        };
        if metas.is_empty() {
            return ok(format!("No babysit sessions.{usage_line}"));
        }
        let (rows, errors) = Self::list_rows(&metas, cancel).await;
        let state_filter = p.str("state").unwrap_or("running");
        let kind_filter = p.str("kind").unwrap_or("all");
        let mut lines = Vec::new();
        let mut hidden = 0;
        for meta in &metas {
            let host = meta.host_or_local().to_string();
            let row = rows.get(&(host.clone(), meta.babysit_id.clone()));
            let state = match row {
                Some(row) => row.effective_state().to_string(),
                None if errors.contains(&host) => "unknown".into(),
                None => "gone".into(),
            };
            let running = state == "running" || state == "unknown";
            let state_ok = match state_filter {
                "all" => true,
                "running" => running,
                _ => !running,
            };
            if !(state_ok && (kind_filter == "all" || kind_filter == meta.kind)) {
                hidden += 1;
                continue;
            }
            let what = one_line(
                meta.description
                    .as_deref()
                    .or(meta.command.as_deref())
                    .or(meta.task.as_deref())
                    .unwrap_or_default(),
                60,
            );
            lines.push(format!(
                "{}  [{}{}{}] {state}{}{}",
                meta.id,
                meta.kind,
                meta.host
                    .as_deref()
                    .map(|h| format!(" host={h}"))
                    .unwrap_or_default(),
                if meta.reference { " reference" } else { "" },
                row.and_then(|r| r.exit_code)
                    .map(|c| format!(" exit={c}"))
                    .unwrap_or_default(),
                if what.is_empty() {
                    String::new()
                } else {
                    format!("  — {what}")
                }
            ));
        }
        let suffix = if hidden > 0 {
            format!(
                "\n… {hidden} session(s) hidden; use state: \"all\" or kind: \"all\" to widen the list."
            )
        } else {
            String::new()
        };
        if lines.is_empty() {
            return ok(format!(
                "No {state_filter} babysit sessions.{suffix}{usage_line}"
            ));
        }
        ok(clip(
            &format!("{}{suffix}{usage_line}", lines.join("\n")),
            max_bytes,
        ))
    }

    async fn list_agents(max_bytes: usize, cancel: Option<&Cancel>) -> ToolResult {
        let r = bs(
            &[
                "list",
                "--json",
                "--all-hosts",
                "--recent",
                "1m",
                "--cmd-max",
                "300",
            ],
            BsOpts::default()
                .cancel(cancel)
                .timeout(60_000)
                .max_stdout(50_000_000),
        )
        .await;
        let Ok(rows) = serde_json::from_str::<Vec<BsSession>>(&r.stdout) else {
            return err(format!(
                "Cannot list agent sessions: {}",
                super::bs::prefix(&r.message(), 500)
            ));
        };
        let agents: Vec<&BsSession> = rows
            .iter()
            .filter(|row| {
                row.is_running()
                    && (is_claude_agent_command(row.cmd.as_deref())
                        || is_pi_agent_command(row.cmd.as_deref()))
            })
            .collect();
        if agents.is_empty() {
            return ok("No running agent sessions on any host.");
        }
        let lines: Vec<String> = agents
            .iter()
            .map(|row| {
                let kind = if is_claude_agent_command(row.cmd.as_deref()) {
                    "claude"
                } else {
                    "pi (read-only here)"
                };
                format!(
                    "{}  {}  [{kind}] {}{}{}",
                    row.host.as_deref().unwrap_or("local"),
                    row.id,
                    row.activity.as_deref().unwrap_or("running"),
                    row.parent
                        .as_deref()
                        .map(|p| format!(" parent={p}"))
                        .unwrap_or_default(),
                    row.title
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .map(|t| format!("  — {}", one_line(t, 80)))
                        .unwrap_or_default()
                )
            })
            .collect();
        let offline = r.stderr.matches("offline").count();
        ok(clip(
            &format!(
                "{}{}\nAddress one with babysit_check / babysit_send / babysit_wait {{ id: <babysit id>, host }}.",
                lines.join("\n"),
                if offline > 0 {
                    format!("\n({offline} host(s) offline)")
                } else {
                    String::new()
                }
            ),
            max_bytes,
        ))
    }

    async fn list_hosts(max_bytes: usize, cancel: Option<&Cancel>) -> ToolResult {
        let r = bs(
            &["hosts", "--json", "--usage", "--include-self"],
            BsOpts::default().cancel(cancel).timeout(60_000),
        )
        .await;
        let Ok(rows) = serde_json::from_str::<Vec<Value>>(&r.stdout) else {
            return err(format!(
                "Cannot list hosts: {}",
                super::bs::prefix(&r.message(), 500)
            ));
        };
        let gib = |bytes: &Value| match bytes.as_f64() {
            Some(b) => format!("{:.1}G", b / 1024f64.powi(3)),
            None => "?".into(),
        };
        let shown = |v: &Value| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let truthy = |v: &Value| Params(&json!({ "v": v })).truthy("v");
        let lines: Vec<String> = rows
            .iter()
            .map(|row| {
                let usage = &row["usage"];
                let mut parts = Vec::new();
                if truthy(&usage["cpus"]) || truthy(&usage["cpu_count"]) {
                    let cpus = if usage["cpus"].is_null() {
                        &usage["cpu_count"]
                    } else {
                        &usage["cpus"]
                    };
                    parts.push(format!("cpus {}", shown(cpus)));
                }
                if !usage["load1"].is_null() || !usage["load"].is_null() {
                    let load = if usage["load1"].is_null() {
                        &usage["load"]
                    } else {
                        &usage["load1"]
                    };
                    parts.push(format!("load {}", shown(load)));
                }
                if !usage["memory_available"].is_null() || !usage["mem_available"].is_null() {
                    let mem = if usage["memory_available"].is_null() {
                        &usage["mem_available"]
                    } else {
                        &usage["memory_available"]
                    };
                    parts.push(format!("mem free {}", gib(mem)));
                }
                if !usage["disk_available"].is_null() {
                    parts.push(format!("disk free {}", gib(&usage["disk_available"])));
                }
                let status = if truthy(&row["self"]) {
                    "this machine"
                } else if truthy(&row["reachable"]) {
                    "online"
                } else {
                    "offline"
                };
                let detail = if !parts.is_empty() {
                    format!("\n    {}", parts.join(", "))
                } else if truthy(usage) {
                    format!("\n    {}", one_line(&usage.to_string(), 300))
                } else {
                    String::new()
                };
                format!(
                    "{}{} [{status}]{}{detail}",
                    shown(&row["host"]),
                    if truthy(&row["label"]) {
                        format!(" ({})", shown(&row["label"]))
                    } else {
                        String::new()
                    },
                    if truthy(&row["description"]) {
                        format!(" — {}", shown(&row["description"]))
                    } else {
                        String::new()
                    },
                )
            })
            .collect();
        ok(clip(&lines.join("\n"), max_bytes))
    }

    // -------------------------------------------------------------------------
    // babysit_send
    // -------------------------------------------------------------------------

    pub async fn send(self: &Arc<Self>, params: &Value, cancel: Option<&Cancel>) -> ToolResult {
        let p = Params(params);
        let meta = match self
            .resolve(&p.text("id").unwrap_or_default(), p.str("host"))
            .await
        {
            Ok(meta) => meta,
            Err(error) => return err(error),
        };
        let (session, error) = self.status(&meta, cancel).await;
        match &session {
            Some(s) if s.is_running() => {}
            _ => {
                return err(format!(
                    "Session {} is not running ({}).",
                    meta.id,
                    session
                        .as_ref()
                        .map(|s| s.effective_state().to_string())
                        .or(error)
                        .unwrap_or_default()
                ));
            }
        }
        let host = meta.host.as_deref();
        let keys = p.strings("keys").unwrap_or_default();
        if meta.is_process() {
            if !p.truthy("text") && keys.is_empty() {
                return err("Provide `text` or `keys`.");
            }
            if !keys.is_empty() {
                let mut args = vec![
                    "key".to_string(),
                    "-s".into(),
                    meta.babysit_id.clone(),
                    "--".into(),
                ];
                args.extend(keys.iter().cloned());
                let r = bs(&args, BsOpts::host(host)).await;
                if r.code != 0 {
                    return err(if r.stderr.is_empty() {
                        "key send failed".to_string()
                    } else {
                        r.stderr
                    });
                }
            }
            if let Some(text) = p.text("text") {
                let mut args = vec!["send".to_string(), "-s".into(), meta.babysit_id.clone()];
                if p.truthy("noNewline") {
                    args.push("--no-newline".into());
                }
                args.extend(["--".into(), text]);
                let r = bs(&args, BsOpts::host(host)).await;
                if r.code != 0 {
                    return err(if r.stderr.is_empty() {
                        "send failed".to_string()
                    } else {
                        r.stderr
                    });
                }
            }
            return ok(format!(
                "Sent to {}. Read the reaction with babysit_check {{ description: \"Inspect the response to input\", id: \"{}\"{} }} — don't expect the echo of your own input.",
                meta.id,
                meta.id,
                if keys.is_empty() {
                    ""
                } else {
                    ", screen: true"
                }
            ));
        }
        if !keys.is_empty() {
            if p.truthy("text") || !keys.iter().all(|k| k == "Esc" || k == "C-c") {
                return err(
                    "For an agent, `keys` takes only [\"Esc\"] (interrupt its running turn), without `text`.",
                );
            }
            return match self.interrupt(&meta).await {
                Err(error) => err(format!("Interrupt failed: {error}")),
                Ok(()) => ok(format!(
                    "Interrupt sent to {}: its running turn ends (the task is not finished; a message resumes it).",
                    meta.id
                )),
            };
        }
        if !p.truthy("text") {
            return err("Provide `text` (steering or follow-up task).");
        }
        let text = p.text("text").unwrap_or_default();
        let log = match self.agent_log(&meta, cancel).await {
            Ok(log) => log,
            Err(error) => return err(error),
        };
        let mode = match resolve_send_mode(
            p.str("mode").unwrap_or("auto"),
            log.busy(),
            log.parked(),
        ) {
            Ok(mode) => mode,
            Err(SendModeError::Busy) => {
                return err(format!(
                    "Agent {} is working on a task; use mode \"steer\" or wait for the current task to settle before starting another task.",
                    meta.id
                ));
            }
            Err(SendModeError::Unsettled) => {
                return err(format!(
                    "Agent {} has not settled its current task (it waits for a background process); wait for completion before starting another task.",
                    meta.id
                ));
            }
        };
        let sender = sender_line(&self.sender_identity().await);
        let note = if mode == SendMode::Task && !meta.reference {
            time_note(meta.deadline_at, meta.timeout_ms, now_ms())
        } else {
            None
        };
        let message = format!(
            "{sender}\n\n{text}{}",
            note.map(|n| format!("\n\n{n}")).unwrap_or_default()
        );
        let sent = match self.write_message(&meta, &message).await {
            Ok(offset) => offset,
            Err(error) => return err(error),
        };
        let own_task_done = !meta.owed
            || log
                .latest_settled()
                .is_some_and(|s| s.end > meta.prompt_offset.unwrap_or(0));
        if mode == SendMode::Task || meta.reference || own_task_done {
            update_meta(self.dir(), &meta.id, |current| {
                current.task = Some(text.clone());
                current.prompt_offset = Some(sent);
                current.owed = true;
            });
        }
        ok(if meta.reference {
            format!(
                "Message {} to {} — you are told when it settles; read its answer with babysit_wait if you need it.",
                if mode == SendMode::Steer {
                    "sent as steering (the agent is busy)"
                } else {
                    "sent"
                },
                meta.id
            )
        } else if mode == SendMode::Steer {
            format!("Steering sent to {} (it joins the running task).", meta.id)
        } else {
            format!(
                "New task started on {} — you are told when it settles; read its answer with babysit_wait if you need it.",
                meta.id
            )
        })
    }

    /// Interrupt an agent's running turn (the stream-json control request).
    pub async fn interrupt(&self, meta: &Meta) -> Result<(), String> {
        let line = json!({"type": "control_request", "request_id": format!("interrupt-{}", now_ms()), "request": {"subtype": "interrupt"}}).to_string();
        let r = bs(
            &["send", "-s", &meta.babysit_id, "--", &line],
            BsOpts::host(meta.host.as_deref()),
        )
        .await;
        if r.code == 0 {
            Ok(())
        } else {
            Err(r.message())
        }
    }

    // -------------------------------------------------------------------------
    // babysit_wait
    // -------------------------------------------------------------------------

    async fn wait_one(
        self: Arc<Self>,
        meta: Meta,
        latest: bool,
        expect: Option<String>,
        limit_ms: Option<i64>,
        cancel: Option<Cancel>,
    ) -> WaitOutcome {
        let cancel = cancel.as_ref();
        if meta.is_agent() {
            if latest {
                self.wait_latest(&meta, limit_ms, cancel).await
            } else {
                self.wait_task(&meta, limit_ms, cancel).await
            }
        } else {
            self.wait_process(&meta, limit_ms, cancel, expect.as_deref(), None)
                .await
        }
    }

    pub async fn wait(self: &Arc<Self>, params: &Value, cancel: Option<&Cancel>) -> ToolResult {
        let p = Params(params);
        let requested: Vec<String> = match p.strings("ids").filter(|ids| !ids.is_empty()) {
            Some(ids) => ids,
            None => p
                .truthy("id")
                .then(|| p.text("id").unwrap_or_default())
                .into_iter()
                .collect(),
        };
        if requested.is_empty() {
            return err("Provide `id` or a non-empty `ids` array.");
        }
        if requested.len() > MAX_MULTI_WAIT {
            return err(format!(
                "Multi-wait supports at most {MAX_MULTI_WAIT} sessions."
            ));
        }
        if requested.iter().collect::<HashSet<_>>().len() != requested.len() {
            return err("Multi-wait session ids must be unique.");
        }
        let mut limit_ms = None;
        if let Some(timeout) = p.text("timeout")
            && timeout.trim().to_lowercase() != "none"
        {
            match parse_duration_ms(Some(&timeout)) {
                Some(ms) => limit_ms = Some(ms),
                None => {
                    return err(
                        "Invalid timeout: use a duration such as \"5m\", \"0s\", or \"none\".",
                    );
                }
            }
        }
        let mut metas = Vec::new();
        for id in &requested {
            match self.resolve(id, p.str("host")).await {
                Ok(meta) => metas.push(meta),
                Err(error) => return err(error),
            }
        }
        let expect = p.text("expect").filter(|e| !e.is_empty());
        if expect.is_some() && metas.iter().any(|m| !m.is_process()) {
            return err("`expect` applies to processes only.");
        }
        let latest = p.truthy("latest");
        if latest && metas.iter().any(|m| !m.is_agent()) {
            return err("`latest` applies to agents only.");
        }
        let cap = p.f64("maxBytes").map_or(INLINE_MAX_BYTES, |v| v as usize);
        if metas.len() == 1 {
            let meta = metas.remove(0);
            let id = meta.id.clone();
            let outcome = self
                .clone()
                .wait_one(meta, latest, expect, limit_ms, cancel.cloned())
                .await;
            if outcome.kind == WaitKind::Interrupted {
                return ok(format!(
                    "The wait for {id} was cancelled; it keeps running."
                ));
            }
            return result(outcome.text, !outcome.ok);
        }
        let group = cancel.map_or_else(Cancel::new, Cancel::child);
        let mut set = tokio::task::JoinSet::new();
        for (index, meta) in metas.iter().cloned().enumerate() {
            let tools = self.clone();
            let expect = expect.clone();
            let cancel = group.clone();
            set.spawn(async move {
                (
                    index,
                    tools
                        .wait_one(meta, latest, expect, limit_ms, Some(cancel))
                        .await,
                )
            });
        }
        let mut outcomes: BTreeMap<usize, WaitOutcome> = BTreeMap::new();
        if p.str("mode").unwrap_or("all") == "all" {
            while let Some(joined) = set.join_next().await {
                if let Ok((index, outcome)) = joined {
                    outcomes.insert(index, outcome);
                }
            }
            let all_ok = outcomes.values().all(|o| o.ok) && outcomes.len() == metas.len();
            let body = outcomes
                .values()
                .map(|o| format!("── {} [{}] ──\n{}", o.id, o.kind.as_str(), o.text))
                .collect::<Vec<_>>()
                .join("\n\n");
            return result(clip(&body, cap), !all_ok);
        }
        let mut first_index = None;
        if let Some(Ok((index, outcome))) = set.join_next().await {
            first_index = Some(index);
            outcomes.insert(index, outcome);
        }
        group.cancel();
        while let Some(joined) = set.join_next().await {
            if let Ok((index, outcome)) = joined {
                outcomes.insert(index, outcome);
            }
        }
        let Some(first) = first_index.and_then(|i| outcomes.get(&i)).cloned() else {
            return err("The wait failed.");
        };
        let also: Vec<&WaitOutcome> = outcomes
            .values()
            .filter(|o| o.id != first.id && matches!(o.kind, WaitKind::Done | WaitKind::Exited))
            .collect();
        let others: Vec<&str> = outcomes
            .values()
            .filter(|o| o.id != first.id && !matches!(o.kind, WaitKind::Done | WaitKind::Exited))
            .map(|o| o.id.as_str())
            .collect();
        let text = format!(
            "First to finish: {} [{}]{}{}\n\n{}{}",
            first.id,
            first.kind.as_str(),
            if also.is_empty() {
                String::new()
            } else {
                format!(
                    " — also finished: {}",
                    also.iter()
                        .map(|o| o.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            },
            if others.is_empty() {
                String::new()
            } else {
                format!(" — still waiting-able: {}", others.join(", "))
            },
            first.text,
            also.iter()
                .map(|o| format!("\n\n── {} [{}] ──\n{}", o.id, o.kind.as_str(), o.text))
                .collect::<String>()
        );
        let all_ok = first.ok && also.iter().all(|o| o.ok);
        result(clip(&text, cap), !all_ok)
    }

    // -------------------------------------------------------------------------
    // babysit_kill
    // -------------------------------------------------------------------------

    pub async fn kill(self: &Arc<Self>, params: &Value, cancel: Option<&Cancel>) -> ToolResult {
        let p = Params(params);
        let id = p.text("id").unwrap_or_default();
        let host_local = p.0.get("host").is_none() || p.str("host") == Some(LOCAL_HOST);
        if id == SELF_ID || (self.own_session_id.as_deref() == Some(id.as_str()) && host_local) {
            let _ = write_atomic(&self.dir().join("shutdown-request"), &now_ms().to_string());
            return ok(format!(
                "Ending {} once this reply is delivered.",
                self.own_session_id
                    .as_deref()
                    .map(|s| format!("babysit session {s}"))
                    .unwrap_or_else(|| "this Claude Code session".into())
            ));
        }
        let meta = match self.resolve(&id, p.str("host")).await {
            Ok(meta) => meta,
            Err(error) => return err(error),
        };
        update_meta(self.dir(), &meta.id, |current| current.suppressed = true);
        let r = bs(
            &["kill", "-s", &meta.babysit_id, "--json"],
            BsOpts::host(meta.host.as_deref()).cancel(cancel),
        )
        .await;
        let mut status = None;
        for _ in 0..20 {
            status = self.status(&meta, None).await.0;
            if status.as_ref().is_some_and(|s| !s.is_running()) {
                break;
            }
            sleep_unless_cancelled(200, None).await;
        }
        let Some(status) = status.filter(|s| !s.is_running()) else {
            update_meta(self.dir(), &meta.id, |current| current.suppressed = false);
            let message = r.message();
            return err(format!(
                "Kill of {} could not be confirmed: {}",
                meta.id,
                if message.is_empty() {
                    "still running".into()
                } else {
                    message
                }
            ));
        };
        if meta.is_process() {
            self.claim_process_end(&meta);
        } else {
            claim_once(self.dir(), &format!("ended-{}", meta.id));
            if let Ok(log) = self.agent_log(&meta, None).await {
                self.charge_usage(&meta, &log);
            }
            update_meta(self.dir(), &meta.id, |current| current.owed = false);
        }
        let state = status.effective_state();
        ok(if state == "dead" {
            format!(
                "{} has no live babysit worker (dead); nothing left to kill. It will not send a completion notification.",
                meta.id
            )
        } else {
            format!("Killed {} (confirmed {state}).", meta.id)
        })
    }

    // -------------------------------------------------------------------------
    // notifications (the poller)
    // -------------------------------------------------------------------------

    /// One poll: queue a notification for each process that ended and each
    /// agent whose owed task settled (or that ended), each once. Processes of
    /// a notification group are reported together once every member stopped.
    pub async fn poll(&self) -> usize {
        let metas: Vec<Meta> = all_meta(self.dir())
            .into_iter()
            .filter(|m| {
                if m.is_process() {
                    !m.notified && !m.suppressed && !m.waiting_inline
                } else {
                    m.owed
                }
            })
            .collect();
        if metas.is_empty() {
            return 0;
        }
        let (rows, failed) = Self::list_rows(&metas, None).await;
        let mut queued = 0;
        let mut ended: Vec<(Meta, BsSession)> = Vec::new();
        for meta in &metas {
            let host = meta.host_or_local().to_string();
            if failed.contains(&host) {
                continue;
            }
            let session = rows
                .get(&(host, meta.babysit_id.clone()))
                .cloned()
                .unwrap_or_else(|| BsSession::gone(&meta.babysit_id));
            let state = session.effective_state().to_string();
            if meta.is_process() {
                if state != "running" {
                    ended.push((meta.clone(), session));
                }
                continue;
            }
            let Ok(log) = self.agent_log(meta, None).await else {
                continue;
            };
            let what = meta
                .description
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!(" ({})", one_line(d, 80)))
                .unwrap_or_default();
            if let Some(task) = log.settled_after(meta.prompt_offset.unwrap_or(0)) {
                if claim_once(self.dir(), &format!("settle-{}-{}", meta.id, task.end)) {
                    let charged = self.charge_usage(meta, &log);
                    let summary = if task.interrupted {
                        "interrupted".to_string()
                    } else if task.ok {
                        one_line(
                            if task.text.trim().is_empty() {
                                "(no answer text)"
                            } else {
                                task.text.trim()
                            },
                            200,
                        )
                    } else {
                        format!("error ({}): {}", task.subtype, one_line(&task.text, 160))
                    };
                    queue_notification(
                        self.dir(),
                        &Notification {
                            kind: Some("subagent".into()),
                            created_at: now_ms(),
                            content: format!(
                                "An agent you started or messaged has settled:\n- {}{what}: {summary}{}\nRead its answer with babysit_wait {{ description, id: \"{}\" }} if you need it.",
                                meta.id,
                                if charged.cost > 0.0 {
                                    format!("\n  [usage charged: {}]", format_usage(&charged))
                                } else {
                                    String::new()
                                },
                                meta.id
                            ),
                        },
                    );
                    queued += 1;
                }
                let offset = meta.prompt_offset;
                update_meta(self.dir(), &meta.id, |current| {
                    if current.prompt_offset == offset {
                        current.owed = false;
                    }
                });
            } else if state != "running" {
                if claim_once(self.dir(), &format!("ended-{}", meta.id)) {
                    self.charge_usage(meta, &log);
                    queue_notification(
                        self.dir(),
                        &Notification {
                            kind: Some("subagent".into()),
                            created_at: now_ms(),
                            content: format!(
                                "Agent {}{what} ended ({state}{}) before answering. Inspect it with babysit_check {{ description, id: \"{}\" }}.",
                                meta.id,
                                session
                                    .exit_code
                                    .map(|c| format!(", exit {c}"))
                                    .unwrap_or_default(),
                                meta.id
                            ),
                        },
                    );
                    queued += 1;
                }
                update_meta(self.dir(), &meta.id, |current| current.owed = false);
            }
        }
        // Processes, grouped.
        let ended_ids: HashSet<String> = ended.iter().map(|(m, _)| m.id.clone()).collect();
        let pending_groups: HashSet<String> = all_meta(self.dir())
            .into_iter()
            .filter(|m| {
                m.is_process()
                    && m.notification_group.is_some()
                    && !m.notified
                    && !ended_ids.contains(&m.id)
            })
            .filter(|m| {
                rows.get(&(m.host_or_local().to_string(), m.babysit_id.clone()))
                    .is_none_or(BsSession::is_running)
            })
            .filter_map(|m| m.notification_group)
            .collect();
        let mut texts = Vec::new();
        for (meta, session) in &ended {
            if meta
                .notification_group
                .as_ref()
                .is_some_and(|g| pending_groups.contains(g))
            {
                continue;
            }
            if !self.claim_process_end(meta) {
                continue;
            }
            let output = Self::process_output(
                meta,
                Some(&Selection {
                    lines: Some(15.0),
                    max_bytes: Some(1_500),
                    ..Selection::default()
                }),
            )
            .await;
            texts.push(Self::process_end_text(meta, session, &output).1);
        }
        if !texts.is_empty() {
            queue_notification(
                self.dir(),
                &Notification {
                    kind: Some("process".into()),
                    created_at: now_ms(),
                    content: clip(&texts.join("\n\n"), 12_000),
                },
            );
            queued += 1;
        }
        queued
    }

    // -------------------------------------------------------------------------
    // quit cleanup
    // -------------------------------------------------------------------------

    /// pi-babysit's quit rule: processes this session started with no timeout
    /// (they would never end on their own) are terminated, with the sessions
    /// their commands started. Agents are not: they are bounded by their own
    /// limits.
    pub async fn quit_cleanup(&self) -> Vec<String> {
        let targets: Vec<Meta> = all_meta(self.dir())
            .into_iter()
            .filter(|m| m.is_process() && !m.reference && m.timeout_ms.is_none())
            .collect();
        let hosts: std::collections::BTreeSet<String> = targets
            .iter()
            .map(|m| m.host_or_local().to_string())
            .collect();
        let mut tasks = Vec::new();
        for host in hosts {
            let own: Vec<Meta> = targets
                .iter()
                .filter(|m| m.host_or_local() == host)
                .cloned()
                .collect();
            let dir = self.state_dir.clone();
            tasks.push(tokio::spawn(async move {
                let (sessions, _) = list_sessions(&host, None).await;
                let running: HashSet<&str> = sessions
                    .iter()
                    .filter(|s| s.is_running())
                    .map(|s| s.id.as_str())
                    .collect();
                let mut ids: Vec<String> = own
                    .iter()
                    .filter(|m| running.contains(m.babysit_id.as_str()))
                    .map(|m| m.babysit_id.clone())
                    .collect();
                // Sessions started by their commands (babysit records them as children).
                let mut grew = true;
                while grew {
                    grew = false;
                    for row in &sessions {
                        if let Some(parent) = &row.parent
                            && ids.contains(parent)
                            && !ids.contains(&row.id)
                            && running.contains(row.id.as_str())
                        {
                            ids.push(row.id.clone());
                            grew = true;
                        }
                    }
                }
                let mut kills = tokio::task::JoinSet::new();
                for id in ids {
                    let host = host.clone();
                    kills.spawn(async move {
                        let r = bs(
                            &["kill", "-s", &id, "--json"],
                            BsOpts::host(Some(&host)).timeout(8_000),
                        )
                        .await;
                        (r.code == 0).then_some(id)
                    });
                }
                let mut killed = Vec::new();
                while let Some(joined) = kills.join_next().await {
                    if let Ok(Some(id)) = joined {
                        killed.push(id);
                    }
                }
                for meta in &own {
                    update_meta(&dir, &meta.id, |current| current.suppressed = true);
                }
                killed
            }));
        }
        let mut killed = Vec::new();
        for task in tasks {
            if let Ok(ids) = task.await {
                killed.extend(ids);
            }
        }
        killed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_and_send_mode_rules() {
        assert_eq!(resolve_run_timeout(None, false, false).unwrap(), "60s");
        assert_eq!(resolve_run_timeout(None, true, true).unwrap(), "15m");
        assert_eq!(
            resolve_run_timeout(Some("none"), true, false).unwrap(),
            "none"
        );
        assert_eq!(
            resolve_run_timeout(Some(" 1.5M "), false, false).unwrap(),
            "1.5m"
        );
        assert_eq!(
            resolve_run_timeout(Some("90"), false, false).unwrap(),
            "90s"
        );
        assert!(resolve_run_timeout(Some("none"), false, true).is_err());
        assert!(resolve_run_timeout(Some("0s"), false, false).is_err());
        assert_eq!(resolve_send_mode("auto", false, false), Ok(SendMode::Task));
        assert_eq!(resolve_send_mode("auto", true, false), Ok(SendMode::Steer));
        assert_eq!(resolve_send_mode("auto", false, true), Ok(SendMode::Steer));
        assert_eq!(
            resolve_send_mode("task", true, false),
            Err(SendModeError::Busy)
        );
        assert_eq!(
            resolve_send_mode("task", false, true),
            Err(SendModeError::Unsettled)
        );
        assert_eq!(
            resolve_send_mode("steer", false, false),
            Ok(SendMode::Steer)
        );
    }

    #[test]
    fn sender_lines_match_the_stream_pattern() {
        let line = sender_line(&Sender {
            title: "lead \"x\"".into(),
            host: "ts://a".into(),
            session: None,
        });
        assert_eq!(
            line,
            r#"Message from agent "lead \"x\"" (host ts://a, session none):"#
        );
        assert!(super::super::stream::SENDER_LINE.is_match(&line));
    }

    #[test]
    fn agent_command_line() {
        let tools = BabysitTools::new(ToolsOptions {
            state_dir: std::env::temp_dir(),
            own_session_id: None,
            cwd: std::env::temp_dir(),
            plugin_root: Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("claude")),
            one_shot: false,
        });
        let args = tools.agent_args(Some("haiku"), None, None);
        let text = args.join(" ");
        assert!(text.starts_with(
            "-p --input-format stream-json --output-format stream-json --verbose --replay-user-messages --permission-mode "
        ));
        assert!(text.contains("--model haiku"));
        assert!(text.contains("--disallowedTools Bash"));
        if std::env::var_os("CLAUDE_PLUGIN_ROOT").is_none() {
            assert!(text.contains(&format!(
                "--plugin-dir {}/claude",
                env!("CARGO_MANIFEST_DIR")
            )));
        }
        assert!(
            args.last()
                .unwrap()
                .contains("babysit_run { description, command }")
        );
        let remote = tools.agent_args(None, Some(&["Bash".into()]), Some("ts://h"));
        assert!(!remote.contains(&"--plugin-dir".to_string()));
        assert!(remote.contains(&"Bash".to_string()));
        assert!(
            remote
                .last()
                .unwrap()
                .contains("Do not start background work.")
        );
        let mut command = vec!["claude".to_string()];
        command.extend(args);
        assert!(is_claude_agent_command(Some(&command)));
    }

    #[test]
    fn params_follow_javascript_truthiness() {
        let value = json!({"a": "", "b": 0, "c": "x", "d": false, "e": null, "f": [1]});
        let p = Params(&value);
        assert!(!p.truthy("a") && !p.truthy("b") && p.truthy("c") && !p.truthy("d"));
        assert!(!p.truthy("e") && !p.has("e") && p.truthy("f") && !p.truthy("missing"));
        assert!(p.has("a"));
    }
}
