//! The `babysit` CLI: every session operation of the plugin goes through it,
//! on this machine or on a tailnet host (`--host ts://<name>`).

use super::util::Cancel;
use serde::Deserialize;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

pub const LOCAL_HOST: &str = "local";

/// The babysit executable: `$BABYSIT_CLAUDE_BABYSIT_BIN`, else `babysit` on PATH.
pub fn babysit_bin() -> String {
    std::env::var("BABYSIT_CLAUDE_BABYSIT_BIN")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "babysit".into())
}

/// The environment a Claude agent is launched with (`babysit run --env`): the
/// marker that makes its hooks enforce its limits, and the limits. Each
/// belongs to that agent alone; babysit invocations drop them so nothing it
/// starts inherits them.
pub mod agent_env {
    pub const SUBAGENT: &str = "BABYSIT_SUBAGENT";
    pub const REAP_AFTER: &str = "BABYSIT_AGENT_REAP_AFTER";
    pub const TIMEOUT: &str = "BABYSIT_AGENT_TIMEOUT";
    pub const MAX_COST: &str = "BABYSIT_AGENT_MAX_COST";
    pub const MAX_TURNS: &str = "BABYSIT_AGENT_MAX_TURNS";
    pub const MAX_TOOL_CALLS: &str = "BABYSIT_AGENT_MAX_TOOL_CALLS";
    pub const MAX_USAGE_TOKENS: &str = "BABYSIT_AGENT_MAX_USAGE_TOKENS";
    pub const ALL: [&str; 7] = [
        SUBAGENT,
        REAP_AFTER,
        TIMEOUT,
        MAX_COST,
        MAX_TURNS,
        MAX_TOOL_CALLS,
        MAX_USAGE_TOKENS,
    ];
}

/// Variables removed from every babysit invocation's environment: an
/// inherited state root or namespace (for example babysit-app's) must not
/// move the sessions started here, and an agent's limits are its own.
fn configure_env(command: &mut std::process::Command) {
    command.env_remove("BABYSIT_DIR");
    command.env_remove("BABYSIT_NAMESPACE");
    for name in agent_env::ALL {
        command.env_remove(name);
    }
}

#[derive(Clone, Debug, Default)]
pub struct BsResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl BsResult {
    /// stderr, else stdout, trimmed.
    pub fn message(&self) -> String {
        let text = if self.stderr.is_empty() {
            &self.stdout
        } else {
            &self.stderr
        };
        text.trim().to_string()
    }
}

#[derive(Clone, Copy, Default)]
pub struct BsOpts<'a> {
    pub host: Option<&'a str>,
    pub cancel: Option<&'a Cancel>,
    /// Bound for stdout; the newest bytes are kept.
    pub max_stdout_bytes: Option<usize>,
    /// Kill the CLI after this long (code 124).
    pub timeout_ms: Option<u64>,
}

impl<'a> BsOpts<'a> {
    pub fn host(host: Option<&'a str>) -> Self {
        Self {
            host,
            ..Self::default()
        }
    }
    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }
    pub fn cancel(mut self, cancel: Option<&'a Cancel>) -> Self {
        self.cancel = cancel;
        self
    }
    pub fn max_stdout(mut self, bytes: usize) -> Self {
        self.max_stdout_bytes = Some(bytes);
        self
    }
}

fn full_args<S: AsRef<str>>(args: &[S], host: Option<&str>) -> Vec<String> {
    let mut full = Vec::new();
    if let Some(host) = host.filter(|h| *h != LOCAL_HOST) {
        full.push("--host".into());
        full.push(host.to_string());
    }
    full.extend(args.iter().map(|a| a.as_ref().to_string()));
    full
}

async fn read_bounded(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    max: Option<usize>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if let Some(max) = max
                    && out.len() > max * 2
                {
                    out.drain(..out.len() - max);
                }
            }
        }
    }
    if let Some(max) = max
        && out.len() > max
    {
        out.drain(..out.len() - max);
    }
    out
}

/// Run `babysit <args>` (with `--host` for a remote host) and collect its output.
pub async fn bs<S: AsRef<str>>(args: &[S], opts: BsOpts<'_>) -> BsResult {
    if opts.cancel.is_some_and(Cancel::is_cancelled) {
        return BsResult {
            stderr: "aborted".into(),
            code: 130,
            ..BsResult::default()
        };
    }
    let bin = babysit_bin();
    let mut command = std::process::Command::new(&bin);
    command
        .args(full_args(args, opts.host))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_env(&mut command);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let stderr = if error.kind() == std::io::ErrorKind::NotFound {
                format!(
                    "The `babysit` binary was not found (tried \"{bin}\"). Install babysit: https://github.com/yusukeshib/babysit"
                )
            } else {
                error.to_string()
            };
            return BsResult {
                stderr,
                code: 127,
                ..BsResult::default()
            };
        }
    };
    let pid = child.id();
    let stdout = tokio::spawn(read_bounded(
        child.stdout.take().expect("piped"),
        opts.max_stdout_bytes,
    ));
    let stderr = tokio::spawn(read_bounded(child.stderr.take().expect("piped"), None));
    let kill = || {
        if let Some(pid) = pid {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    };
    let timeout = async {
        match opts.timeout_ms {
            Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            None => std::future::pending().await,
        }
    };
    let cancelled = async {
        match opts.cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let mut timed_out = false;
    let mut aborted = false;
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        _ = timeout => {
            timed_out = true;
            kill();
            child.wait().await.ok()
        }
        _ = cancelled => {
            aborted = true;
            kill();
            child.wait().await.ok()
        }
    };
    let stdout = String::from_utf8_lossy(&stdout.await.unwrap_or_default()).into_owned();
    let mut stderr = String::from_utf8_lossy(&stderr.await.unwrap_or_default()).into_owned();
    if stderr.is_empty() && aborted {
        stderr = "aborted".into();
    }
    let code = match status.and_then(|s| s.code()) {
        Some(code) if !timed_out => code,
        _ if timed_out => 124,
        _ => 1,
    };
    BsResult {
        stdout,
        stderr,
        code,
    }
}

/// Fire-and-forget babysit call that outlives this process (hooks).
pub fn bs_detached<S: AsRef<str>>(args: &[S], host: Option<&str>) {
    let mut command = std::process::Command::new(babysit_bin());
    command
        .args(full_args(args, host))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_env(&mut command);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let _ = command.spawn();
}

/// A session row of `babysit list --json` / `status`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct BsSession {
    pub id: String,
    pub host: Option<String>,
    pub state: String,
    pub status: Option<String>,
    pub alive: Option<bool>,
    pub exit_code: Option<i64>,
    pub cmd: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub parent: Option<String>,
    pub title: Option<String>,
    pub note: Option<String>,
    pub activity: Option<String>,
    pub started_at: Option<String>,
    pub last_change: Option<String>,
    pub output_bytes: Option<u64>,
}

impl BsSession {
    /// A placeholder for a session the registry no longer has.
    pub fn gone(id: &str) -> Self {
        Self {
            id: id.to_string(),
            state: "dead".into(),
            note: Some("not in the babysit registry".into()),
            ..Self::default()
        }
    }

    /// `state` with a dead worker shown as dead (babysit's `status`).
    pub fn effective_state(&self) -> &str {
        if self.status.as_deref() == Some("dead") {
            "dead"
        } else {
            &self.state
        }
    }

    pub fn is_running(&self) -> bool {
        self.effective_state() == "running"
    }
}

fn host_arg(host: &str) -> Option<&str> {
    (host != LOCAL_HOST).then_some(host)
}

pub async fn list_sessions(
    host: &str,
    cancel: Option<&Cancel>,
) -> (Vec<BsSession>, Option<String>) {
    let r = bs(
        &["list", "--json", "--cmd-max", "300", "--recent", "7d"],
        BsOpts::host(host_arg(host)).cancel(cancel).timeout(20_000),
    )
    .await;
    if r.code != 0 {
        let message = r.message();
        return (
            Vec::new(),
            Some(if message.is_empty() {
                format!("babysit list failed ({})", r.code)
            } else {
                message
            }),
        );
    }
    match serde_json::from_str::<Vec<BsSession>>(&r.stdout) {
        Ok(sessions) => (sessions, None),
        Err(_) => (
            Vec::new(),
            Some(format!(
                "unexpected babysit list output: {}",
                prefix(&r.stdout, 200)
            )),
        ),
    }
}

pub fn prefix(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

#[derive(Debug, Default)]
pub struct StatusResult {
    pub session: Option<BsSession>,
    pub error: Option<String>,
    pub missing: bool,
}

pub async fn session_status(id: &str, host: &str, cancel: Option<&Cancel>) -> StatusResult {
    let r = bs(
        &["status", "-s", id, "--json"],
        BsOpts::host(host_arg(host)).cancel(cancel).timeout(20_000),
    )
    .await;
    if r.code != 0 {
        let text = r.message();
        let missing = regex::RegexBuilder::new("no such session|not found|unknown session")
            .case_insensitive(true)
            .build()
            .expect("valid")
            .is_match(&text);
        return StatusResult {
            error: Some(if text.is_empty() {
                format!("babysit status failed ({})", r.code)
            } else {
                text
            }),
            missing,
            ..StatusResult::default()
        };
    }
    let parsed: Option<serde_json::Value> = serde_json::from_str(&r.stdout).ok();
    let session = parsed.and_then(|value| {
        let status = match value.get("status") {
            Some(status) if status.is_object() => status.clone(),
            _ => value,
        };
        serde_json::from_value::<BsSession>(status).ok()
    });
    match session {
        Some(mut session) => {
            session.id = id.to_string();
            if host != LOCAL_HOST {
                session.host = Some(host.to_string());
            }
            StatusResult {
                session: Some(session),
                ..StatusResult::default()
            }
        }
        None => StatusResult {
            error: Some(format!(
                "unexpected babysit status output: {}",
                prefix(&r.stdout, 200)
            )),
            ..StatusResult::default()
        },
    }
}

#[derive(Debug, Deserialize)]
pub struct LogChunk {
    pub text: String,
    pub offset: u64,
    #[serde(default)]
    pub done: bool,
}

/// Raw log bytes after `since` as text, with the offset where they end.
pub async fn read_log(
    id: &str,
    host: &str,
    since: u64,
    cancel: Option<&Cancel>,
) -> Result<LogChunk, String> {
    let since_text = since.to_string();
    let r = bs(
        &["log", "-s", id, "--raw", "--json", "--since", &since_text],
        BsOpts::host(host_arg(host)).cancel(cancel).timeout(30_000),
    )
    .await;
    if r.code != 0 {
        let message = r.message();
        return Err(if message.is_empty() {
            format!("babysit log failed ({})", r.code)
        } else {
            message
        });
    }
    serde_json::from_str(&r.stdout)
        .map_err(|_| format!("unexpected babysit log output: {}", prefix(&r.stdout, 200)))
}

pub fn validate_host(host: Option<&str>) -> Result<(), String> {
    if let Some(host) = host
        && host != LOCAL_HOST
    {
        let ok = regex::Regex::new(r"^(ts://)?[A-Za-z0-9][A-Za-z0-9_.@:\[\]-]*$")
            .expect("valid")
            .is_match(host)
            && !host.starts_with('-');
        if !ok {
            return Err(
                "Invalid host: use `local` or a tailnet host `ts://<name>`, not options or whitespace."
                    .into(),
            );
        }
    }
    Ok(())
}

pub fn host_label(host: Option<&str>) -> String {
    match host {
        None => "this machine".into(),
        Some(h) if h == LOCAL_HOST => "this machine".into(),
        Some(h) => h.to_string(),
    }
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether `cmd` is a Claude agent session that babysit-app and this plugin
/// drive (stream-json in and out).
pub fn is_claude_agent_command(cmd: Option<&[String]>) -> bool {
    let Some(cmd) = cmd.filter(|c| !c.is_empty()) else {
        return false;
    };
    if base_name(&cmd[0]) != "claude" {
        return false;
    }
    is_print(cmd)
        && flag_value(cmd, "--input-format") == Some("stream-json")
        && flag_value(cmd, "--output-format") == Some("stream-json")
}

/// The value of `flag` (`--flag value` or `--flag=value`) in `args`.
fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    if let Some(i) = args.iter().position(|a| a == flag) {
        return args.get(i + 1).map(String::as_str);
    }
    let prefix = format!("{flag}=");
    args.iter().find_map(|a| a.strip_prefix(prefix.as_str()))
}

fn is_print(args: &[String]) -> bool {
    args.iter().any(|a| a == "-p" || a == "--print")
}

/// Whether `args`, the exact arguments of a running Claude Code process,
/// make it a one-shot print session: `claude -p` that takes a single prompt
/// (from its arguments or stdin, any input format but stream-json) and exits
/// when that turn ends. Nothing can wake such a session after its turn, and
/// Claude Code (2.1.352) runs `asyncRewake` hooks inline there: the tool
/// result waits until the hook exits. An interactive Claude and a stream-json
/// session (an agent, an SDK client) run them in the background.
pub fn is_one_shot_claude(args: &[String]) -> bool {
    is_print(args) && flag_value(args, "--input-format") != Some("stream-json")
}

/// Whether the Claude Code process `pid` is a one-shot print session
/// ([`is_one_shot_claude`]); false when its arguments cannot be read.
pub fn is_one_shot_claude_process(pid: i32) -> bool {
    super::state::process_args(pid).is_some_and(|args| is_one_shot_claude(&args))
}

/// Whether `cmd` is a pi agent session (`pi --mode rpc`).
pub fn is_pi_agent_command(cmd: Option<&[String]>) -> bool {
    let Some(cmd) = cmd.filter(|c| !c.is_empty()) else {
        return false;
    };
    if base_name(&cmd[0]) != "pi" {
        return false;
    }
    let mode = cmd.iter().position(|a| a == "--mode");
    mode.is_some_and(|i| cmd.get(i + 1).is_some_and(|v| v == "rpc"))
        || cmd.iter().any(|a| a == "--mode=rpc")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split(' ').map(String::from).collect()
    }

    #[test]
    fn agent_commands() {
        assert!(is_claude_agent_command(Some(&words(
            "/x/claude -p --input-format stream-json --output-format=stream-json --verbose"
        ))));
        assert!(!is_claude_agent_command(Some(&words(
            "claude --input-format stream-json --output-format stream-json"
        ))));
        assert!(is_pi_agent_command(Some(&words("pi --mode rpc"))));

        // one-shot print sessions: -p with a text prompt, in any input format but stream-json
        assert!(is_one_shot_claude(&words("claude -p --model haiku hi")));
        assert!(is_one_shot_claude(&words(
            "/x/2.1.352 --print --output-format stream-json --verbose hi"
        )));
        assert!(is_one_shot_claude(&words("claude -p --input-format text")));
        assert!(is_one_shot_claude(&[
            "node".into(),
            "cli.js".into(),
            "-p".into(),
            "use --input-format stream-json".into(),
        ]));
        assert!(!is_one_shot_claude(&words(
            "claude -p --input-format stream-json --output-format stream-json --verbose"
        )));
        assert!(!is_one_shot_claude(&words(
            "claude -p --input-format=stream-json --output-format=stream-json"
        )));
        assert!(!is_one_shot_claude(&words("claude")));
        assert!(!is_one_shot_claude(&words(
            "claude --model haiku --resume x"
        )));
        assert!(!is_pi_agent_command(Some(&words("pi --mode json"))));
    }

    #[test]
    fn hosts() {
        assert!(validate_host(Some("ts://devbox-05")).is_ok());
        assert!(validate_host(Some("local")).is_ok());
        assert!(validate_host(Some("--evil")).is_err());
        assert!(validate_host(Some("a b")).is_err());
    }

    #[test]
    fn session_rows() {
        let row: BsSession = serde_json::from_str(
            r#"{"id":"a","state":"running","status":"dead","exit_code":null,"cmd":["sh"],"extra":1}"#,
        )
        .unwrap();
        assert_eq!(row.effective_state(), "dead");
    }
}
