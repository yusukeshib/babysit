//! The babysit MCP server (`babysit claude mcp`; stdio, newline-delimited
//! JSON-RPC): the five tools and the poller that queues notifications for
//! the hooks to deliver. Claude Code starts it as a direct child, so its
//! parent pid names the Claude process whose state directory it shares with
//! the hooks (`state`).

use super::bs::is_one_shot_claude_process;
use super::state::{remove_stale_states, state_dir_for, write_atomic};
use super::tools::{BabysitTools, ToolResult, ToolsOptions};
use super::util::Cancel;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncBufReadExt;

const PROTOCOL_VERSION: &str = "2025-06-18";
const POLL_INTERVAL_MS: u64 = 1_500;
/// The tools' names, descriptions and input schemas (pi-babysit's
/// parameters), spliced verbatim into `tools/list` to keep their order.
pub const TOOLS_JSON: &str = include_str!("tools.json");
const INSTRUCTIONS: &str = "babysit supervises shell commands and Claude agent sessions. Use babysit_run for long or background commands and for agents (profile: \"subagent\"); after a background start, end your turn: a notification wakes you.";

fn send_raw(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn send(message: Value) {
    send_raw(&message.to_string());
}

fn tool_response(id: &Value, result: ToolResult) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": result.text}], "isError": result.is_error}})
}

async fn call(tools: Arc<BabysitTools>, name: &str, args: Value, cancel: Cancel) -> ToolResult {
    let cancel = Some(&cancel);
    match name {
        "babysit_run" => tools.run(&args, cancel).await,
        "babysit_check" => tools.check(&args, cancel).await,
        "babysit_send" => tools.send(&args, cancel).await,
        "babysit_wait" => tools.wait(&args, cancel).await,
        "babysit_kill" => tools.kill(&args, cancel).await,
        other => super::tools::err(format!("Unknown tool {other}")),
    }
}

/// `babysit claude mcp [--plugin-root DIR]`.
pub async fn main(plugin_root: Option<PathBuf>) -> anyhow::Result<i32> {
    remove_stale_states();
    let parent = nix::unistd::getppid().as_raw();
    let Some(state_dir) = state_dir_for(parent) else {
        anyhow::bail!("cannot identify the Claude process (parent pid {parent})");
    };
    let _ = write_atomic(&state_dir.join("mcp.pid"), &std::process::id().to_string());
    let tools = Arc::new(BabysitTools::new(ToolsOptions {
        state_dir,
        own_session_id: std::env::var("BABYSIT_SESSION_ID")
            .ok()
            .filter(|s| !s.is_empty()),
        cwd: std::env::current_dir().unwrap_or_else(|_| "/".into()),
        plugin_root,
        one_shot: is_one_shot_claude_process(parent),
    }));
    {
        let tools = tools.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
                tools.poll().await;
            }
        });
    }
    let calls: Arc<Mutex<HashMap<String, Cancel>>> = Arc::default();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    // The quit cleanup runs in the SessionEnd hook (Claude Code stops its MCP
    // servers first); a closed stdin only ends this server.
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            send(
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}),
            );
            continue;
        };
        let id = message.get("id").cloned();
        let params = &message["params"];
        let method = message["method"].as_str().unwrap_or_default();
        match method {
            "initialize" => send(json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "babysit", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }})),
            "ping" => send(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            "tools/list" => send_raw(&format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"tools\":{}}}}}",
                id.clone().unwrap_or(Value::Null),
                minify(TOOLS_JSON)
            )),
            "tools/call" => {
                let id = id.unwrap_or(Value::Null);
                let name = params["name"].as_str().unwrap_or_default().to_string();
                let args = match &params["arguments"] {
                    Value::Null => json!({}),
                    other => other.clone(),
                };
                let cancel = Cancel::new();
                let key = id.to_string();
                calls.lock().unwrap().insert(key.clone(), cancel.clone());
                let tools = tools.clone();
                let calls = calls.clone();
                tokio::spawn(async move {
                    let result = call(tools, &name, args, cancel).await;
                    send(tool_response(&id, result));
                    calls.lock().unwrap().remove(&key);
                });
            }
            "notifications/cancelled" => {
                if let Some(cancel) = calls.lock().unwrap().get(&params["requestId"].to_string()) {
                    cancel.cancel();
                }
            }
            _ => {
                if let Some(id) = id
                    && !method.is_empty()
                    && !method.starts_with("notifications/")
                {
                    send(
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}}),
                    );
                }
            }
        }
    }
    Ok(0)
}

/// JSON text on one line, with its key order kept: whitespace outside
/// strings is dropped.
pub fn minify(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_is_valid_and_complete() {
        let tools: Vec<Value> = serde_json::from_str(TOOLS_JSON).unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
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
        let minified = minify(TOOLS_JSON);
        assert!(!minified.contains('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&minified).unwrap(),
            Value::Array(tools.clone())
        );
        assert!(minified.starts_with(r#"[{"name":"babysit_run","description":"#));
        for tool in &tools {
            assert_eq!(tool["inputSchema"]["required"][0], "description");
        }
    }
}
