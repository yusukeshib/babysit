//! Claude Code hook handler: `babysit claude hook <Event>` with the hook
//! input on stdin. See `claude/hooks/hooks.json` for the wiring and `state`
//! for the files.
//!
//! Every Claude that loads the plugin (the starter side):
//! - SessionStart: record the Claude session; idle.
//! - UserPromptSubmit: busy; pending notifications join the prompt.
//! - Stop: deliver pending notifications by continuing the turn, else idle;
//!   honor babysit_kill { id: "self" }.
//! - PreToolUse (Bash): refuse every direct shell command (as pi's babysit
//!   extension does): shell commands go through babysit_run. An interactive
//!   claude/pi launch gets its own reason.
//! - PostToolUse (babysit tools, asyncRewake): the one notification waiter;
//!   exits 2 with the notification text to wake Claude. A one-shot print
//!   session (`claude -p` with a text prompt) has none: Claude Code runs the
//!   hook inline there, and nothing can wake it after its turn.
//!   (The Stop hook still delivers what is pending at the end of the turn.)
//! - SessionEnd: the quit cleanup (bounded).
//!
//! A Claude under babysit also reports busy/idle with `babysit activity`.
//!
//! A Claude agent ($BABYSIT_SUBAGENT=1, `limits`) additionally counts its
//! task in AgentPostToolUse / UserPromptSubmit / Stop, refuses tools after a
//! hard budget stop (AgentPreToolUse), and arms its idle reap at Stop: a
//! detached timer process (`babysit claude reap`), cancelled by the next
//! UserPromptSubmit, which runs the quit cleanup (bounded) and then ends the
//! agent.

/// Why a direct Bash command is refused: every shell command goes through
/// babysit_run, so its output is supervised and kept out of the context
/// (pi's babysit extension refuses direct bash the same way).
fn direct_bash_refusal(command: &str) -> String {
    format!(
        "Use babysit_run for shell commands so output is supervised and captured outside model context \
         (foreground: true returns the result in the same call). Retry as babysit_run({{ description: \
         \"Explain the purpose of this command\", command: {} }}).",
        serde_json::Value::from(command)
    )
}

use super::bs::{BsOpts, bs, bs_detached, is_one_shot_claude_process};
use super::guard::tui_agent_violation;
use super::limits::{
    Env, LimitAction, TIME_NOTE_PREFIX, grace_ms, is_agent, limit_action, new_task,
    rates_from_result, read_counters, read_limits, read_transcript, time_warning, time_warning_due,
    write_counters,
};
use super::state::{
    Activity, all_meta, claim_notifications, is_alive, notification_text, pending_notifications,
    process_start_time, read_activity, read_json, read_text, state_dir_for, write_activity,
    write_atomic,
};
use super::tools::{BabysitTools, ToolsOptions};
use super::util::{now_ms, random_hex, sleep_ms};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// How long the quit cleanup may take (SessionEnd, self-exits).
pub const QUIT_BOUND_MS: u64 = 20_000;
const WAITER_POLL_MS: i64 = 250;
/// The waiter's own lifetime, below the hook timeout in hooks.json.
const WAITER_LIFETIME_MS: i64 = 23 * 3_600_000;
const EXITING_REFUSAL: &str = "This agent is stopping itself and takes no new work.";

/// The hook events `babysit claude hook` handles.
pub const EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "Stop",
    "PreToolUse",
    "AgentPreToolUse",
    "AgentPostToolUse",
    "PostToolUse",
    "SessionEnd",
];

/// What a hook run needs from its process: the environment, the Claude
/// process, where its output goes, and whether it may start the reaper.
pub struct HookContext {
    pub env: Env,
    pub claude_pid: i32,
    /// Start the detached reaper process (false in tests).
    pub spawn_reaper: bool,
    /// Claude is a one-shot print session (`bs::is_one_shot_claude`).
    pub one_shot: bool,
    pub stdout: String,
    pub stderr: String,
}

impl HookContext {
    pub fn from_process() -> Self {
        let env = super::limits::process_env();
        let claude_pid = env
            .get("CLAUDE_PID")
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| nix::unistd::getppid().as_raw());
        Self {
            env,
            claude_pid,
            spawn_reaper: true,
            one_shot: is_one_shot_claude_process(claude_pid),
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn output(&mut self, value: Value) {
        self.stdout.push_str(&value.to_string());
    }

    fn session_id(&self) -> Option<String> {
        self.env
            .get("BABYSIT_SESSION_ID")
            .filter(|s| !s.is_empty())
            .cloned()
    }
}

fn set_activity(dir: &Path, activity: Activity, ctx: &HookContext) {
    write_activity(dir, activity);
    if let Some(session) = ctx.session_id() {
        bs_detached(&["activity", "-s", &session, activity.as_str()], None);
    }
}

/// Run the quit cleanup of the session in `dir`, bounded.
pub async fn quit_cleanup(dir: &Path, own_session: Option<String>) {
    let tools = BabysitTools::new(ToolsOptions {
        state_dir: dir.to_path_buf(),
        own_session_id: own_session,
        cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
        plugin_root: None,
        one_shot: false,
    });
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(QUIT_BOUND_MS),
        tools.quit_cleanup(),
    )
    .await;
    let _ = write_atomic(&dir.join("quit-done"), &now_ms().to_string());
}

/// Whether this Claude waits for work it started (a process or an agent
/// whose end is still to be reported).
fn has_pending_work(dir: &Path) -> bool {
    all_meta(dir).iter().any(|m| {
        !m.reference
            && if m.is_process() {
                !m.notified && !m.suppressed
            } else {
                m.owed
            }
    })
}

fn agent_deadline(claude_pid: i32, timeout_ms: Option<i64>) -> Option<i64> {
    let timeout = timeout_ms.filter(|t| *t != 0)?;
    Some(process_start_time(claude_pid)? * 1000 + timeout)
}

/// The agent's learned price rates: from its latest `result` line in its
/// babysit log.
async fn learn_rates(ctx: &HookContext) -> BTreeMap<String, f64> {
    let Some(session) = ctx.session_id() else {
        return BTreeMap::new();
    };
    let r = bs(
        &[
            "log",
            "-s",
            &session,
            "--grep",
            "^\\{\"type\":\"result\"",
            "--tail",
            "1",
        ],
        BsOpts::default().timeout(5_000).max_stdout(4_000_000),
    )
    .await;
    let Some(line) = r.stdout.trim().lines().last() else {
        return BTreeMap::new();
    };
    serde_json::from_str::<Value>(line)
        .map(|v| rates_from_result(&v))
        .unwrap_or_default()
}

fn transcript(input: &Value) -> Option<&str> {
    input["transcript_path"].as_str()
}

/// Handle one hook event; the exit code (stdout and stderr are in `ctx`).
pub async fn handle_hook(event: &str, input: &Value, ctx: &mut HookContext) -> i32 {
    let claude_pid = ctx.claude_pid;
    let Some(dir) = state_dir_for(claude_pid) else {
        return 0;
    };
    let agent = is_agent(&ctx.env);
    let limits = agent.then(|| read_limits(&ctx.env));
    match event {
        "SessionStart" => {
            let model = match &input["model"] {
                Value::String(m) => Some(m.clone()),
                other => other["id"].as_str().map(String::from),
            };
            let mut session: Value = read_json(&dir.join("session.json")).unwrap_or(json!({}));
            if !session.is_object() {
                session = json!({});
            }
            for (key, field) in [
                ("sessionId", "session_id"),
                ("transcriptPath", "transcript_path"),
                ("cwd", "cwd"),
                ("source", "source"),
            ] {
                session[key] = input[field].clone();
            }
            if let Some(model) = model {
                session["model"] = model.into();
            }
            let _ = write_atomic(&dir.join("session.json"), &session.to_string());
            set_activity(&dir, Activity::Idle, ctx);
            0
        }
        "UserPromptSubmit" => {
            let was_busy = read_activity(&dir) == Some(Activity::Busy);
            let _ = std::fs::remove_file(dir.join("reaper"));
            if dir.join("exiting").exists() {
                ctx.output(json!({"decision": "block", "reason": EXITING_REFUSAL}));
                return 0;
            }
            set_activity(&dir, Activity::Busy, ctx);
            let mut context = Vec::new();
            if let Some(limits) = limits.as_ref().filter(|_| !was_busy) {
                // A message to an idle agent starts a task: fresh counters.
                let previous = read_counters(&dir);
                let transcript_offset = transcript(input)
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map_or(0, |m| m.len());
                let mut counters = new_task(previous.as_ref(), now_ms(), transcript_offset);
                if limits.budget.as_ref().is_some_and(|b| b.max_cost.is_some()) {
                    let mut rates = counters.rates.clone().unwrap_or_default();
                    rates.extend(learn_rates(ctx).await);
                    counters.rates = Some(rates);
                }
                let deadline = agent_deadline(claude_pid, limits.timeout_ms);
                let now = now_ms();
                counters.time_warned = Some(false);
                if time_warning_due(deadline, limits.timeout_ms, now)
                    && let Some(deadline) = deadline
                {
                    counters.time_warned = Some(true);
                    if !input["prompt"]
                        .as_str()
                        .unwrap_or_default()
                        .contains(TIME_NOTE_PREFIX)
                    {
                        context.push(time_warning(deadline, now));
                    }
                }
                write_counters(&dir, &counters);
            }
            let pending = claim_notifications(&dir);
            if !pending.is_empty() {
                context.push(notification_text(&pending));
            }
            if !context.is_empty() {
                ctx.output(json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": context.join("\n\n")}}));
            }
            0
        }
        "Stop" => {
            if dir.join("shutdown-request").exists() {
                // babysit_kill { id: "self" }: end this Claude once its reply is out.
                set_activity(&dir, Activity::Idle, ctx);
                let _ = write_atomic(&dir.join("exiting"), "self");
                sleep_ms(500).await;
                end_claude(claude_pid, ctx.session_id(), agent, false).await;
                return 0;
            }
            let mut stopped = false;
            if agent && let Some(mut counters) = read_counters(&dir) {
                read_transcript(&mut counters, transcript(input));
                stopped = counters.hard_at.is_some();
                write_counters(&dir, &counters);
            }
            let pending = if stopped || dir.join("exiting").exists() {
                Vec::new()
            } else {
                claim_notifications(&dir)
            };
            if !pending.is_empty() {
                ctx.output(json!({"decision": "block", "reason": notification_text(&pending)}));
                return 0;
            }
            set_activity(&dir, Activity::Idle, ctx);
            if let Some(ms) = limits.as_ref().and_then(|l| l.reap_after_ms)
                && !has_pending_work(&dir)
            {
                arm_reaper(&dir, claude_pid, ms, ctx);
            }
            0
        }
        "PreToolUse" => {
            let deny = |ctx: &mut HookContext, reason: &str| {
                ctx.output(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason}}));
                0
            };
            if dir.join("exiting").exists() {
                return deny(ctx, EXITING_REFUSAL);
            }
            if input["tool_name"] == "Bash" {
                let command = input["tool_input"]["command"].as_str().unwrap_or_default();
                if let Some(violation) = tui_agent_violation(command) {
                    return deny(ctx, &violation);
                }
                return deny(ctx, &direct_bash_refusal(command));
            }
            0
        }
        "AgentPreToolUse" => {
            if limits.is_none() {
                return 0;
            }
            if let Some(counters) = read_counters(&dir)
                && let Some(hard_at) = counters.hard_at
                && now_ms() >= hard_at + grace_ms(&ctx.env)
            {
                ctx.output(json!({"continue": false, "stopReason": format!(
                    "Budget limit reached ({}); the grace period is over, so this task is stopped.",
                    counters.hard_reason.as_deref().unwrap_or_default()
                )}));
                hard_stopped(&dir, claude_pid, limits.as_ref(), ctx);
            }
            0
        }
        "AgentPostToolUse" => {
            let Some(limits) = limits else {
                return 0;
            };
            let mut counters = read_counters(&dir).unwrap_or_else(|| new_task(None, now_ms(), 0));
            counters.tool_calls += 1;
            read_transcript(&mut counters, transcript(input));
            let action = limit_action(
                &mut counters,
                &limits,
                now_ms(),
                grace_ms(&ctx.env),
                agent_deadline(claude_pid, limits.timeout_ms),
            );
            write_counters(&dir, &counters);
            match action {
                LimitAction::Context(text) => ctx.output(json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}})),
                LimitAction::Stop(reason) => {
                    ctx.output(json!({"continue": false, "stopReason": reason}));
                    hard_stopped(&dir, claude_pid, Some(&limits), ctx);
                }
                LimitAction::None => {}
            }
            0
        }
        // Claude Code (2.1.352) runs an asyncRewake hook inline in a one-shot
        // print session: the tool result would wait for the waiter, which
        // has nothing to wake there.
        "PostToolUse" if ctx.one_shot => 0,
        "PostToolUse" => wait_for_notification(&dir, claude_pid, ctx).await,
        "SessionEnd" => {
            // `/clear` switches sessions inside the same Claude: no quit.
            if input["reason"] == "clear" {
                return 0;
            }
            quit_cleanup(&dir, ctx.session_id()).await;
            0
        }
        _ => 0,
    }
}

/// A hook stopped the agent's turn with `continue: false`. Claude Code then
/// ends the turn without running the Stop hook, so the agent is marked idle
/// and its idle reaper armed here, as the Stop hook would.
fn hard_stopped(
    dir: &Path,
    claude_pid: i32,
    limits: Option<&super::limits::AgentLimits>,
    ctx: &HookContext,
) {
    set_activity(dir, Activity::Idle, ctx);
    if let Some(ms) = limits.and_then(|l| l.reap_after_ms)
        && !has_pending_work(dir)
    {
        arm_reaper(dir, claude_pid, ms, ctx);
    }
}

/// How long an agent gets to exit after its stdin is closed before it is
/// sent SIGTERM.
const EOF_GRACE_MS: i64 = 5_000;

/// End this Claude process. An agent (`claude -p --input-format
/// stream-json`, run by babysit with its stdin a pipe) gets its input ended
/// with `babysit send --eof`, so it finishes and exits 0 as pi does; SIGTERM
/// follows only when it is still alive [`EOF_GRACE_MS`] later, or when the
/// EOF could not be sent. Any other Claude (an interactive one, which reads
/// a terminal) gets SIGTERM.
/// With `wait` false (from a hook, which Claude waits for before it reads
/// its input again) the grace runs in a detached process instead.
async fn end_claude(claude_pid: i32, own_session: Option<String>, agent: bool, wait: bool) {
    if agent && let Some(id) = own_session {
        let sent = bs(
            &["send", "-s", id.as_str(), "--eof"],
            BsOpts::default().timeout(10_000),
        )
        .await;
        if sent.code == 0 && !wait {
            let mut command = std::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!(
                    "sleep {}; kill -0 {claude_pid} 2>/dev/null && kill -TERM {claude_pid}",
                    EOF_GRACE_MS / 1000
                ))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            if command.spawn().is_ok() {
                return;
            }
        }
        if sent.code == 0 {
            let deadline = now_ms() + EOF_GRACE_MS;
            while now_ms() < deadline {
                if !is_alive(claude_pid) {
                    return;
                }
                sleep_ms(100).await;
            }
        }
    }
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(claude_pid),
        nix::sys::signal::Signal::SIGTERM,
    );
}

/// Start the idle-reap timer: a detached process that ends the agent after
/// `ms` idle.
fn arm_reaper(dir: &Path, claude_pid: i32, ms: i64, ctx: &HookContext) {
    let token = format!("{}-{}", now_ms(), random_hex(8));
    let _ = write_atomic(&dir.join("reaper"), &token);
    if !ctx.spawn_reaper {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command
        .args(["claude", "reap"])
        .arg(dir)
        .args([claude_pid.to_string(), ms.to_string(), token])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let _ = command.spawn();
}

/// The idle-reap timer process (`babysit claude reap`).
pub async fn reap(dir: PathBuf, claude_pid: i32, ms: i64, token: String) {
    sleep_ms(ms).await;
    let current = read_text(&dir.join("reaper")).as_deref() == Some(token.as_str());
    if !current
        || !is_alive(claude_pid)
        || read_activity(&dir) != Some(Activity::Idle)
        || !pending_notifications(&dir).is_empty()
        || has_pending_work(&dir)
    {
        return;
    }
    let _ = write_atomic(&dir.join("exiting"), "reap");
    let own = std::env::var("BABYSIT_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty());
    quit_cleanup(&dir, own.clone()).await;
    let agent = std::env::var("BABYSIT_SUBAGENT").as_deref() == Ok("1");
    end_claude(claude_pid, own, agent, true).await;
}

/// The notification waiter. The newest waiter wins (each start writes its
/// token to `waiter`; an older one sees another token and leaves), so one
/// process waits at any time. It ends with exit 2 and the notification on
/// stderr, which wakes an idle Claude; it leaves quietly when Claude is gone.
async fn wait_for_notification(dir: &Path, claude_pid: i32, ctx: &mut HookContext) -> i32 {
    let waiter = dir.join("waiter");
    let me = format!("{}-{}", std::process::id(), random_hex(8));
    let _ = write_atomic(&waiter, &me);
    let deadline = now_ms() + WAITER_LIFETIME_MS;
    while now_ms() < deadline {
        // An ending agent waits for no notification: `claude -p` waits for
        // this async hook before it exits at the end of its input.
        if read_text(&waiter).as_deref() != Some(me.as_str())
            || !is_alive(claude_pid)
            || dir.join("exiting").exists()
        {
            return 0;
        }
        if !pending_notifications(dir).is_empty() {
            let claimed = claim_notifications(dir);
            if !claimed.is_empty() {
                write_activity(dir, Activity::Busy);
                let _ = std::fs::remove_file(&waiter);
                ctx.stderr.push_str(&notification_text(&claimed));
                return 2;
            }
        }
        sleep_ms(WAITER_POLL_MS).await;
    }
    0
}

/// `babysit claude hook <event>`: read the input, handle it, print and exit.
pub async fn main(event: &str) -> i32 {
    use std::io::{Read, Write};
    let mut text = String::new();
    let _ = std::io::stdin().read_to_string(&mut text);
    let input: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text).unwrap_or(json!({}))
    };
    let mut ctx = HookContext::from_process();
    let code = handle_hook(event, &input, &mut ctx).await;
    print!("{}", ctx.stdout);
    let _ = std::io::stdout().flush();
    eprint!("{}", ctx.stderr);
    code
}

/// `babysit claude reap <dir> <pid> <ms> <token>`.
pub async fn reap_main(dir: PathBuf, claude_pid: i32, ms: i64, token: String) -> i32 {
    reap(dir, claude_pid, ms, token).await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::limits::read_counters;
    use crate::claude::state::{Meta, Notification, queue_notification, write_meta};

    // The hooks key their state by the Claude pid: these tests use this test
    // process, in a state root of their own (one test, run in order).
    #[tokio::test]
    async fn hooks() {
        let root =
            std::env::temp_dir().join(format!("babysit-claude-hooks-{}", std::process::id()));
        // SAFETY: the only test in this binary that sets the state root; other
        // claude tests do not read it.
        unsafe { std::env::set_var(crate::claude::state::STATE_ROOT_ENV, &root) };
        let pid = std::process::id() as i32;
        let base = move || HookContext {
            env: Env::new(),
            claude_pid: pid,
            spawn_reaper: false,
            one_shot: false,
            stdout: String::new(),
            stderr: String::new(),
        };
        let run = |event: &'static str, input: Value, env: Env| async move {
            let mut ctx = base();
            ctx.env = env;
            let code = handle_hook(event, &input, &mut ctx).await;
            (code, ctx.stdout, ctx.stderr)
        };
        let dir = state_dir_for(pid).unwrap();
        let none = Env::new;

        // activity: idle at start, busy on a prompt, idle at Stop
        run("SessionStart", json!({"session_id": "s"}), none()).await;
        assert_eq!(read_activity(&dir), Some(Activity::Idle));
        run("UserPromptSubmit", json!({"prompt": "x"}), none()).await;
        assert_eq!(read_activity(&dir), Some(Activity::Busy));
        run("Stop", json!({}), none()).await;
        assert_eq!(read_activity(&dir), Some(Activity::Idle));

        // Stop delivers pending notifications by blocking once
        let note = |content: &str| Notification {
            kind: None,
            content: content.into(),
            created_at: now_ms(),
        };
        queue_notification(&dir, &note("Process p completed successfully."));
        let (_, out, _) = run("Stop", json!({}), none()).await;
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["decision"], "block");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("Process p completed")
        );
        assert_eq!(run("Stop", json!({}), none()).await.1, "");

        // UserPromptSubmit adds pending notifications as context
        queue_notification(&dir, &note("Agent a settled."));
        let (_, out, _) = run("UserPromptSubmit", json!({"prompt": "hi"}), none()).await;
        let out: Value = serde_json::from_str(&out).unwrap();
        assert!(
            out["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .contains("Agent a settled.")
        );
        run("Stop", json!({}), none()).await;

        // PreToolUse refuses an interactive claude in Bash, with its reason
        let (_, out, _) = run(
            "PreToolUse",
            json!({"tool_name": "Bash", "tool_input": {"command": "claude"}}),
            none(),
        )
        .await;
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            !out["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .starts_with("Use babysit_run")
        );
        // and every other Bash command: shell commands go through babysit_run
        let (_, out, _) = run(
            "PreToolUse",
            json!({"tool_name": "Bash", "tool_input": {"command": "claude -p hi"}}),
            none(),
        )
        .await;
        let out: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = out["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(
            reason.starts_with("Use babysit_run") && reason.contains(r#"command: "claude -p hi""#)
        );
        // Other tools pass.
        let (_, out, _) = run(
            "PreToolUse",
            json!({"tool_name": "Read", "tool_input": {"file_path": "x"}}),
            none(),
        )
        .await;
        assert_eq!(out, "");

        // the waiter exits 2 with a notification; a newer waiter replaces an older one
        let older = tokio::spawn(run("PostToolUse", json!({}), none()));
        sleep_ms(300).await;
        let newer = tokio::spawn(run("PostToolUse", json!({}), none()));
        sleep_ms(300).await;
        assert_eq!(older.await.unwrap().0, 0);
        queue_notification(&dir, &note("woken"));
        let (code, _, stderr) = newer.await.unwrap();
        assert_eq!(code, 2);
        assert!(
            stderr.contains("woken") && stderr.starts_with("babysit notification (not an error")
        );
        assert!(claim_notifications(&dir).is_empty());

        // a one-shot print session has no waiter: PostToolUse returns at once
        // and leaves pending notifications to the Stop hook
        queue_notification(&dir, &note("for the stop hook"));
        let mut ctx = base();
        ctx.one_shot = true;
        let started = now_ms();
        assert_eq!(handle_hook("PostToolUse", &json!({}), &mut ctx).await, 0);
        assert!(now_ms() - started < 1_000 && ctx.stderr.is_empty());
        let (_, out, _) = run("Stop", json!({}), none()).await;
        assert!(out.contains("for the stop hook"), "{out}");

        // agent: counters reset per task, soft guidance, hard stop after the grace
        let agent_env = |extra: &[(&str, &str)]| -> Env {
            let mut env: Env = [("BABYSIT_SUBAGENT", "1")]
                .iter()
                .chain(extra)
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            env.entry("BABYSIT_AGENT_REAP_AFTER".into())
                .or_insert("none".into());
            env
        };
        let env = agent_env(&[
            ("BABYSIT_AGENT_MAX_TOOL_CALLS", "5"),
            ("BABYSIT_AGENT_TEST_GRACE_MS", "0"),
        ]);
        run("Stop", json!({}), env.clone()).await;
        run("UserPromptSubmit", json!({"prompt": "task"}), env.clone()).await;
        assert_eq!(read_counters(&dir).unwrap().tool_calls, 0);
        for _ in 0..3 {
            assert_eq!(
                run(
                    "AgentPostToolUse",
                    json!({"tool_name": "Bash"}),
                    env.clone()
                )
                .await
                .1,
                ""
            );
        }
        let (_, out, _) = run(
            "AgentPostToolUse",
            json!({"tool_name": "Bash"}),
            env.clone(),
        )
        .await;
        assert!(out.contains("Wrap up"));
        let (_, out, _) = run(
            "AgentPostToolUse",
            json!({"tool_name": "Bash"}),
            env.clone(),
        )
        .await;
        assert!(out.contains("Stop calling tools"));
        // Steering (a prompt while busy) keeps the task's counters.
        run("UserPromptSubmit", json!({"prompt": "steer"}), env.clone()).await;
        assert_eq!(read_counters(&dir).unwrap().tool_calls, 5);
        let (_, out, _) = run("AgentPreToolUse", json!({"tool_name": "Bash"}), env.clone()).await;
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["continue"],
            false
        );
        // Claude ends the turn without a Stop hook: the stop marks it idle.
        assert_eq!(read_activity(&dir), Some(Activity::Idle));
        run("Stop", json!({}), env.clone()).await;
        run(
            "UserPromptSubmit",
            json!({"prompt": "next task"}),
            env.clone(),
        )
        .await;
        assert_eq!(read_counters(&dir).unwrap().tool_calls, 0);
        run("Stop", json!({}), env.clone()).await;

        // agent: Stop does not arm the reap while work it started is pending
        let mut bg = Meta {
            id: "bg".into(),
            babysit_id: "bg-1".into(),
            kind: "process".into(),
            started_at: now_ms(),
            ..Meta::default()
        };
        write_meta(&dir, &bg);
        let env = agent_env(&[("BABYSIT_AGENT_REAP_AFTER", "1h")]);
        run("Stop", json!({}), env.clone()).await;
        assert!(!dir.join("reaper").exists());
        bg.notified = true;
        write_meta(&dir, &bg);
        run("Stop", json!({}), env.clone()).await;
        assert!(dir.join("reaper").exists());

        // an exiting agent refuses new prompts and tools
        std::fs::write(dir.join("exiting"), "reap").unwrap();
        let (_, out, _) = run("UserPromptSubmit", json!({"prompt": "x"}), env.clone()).await;
        assert!(out.contains(EXITING_REFUSAL));
        let (_, out, _) = run("PreToolUse", json!({"tool_name": "Read"}), env).await;
        assert!(out.contains(EXITING_REFUSAL));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
