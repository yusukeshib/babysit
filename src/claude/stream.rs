//! Reads a Claude agent's stream-json output (`claude -p --input-format
//! stream-json --output-format stream-json --verbose --replay-user-messages`,
//! as babysit logs it) incrementally into what the tools need: whether the
//! agent is busy, its tool calls, and the end of each task with its answer
//! and usage.
//!
//! - A run starts with `system/init`. A message written to the agent's stdin
//!   is replayed (`isReplay: true`) when Claude accepts it: the first one of a
//!   run started it, a later one is steering that joins the run.
//! - A run ends with a `result` line (`subtype` success or an error;
//!   `error_during_execution` after an interrupt).
//! - A run that ends right after starting a background process
//!   (`babysit_run` returned "Process started (id: X). [notify-on-exit]" and
//!   no later wait or kill collected X) is parked: the process-exit
//!   notification wakes the agent (a run without a message) and that run
//!   continues the same task. A task ends at its first result that is not
//!   parked.

use super::state::UsageTotals;
use super::util::parse_time_ms;
use regex::Regex;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

pub const NOTIFY_MARKER: &str = "[notify-on-exit]";
static PROCESS_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^Process started \(id: ([^)]+)\)\. \[notify-on-exit\]").expect("valid")
});
static PROCESS_END: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(completed successfully|exited with code|worker-dead|Killed |has no live babysit worker|killed)",
    )
    .expect("valid")
});
/// The first line of a message from an agent (pi-babysit's sender line).
pub static SENDER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^Message from agent "(?:[^"\\]|\\.)*" \(host [^,]*, session [^)]*\):$"#)
        .expect("valid")
});
static ANSI_CSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").expect("valid"));
static ANSI_APC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b_[^\x1b]*\x1b\\").expect("valid"));
static MCP_TOOL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__([^_].*)$").expect("valid"));
static MCP_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^.*__").expect("valid"));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid"));

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub offset: u64,
    pub summary: String,
}

#[derive(Clone, Debug)]
pub struct TaskEnd {
    /// Offset of the line that started the task (its message, or the run's init).
    pub start: u64,
    /// Offset just after the result line.
    pub end: u64,
    /// Sender line of the message that started the task (None: no sender
    /// line, such as a human).
    pub sender: Option<String>,
    /// Whether the task was started by a message at all.
    pub by_message: bool,
    pub ok: bool,
    pub subtype: String,
    pub interrupted: bool,
    pub parked: bool,
    pub text: String,
    pub turns: u64,
    pub settled_at: Option<i64>,
    /// Cumulative usage of the agent process at this result.
    pub cumulative: UsageTotals,
    /// Usage of this run alone.
    pub run: UsageTotals,
}

#[derive(Clone, Debug)]
struct OpenRun {
    start: u64,
    messages: u64,
    assistant_ids: HashSet<String>,
    last_text: String,
    parked: BTreeMap<String, u64>,
}

impl OpenRun {
    fn new(start: u64) -> Self {
        Self {
            start,
            messages: 0,
            assistant_ids: HashSet::new(),
            last_text: String::new(),
            parked: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct OpenTask {
    start: u64,
    sender: Option<String>,
    by_message: bool,
    turns: u64,
}

fn usage_of_models(models: &Value) -> UsageTotals {
    let mut totals = UsageTotals::default();
    let Some(models) = models.as_object() else {
        return totals;
    };
    for value in models.values() {
        let n = |key: &str| value.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        totals.input += n("inputTokens");
        totals.output += n("outputTokens");
        totals.cache_read += n("cacheReadInputTokens");
        totals.cache_write += n("cacheCreationInputTokens");
        totals.cost += n("costUSD");
    }
    totals
}

fn text_of_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// The tool's own name for an MCP tool name such as
/// `mcp__plugin_babysit_babysit__babysit_run`.
pub fn short_tool_name(name: &str) -> String {
    if name.starts_with("mcp__")
        && let Some(captures) = MCP_TOOL.captures(name)
    {
        return MCP_PREFIX.replace(&captures[1], "").into_owned();
    }
    name.to_string()
}

pub fn summarize_tool_call(name: &str, input: &Value) -> String {
    let short = short_tool_name(name);
    let pick = [
        "description",
        "command",
        "file_path",
        "path",
        "pattern",
        "query",
        "url",
        "id",
        "task",
        "prompt",
    ]
    .iter()
    .find_map(|key| input.get(*key).and_then(Value::as_str));
    let detail = pick
        .map(|text| WHITESPACE.replace_all(text, " ").into_owned())
        .unwrap_or_default();
    if detail.is_empty() {
        return short;
    }
    if detail.chars().count() > 100 {
        let cut: String = detail.chars().take(99).collect();
        format!("{short}: {cut}…")
    } else {
        format!("{short}: {detail}")
    }
}

#[derive(Clone, Debug, Default)]
pub struct AgentLog {
    /// Bytes consumed (complete lines only).
    pub offset: u64,
    partial: String,
    pub results: Vec<TaskEnd>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_total: u64,
    pub model: Option<String>,
    pub session_id: Option<String>,
    /// MCP servers from the latest init (name → status).
    pub mcp_servers: BTreeMap<String, String>,
    pub plugins: Vec<String>,
    pub init_seen: bool,
    run: Option<OpenRun>,
    task: Option<OpenTask>,
    tool_names: HashMap<String, String>,
    /// Last assistant text (diagnostics for an agent that died).
    pub last_text: String,
    /// Non-JSON output lines (Claude's stderr, errors), newest last.
    pub other_lines: Vec<String>,
    /// Offset of the latest accepted message (replayed user line).
    pub last_message_offset: Option<u64>,
}

impl AgentLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes of the unfinished last line held back.
    pub fn pending_bytes(&self) -> u64 {
        self.partial.len() as u64
    }

    /// Whether a run is in progress (a message was accepted and its result
    /// has not come).
    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    /// Whether the latest run ended parked (the task waits for a background
    /// process).
    pub fn parked(&self) -> bool {
        !self.busy() && self.results.last().is_some_and(|r| r.parked)
    }

    /// Feed log text that starts at byte `start` (None: the end of what was
    /// fed before).
    pub fn feed(&mut self, text: &str, start: Option<u64>) {
        let expected = self.offset + self.pending_bytes();
        let start = start.unwrap_or(expected);
        if start != expected {
            // A gap (the reader skipped): drop the partial line.
            self.partial.clear();
            self.offset = start;
        }
        let mut data = std::mem::take(&mut self.partial);
        data.push_str(text);
        let mut line_start = self.offset;
        let mut rest = data.as_str();
        while let Some(newline) = rest.find('\n') {
            let line = &rest[..newline];
            let end = line_start + line.len() as u64 + 1;
            self.line(line, line_start, end);
            line_start = end;
            rest = &rest[newline + 1..];
        }
        self.offset = line_start;
        self.partial = rest.to_string();
    }

    fn line(&mut self, raw: &str, start: u64, end: u64) {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if !line.starts_with('{') {
            let stripped = ANSI_CSI.replace_all(line, "");
            let stripped = ANSI_APC.replace_all(&stripped, "");
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                self.other_lines.push(trimmed.to_string());
                if self.other_lines.len() > 20 {
                    self.other_lines.remove(0);
                }
            }
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match event["type"].as_str() {
            Some("system") => {
                if event["subtype"] == "init" {
                    self.init_seen = true;
                    if let Some(model) = event["model"].as_str() {
                        self.model = Some(model.to_string());
                    }
                    if let Some(id) = event["session_id"].as_str() {
                        self.session_id = Some(id.to_string());
                    }
                    if let Some(servers) = event["mcp_servers"].as_array() {
                        self.mcp_servers.clear();
                        for server in servers {
                            if let Some(name) = server["name"].as_str() {
                                let status = match &server["status"] {
                                    Value::Null => String::new(),
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                };
                                self.mcp_servers.insert(name.to_string(), status);
                            }
                        }
                    }
                    if let Some(plugins) = event["plugins"].as_array() {
                        self.plugins = plugins
                            .iter()
                            .map(|plugin| match &plugin["name"] {
                                Value::String(name) => name.clone(),
                                _ => match plugin {
                                    Value::String(name) => name.clone(),
                                    other => other.to_string(),
                                },
                            })
                            .filter(|name| !name.is_empty())
                            .collect();
                    }
                    if self.run.is_none() {
                        self.run = Some(OpenRun::new(start));
                    }
                }
            }
            Some("user") => {
                let content = &event["message"]["content"];
                if event["isReplay"] == true {
                    self.last_message_offset = Some(start);
                    let run = self.run.get_or_insert_with(|| OpenRun::new(start));
                    run.messages += 1;
                    if run.messages == 1 {
                        // A message that starts a run starts a task.
                        let text = text_of_content(content);
                        let first = text.split('\n').next().unwrap_or_default();
                        self.task = Some(OpenTask {
                            start,
                            sender: SENDER_LINE.is_match(first).then(|| first.to_string()),
                            by_message: true,
                            turns: 0,
                        });
                        run.parked.clear();
                    }
                    return;
                }
                let Some(parts) = content.as_array() else {
                    return;
                };
                for part in parts {
                    if part["type"] != "tool_result" {
                        continue;
                    }
                    let Some(tool_use_id) = part["tool_use_id"].as_str() else {
                        continue;
                    };
                    let Some(name) = self.tool_names.get(tool_use_id) else {
                        continue;
                    };
                    let Some(run) = self.run.as_mut() else {
                        continue;
                    };
                    let text = text_of_content(&part["content"]);
                    if name == "babysit_run" {
                        if let Some(captures) = PROCESS_START.captures(&text) {
                            *run.parked.entry(captures[1].to_string()).or_insert(0) += 1;
                        }
                    } else if name == "babysit_wait" || name == "babysit_kill" {
                        let ended = PROCESS_END.is_match(&text);
                        run.parked
                            .retain(|id, _| !(text.contains(id.as_str()) && ended));
                    }
                }
            }
            Some("assistant") => {
                let message = &event["message"];
                if message.is_null() {
                    return;
                }
                let run = self.run.get_or_insert_with(|| OpenRun::new(start));
                let id = message["id"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| start.to_string());
                if run.assistant_ids.insert(id)
                    && let Some(task) = self.task.as_mut()
                {
                    task.turns += 1;
                }
                if let Some(model) = message["model"].as_str() {
                    self.model = Some(model.to_string());
                }
                if let Some(parts) = message["content"].as_array() {
                    for part in parts {
                        if part["type"] == "tool_use"
                            && let Some(name) = part["name"].as_str()
                        {
                            if let Some(id) = part["id"].as_str() {
                                self.tool_names
                                    .insert(id.to_string(), short_tool_name(name));
                            }
                            self.tool_calls.push(ToolCall {
                                offset: start,
                                summary: summarize_tool_call(name, &part["input"]),
                            });
                            self.tool_call_total += 1;
                            if self.tool_calls.len() > 500 {
                                let excess = self.tool_calls.len() - 500;
                                self.tool_calls.drain(..excess);
                            }
                        } else if part["type"] == "text"
                            && let Some(text) = part["text"].as_str()
                            && !text.trim().is_empty()
                        {
                            run.last_text = text.to_string();
                            self.last_text = text.to_string();
                        }
                    }
                }
            }
            Some("result") => {
                let run = self.run.take().unwrap_or_else(|| OpenRun::new(start));
                let subtype = event["subtype"].as_str().unwrap_or("unknown").to_string();
                let interrupted = subtype == "error_during_execution";
                let ok = event["is_error"] != true && subtype == "success";
                let parked = ok && !run.parked.is_empty();
                let task = self.task.clone().unwrap_or(OpenTask {
                    start: run.start,
                    sender: None,
                    by_message: false,
                    turns: run.assistant_ids.len() as u64,
                });
                let result_text = event["result"].as_str().unwrap_or_default();
                let errors = event["errors"]
                    .as_array()
                    .map(|errors| {
                        errors
                            .iter()
                            .map(|e| match e {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let text = if !result_text.is_empty() {
                    result_text.to_string()
                } else if !run.last_text.is_empty() {
                    run.last_text.clone()
                } else {
                    errors
                };
                self.results.push(TaskEnd {
                    start: task.start,
                    end,
                    sender: task.sender,
                    by_message: task.by_message,
                    ok,
                    subtype,
                    interrupted,
                    parked,
                    text,
                    turns: task.turns,
                    settled_at: event["written_at"].as_str().and_then(parse_time_ms),
                    cumulative: usage_of_models(&event["modelUsage"]),
                    run: usage_of_models(&event["model_usage_since_last_result"]),
                });
                if self.results.len() > 200 {
                    let excess = self.results.len() - 200;
                    self.results.drain(..excess);
                }
                // A parked run keeps its task open for the run its notification wakes.
                if !parked {
                    self.task = None;
                }
            }
            _ => {}
        }
    }

    /// The first task end after `offset` that is not parked (the answer to a
    /// message sent at `offset`).
    pub fn settled_after(&self, offset: u64) -> Option<&TaskEnd> {
        self.results.iter().find(|r| r.end > offset && !r.parked)
    }

    /// The latest settled task.
    pub fn latest_settled(&self) -> Option<&TaskEnd> {
        self.results.iter().rev().find(|r| !r.parked)
    }

    /// Tool calls since `offset`.
    pub fn tool_calls_since(&self, offset: u64) -> Vec<&ToolCall> {
        self.tool_calls
            .iter()
            .filter(|c| c.offset >= offset)
            .collect()
    }

    /// Cumulative usage at the latest result.
    pub fn cumulative_usage(&self) -> UsageTotals {
        self.results
            .last()
            .map(|r| r.cumulative)
            .unwrap_or_default()
    }
}

/// Parse a whole log text (tests).
pub fn parse_log(text: &str) -> AgentLog {
    let mut log = AgentLog::new();
    log.feed(text, Some(0));
    log
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/claude/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-8
    }

    #[test]
    fn two_tasks_cumulative_and_per_run_usage() {
        let log = parse_log(&fixture("claude-two-tasks.jsonl"));
        assert_eq!(log.results.len(), 2);
        assert!(!log.busy());
        let (first, second) = (&log.results[0], &log.results[1]);
        assert!(first.ok);
        assert_eq!(first.text, "done");
        assert_eq!(second.text, "second");
        // total_cost_usd and modelUsage are cumulative; model_usage_since_last_result is per run.
        assert!(close(second.cumulative.cost, 0.00528046));
        assert!(close(second.run.cost, 0.00033052));
        assert!(close(
            first.cumulative.cost + second.run.cost,
            second.cumulative.cost
        ));
        assert!(log.tool_call_total >= 3);
        assert_eq!(log.model.as_deref(), Some("claude-haiku-5-5"));
        assert!(first.settled_at.is_some());
    }

    #[test]
    fn replayed_messages_steering_and_interrupt() {
        let log = parse_log(&fixture("claude-replay-steer-interrupt.jsonl"));
        let subtypes: Vec<&str> = log.results.iter().map(|r| r.subtype.as_str()).collect();
        assert_eq!(
            subtypes,
            ["success", "success", "error_during_execution", "success"]
        );
        let [first, steered, interrupted, after] = &log.results[..] else {
            panic!()
        };
        assert_eq!(first.text, "FIRST");
        assert!(first.by_message);
        // The steering message did not start a new task: one result for both messages.
        assert!(steered.text.contains("STEERED"));
        assert!(interrupted.interrupted && !interrupted.ok);
        assert_eq!(after.text, "AFTER");
        assert!(
            log.settled_after(first.end)
                .unwrap()
                .text
                .contains("STEERED")
        );
        assert_eq!(log.latest_settled().unwrap().text, "AFTER");
    }

    #[test]
    fn incremental_feeding_matches_whole() {
        let text = fixture("claude-replay-steer-interrupt.jsonl");
        let whole = parse_log(&text);
        let mut log = AgentLog::new();
        let mut busy_seen = false;
        let mut at = 0;
        while at < text.len() {
            let mut end = (at + 777).min(text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            log.feed(&text[at..end], None);
            busy_seen |= log.busy();
            at = end;
        }
        assert!(busy_seen);
        let ends = |l: &AgentLog| l.results.iter().map(|r| r.end).collect::<Vec<_>>();
        assert_eq!(ends(&log), ends(&whole));
        assert_eq!(log.offset, text.len() as u64);
    }

    fn line(value: Value) -> String {
        format!("{value}\n")
    }
    fn init() -> String {
        line(
            json!({"type":"system","subtype":"init","model":"m","mcp_servers":[{"name":"plugin:babysit:babysit","status":"connected"}]}),
        )
    }
    fn replay(text: &str) -> String {
        line(
            json!({"type":"user","isReplay":true,"message":{"role":"user","content":[{"type":"text","text":text}]}}),
        )
    }
    fn tool_use(id: &str, name: &str, input: Value) -> String {
        line(
            json!({"type":"assistant","message":{"id":format!("msg-{id}"),"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}}),
        )
    }
    fn tool_result(id: &str, text: &str) -> String {
        line(
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":[{"type":"text","text":text}]}]}}),
        )
    }
    fn say(id: &str, text: &str) -> String {
        line(
            json!({"type":"assistant","message":{"id":id,"content":[{"type":"text","text":text}]}}),
        )
    }
    fn result(text: &str) -> String {
        line(json!({"type":"result","subtype":"success","is_error":false,"result":text}))
    }

    #[test]
    fn parked_run_is_settled_by_the_woken_run() {
        let sender = r#"Message from agent "lead" (host ts://a, session s1):"#;
        let text = [
            init(),
            replay(&format!("{sender}\n\nRun it")),
            tool_use(
                "t1",
                "mcp__plugin_babysit_babysit__babysit_run",
                json!({"description":"x","command":"sleep 5"}),
            ),
            tool_result(
                "t1",
                "Process started (id: sleep-1). [notify-on-exit]\nDescription: x",
            ),
            say("m2", "Waiting."),
            result("Waiting."),
            init(),
            say("m3", "It finished: ok"),
            result("It finished: ok"),
        ]
        .concat();
        let log = parse_log(&text);
        assert_eq!(
            log.results.iter().map(|r| r.parked).collect::<Vec<_>>(),
            [true, false]
        );
        let settled = log.settled_after(0).unwrap();
        assert_eq!(settled.text, "It finished: ok");
        assert_eq!(settled.sender.as_deref(), Some(sender));
        assert!(settled.by_message);
        assert_eq!(log.mcp_servers["plugin:babysit:babysit"], "connected");
    }

    #[test]
    fn a_start_collected_by_a_later_wait_is_not_parked() {
        let text = [
            init(),
            replay("go"),
            tool_use(
                "t1",
                "mcp__plugin_babysit_babysit__babysit_run",
                json!({"command":"true"}),
            ),
            tool_result("t1", "Process started (id: p). [notify-on-exit]"),
            tool_use(
                "t2",
                "mcp__plugin_babysit_babysit__babysit_wait",
                json!({"id":"p"}),
            ),
            tool_result("t2", "Process p completed successfully after 1s."),
            result("done"),
        ]
        .concat();
        assert!(!parse_log(&text).results[0].parked);
    }

    #[test]
    fn tool_names_and_summaries() {
        assert_eq!(
            short_tool_name("mcp__plugin_babysit_babysit__babysit_run"),
            "babysit_run"
        );
        assert_eq!(short_tool_name("Bash"), "Bash");
        assert_eq!(
            summarize_tool_call("Bash", &json!({"command":"echo  1\n echo 2"})),
            "Bash: echo 1 echo 2"
        );
        assert_eq!(summarize_tool_call("Read", &json!({})), "Read");
    }
}
