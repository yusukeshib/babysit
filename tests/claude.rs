#![cfg(unix)]

//! The Claude Code plugin's runtime as Claude Code runs it: `babysit claude
//! mcp` spoken to over stdio, and `babysit claude hook <Event>` with hook
//! input on stdin. This test process stands in for Claude Code (the MCP
//! server's parent and the hooks' `$CLAUDE_PID`); the sessions are real
//! babysit sessions in a temporary HOME. No `claude` is run.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_babysit")
}

fn home(label: &str) -> PathBuf {
    // Short: babysit's sockets live under HOME.
    let home = PathBuf::from(format!("/tmp/bc-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    home
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(bin());
    command
        .args(args)
        .env("HOME", home)
        .env("BABYSIT_CLAUDE_BABYSIT_BIN", bin())
        .env("BABYSIT_CLAUDE_STATE_DIR", home.join("claude-state"))
        .env("CLAUDE_PID", std::process::id().to_string())
        .env("SHELL", "/bin/sh")
        .env_remove("BABYSIT_SESSION_ID")
        .env_remove("BABYSIT_NAMESPACE")
        .env_remove("BABYSIT_DIR")
        .env_remove("BABYSIT_SUBAGENT")
        .env_remove("CLAUDE_PLUGIN_ROOT")
        .current_dir(home);
    command
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn start(home: &Path) -> Self {
        Self::spawn(command(home, &["claude", "mcp"]))
    }

    /// The MCP server under a stand-in for a one-shot `claude -p "prompt"`:
    /// a shell whose arguments read `... claude -p <prompt>` is its parent
    /// (and the Claude pid of its hooks, [`Mcp::claude_pid`]).
    fn start_one_shot(home: &Path) -> Self {
        let command = command(home, &[]);
        let mut shell = Command::new("/bin/sh");
        shell
            .args([
                "-c",
                "\"$BABYSIT_TEST_BIN\" claude mcp; exit $?",
                "claude",
                "-p",
                "use babysit_run --input-format stream-json",
            ])
            .env("BABYSIT_TEST_BIN", bin())
            .current_dir(home);
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => shell.env(key, value),
                None => shell.env_remove(key),
            };
        }
        Self::spawn(shell)
    }

    fn claude_pid(&self) -> u32 {
        self.child.id()
    }

    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next: 1,
        }
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        line
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        let line = self.line();
        let response: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("{line}"));
        assert_eq!(response["id"], id, "{line}");
        response
    }

    /// A tool call's text and isError.
    fn call(&mut self, name: &str, arguments: Value) -> (String, bool) {
        let response = self.request("tools/call", json!({"name": name, "arguments": arguments}));
        let result = &response["result"];
        (
            result["content"][0]["text"].as_str().unwrap().to_string(),
            result["isError"].as_bool().unwrap(),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hook(home: &Path, event: &str, input: Value) -> (i32, String, String) {
    hook_for(home, event, input, std::process::id())
}

/// A hook of the Claude process `claude_pid`.
fn hook_for(home: &Path, event: &str, input: Value, claude_pid: u32) -> (i32, String, String) {
    let mut child = command(home, &["claude", "hook", event])
        .env("CLAUDE_PID", claude_pid.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn mcp_protocol_and_tool_list() {
    let home = home("proto");
    let mut mcp = Mcp::start(&home);
    let init = mcp.request("initialize", json!({"protocolVersion": "2025-03-26"}));
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "babysit");
    assert_eq!(init["result"]["capabilities"], json!({"tools": {}}));
    let list = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "babysit_run",
            "babysit_check",
            "babysit_send",
            "babysit_wait",
            "babysit_kill"
        ]
    );
    let missing = mcp.request("nope/nope", json!({}));
    assert_eq!(missing["error"]["code"], -32601);
    let (text, is_error) = mcp.call("babysit_run", json!({"command": "true"}));
    assert!(
        is_error && text.contains("`description` is required"),
        "{text}"
    );
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "x", "command": "claude"}),
    );
    assert!(
        is_error && text.contains("interactive (TUI) claude"),
        "{text}"
    );
    let (text, _) = mcp.call("babysit_check", json!({"description": "list"}));
    assert_eq!(text, "No babysit sessions.");
    drop(mcp);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn processes_run_notify_and_wake_through_the_waiter_hook() {
    let home = home("proc");
    let mut mcp = Mcp::start(&home);
    mcp.request("initialize", json!({}));
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "say hi", "name": "hi", "command": "echo hi-from-test", "foreground": true, "timeout": "30s"}),
    );
    assert!(!is_error, "{text}");
    assert!(
        text.starts_with("Process hi (say hi) completed successfully"),
        "{text}"
    );
    assert!(text.contains("hi-from-test"), "{text}");

    // A background start returns at once; the waiter hook wakes "Claude"
    // with the exit notification the poller queued.
    let waiter = {
        let home = home.clone();
        std::thread::spawn(move || hook(&home, "PostToolUse", json!({})))
    };
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "background", "name": "bg", "command": "sleep 3; echo bg-done", "timeout": "1m"}),
    );
    assert!(!is_error, "{text}");
    assert!(
        text.starts_with("Process started (id: bg). [notify-on-exit]"),
        "{text}"
    );
    let started = Instant::now();
    let (code, _, stderr) = waiter.join().unwrap();
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.starts_with("babysit notification (not an error"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Process bg (background) completed successfully"),
        "{stderr}"
    );
    assert!(stderr.contains("bg-done"), "{stderr}");
    assert!(started.elapsed() < Duration::from_secs(30));

    // Reported once: the wait reports the end, no second notification.
    let (text, _) = mcp.call(
        "babysit_wait",
        json!({"description": "w", "id": "bg", "timeout": "5s"}),
    );
    assert!(text.contains("completed successfully"), "{text}");
    let (_, out, _) = hook(&home, "Stop", json!({}));
    assert_eq!(out, "");

    let (text, _) = mcp.call(
        "babysit_check",
        json!({"description": "list", "state": "all"}),
    );
    assert!(text.contains("hi  [process] exited exit=0"), "{text}");
    assert!(text.contains("bg  [process] exited exit=0"), "{text}");
    drop(mcp);
    std::fs::remove_dir_all(&home).unwrap();
}

/// `babysit claude widget` lists the running sessions this Claude started,
/// for the plugin's session band.
#[test]
fn widget_lists_running_sessions_started_here() {
    let home = home("widget");
    let widget = || -> Value {
        let out = command(&home, &["claude", "widget"]).output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };
    assert_eq!(widget(), json!({"items": []}));
    let mut mcp = Mcp::start(&home);
    mcp.request("initialize", json!({}));
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "nap for the band", "name": "nap", "command": "sleep 30", "timeout": "1m", "continueAfterStart": true}),
    );
    assert!(!is_error, "{text}");
    let out = widget();
    let items = out["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{out}");
    assert_eq!(items[0]["id"], "nap");
    assert_eq!(items[0]["kind"], "process");
    assert_eq!(items[0]["title"], "nap for the band");
    assert!(items[0]["startedAt"].as_i64().unwrap() > 0);
    assert!(items[0].get("host").is_none(), "{out}");
    let link = items[0]["link"].as_str().unwrap();
    assert!(link.starts_with("babysit://open?host="), "{link}");
    assert!(link.contains("&session=nap-"), "{link}");

    let (text, is_error) = mcp.call("babysit_kill", json!({"description": "k", "id": "nap"}));
    assert!(!is_error, "{text}");
    assert_eq!(widget(), json!({"items": []}));
    drop(mcp);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn one_shot_print_sessions_wait_inline_and_have_no_waiter() {
    // `claude -p "prompt"` ends with its turn and runs asyncRewake hooks
    // inline: every run waits inline, and the waiter hook returns at once.
    let home = home("oneshot");
    let mut mcp = Mcp::start_one_shot(&home);
    mcp.request("initialize", json!({}));
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "background", "name": "bg", "command": "sleep 2; echo bg-inline", "timeout": "1m"}),
    );
    assert!(!is_error, "{text}");
    assert!(
        text.starts_with("Process bg (background) completed successfully"),
        "{text}"
    );
    assert!(text.contains("bg-inline"), "{text}");
    let (text, is_error) = mcp.call(
        "babysit_run",
        json!({"description": "forever", "command": "sleep 100", "timeout": "none"}),
    );
    assert!(is_error && text.contains("one-shot"), "{text}");

    let started = Instant::now();
    let (code, out, stderr) = hook_for(&home, "PostToolUse", json!({}), mcp.claude_pid());
    assert_eq!((code, out.as_str(), stderr.as_str()), (0, "", ""));
    assert!(started.elapsed() < Duration::from_secs(10));
    // Reported inline: nothing is left for the Stop hook.
    let (_, out, _) = hook_for(&home, "Stop", json!({}), mcp.claude_pid());
    assert_eq!(out, "");
    drop(mcp);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn hooks_guard_and_session_start() {
    let home = home("hooks");
    let (code, out, _) = hook(
        &home,
        "PreToolUse",
        json!({"tool_name": "Bash", "tool_input": {"command": "cd x && claude --model haiku"}}),
    );
    assert_eq!(code, 0);
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    let (_, out, _) = hook(
        &home,
        "PreToolUse",
        json!({"tool_name": "Read", "tool_input": {"file_path": "x"}}),
    );
    assert_eq!(out, "");
    // Every direct Bash command is refused: shell commands go through babysit_run.
    let (_, out, _) = hook(
        &home,
        "PreToolUse",
        json!({"tool_name": "Bash", "tool_input": {"command": "claude -p hi"}}),
    );
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    // Unknown events and empty input are no-ops.
    assert_eq!(hook(&home, "Nonsense", json!({})).0, 0);
    let (code, out, _) = hook(
        &home,
        "SessionStart",
        json!({"session_id": "s1", "model": {"id": "m"}}),
    );
    assert_eq!((code, out.as_str()), (0, ""));
    let state = std::fs::read_dir(home.join("claude-state/state"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let session: Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("session.json")).unwrap())
            .unwrap();
    assert_eq!(session["sessionId"], "s1");
    assert_eq!(session["model"], "m");
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn claude_subcommands_are_hidden_and_local_only() {
    let home = home("hidden");
    let out = command(&home, &["--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(!help.lines().any(|l| l.trim_start().starts_with("claude ")));
    let out = command(&home, &["--host", "ts://x", "claude", "hook", "Stop"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be routed"));
    std::fs::remove_dir_all(&home).unwrap();
}
