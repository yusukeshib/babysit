//! Agent-side limits: a Claude agent started by babysit_run enforces its own
//! task budget, time warning and idle reap through its hooks, so they hold
//! after the session that started it is gone. The launcher hands them over in
//! the environment (`agent_env`); nothing else watches them.
//!
//! Budget (`maxCost`, `maxTurns`, `maxToolCalls`, `maxUsageTokens`), per task:
//!   - A task starts with a message the agent receives while idle
//!     (UserPromptSubmit outside a turn); its counters are reset then.
//!     Steering and the runs woken by notifications belong to the running task.
//!   - Tool calls are counted in PostToolUse. Turns (model calls), usage
//!     tokens and cost come from the transcript (`transcript_path`): each
//!     assistant message counts once. Cost is estimated from the tokens at the
//!     model's rate, learned from the agent's own earlier `result` lines
//!     (exact per model) or, before the first one, from list prices per model
//!     family.
//!   - At 80 % of a limit the agent is told once to wrap up
//!     (additionalContext). Reaching a limit tells it to stop calling tools
//!     and answer, and starts the hard grace. After the grace, tool calls are
//!     refused and the turn is stopped (`continue: false`).
//!
//! Time warning: babysit stops the worker at its absolute timeout, measured
//! from launch. When 80 % has elapsed a running task is told once to finish;
//! a task that starts inside that window is told at its start unless its
//! message already states the remaining time (TIME_NOTE_PREFIX).

use super::bs::agent_env;
use super::state::{SubagentBudget, read_json, write_atomic};
use super::util::{fmt_duration, iso_seconds, js_num, parse_duration_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const SOFT_RATIO: f64 = 0.8;
pub const BUDGET_GRACE_MS: i64 = 90_000;
/// Tests only: replaces BUDGET_GRACE_MS (milliseconds).
pub const TEST_GRACE_ENV: &str = "BABYSIT_AGENT_TEST_GRACE_MS";
pub const TIME_WARNING_RATIO: f64 = 0.8;
pub const TIME_NOTE_PREFIX: &str = "Time limit: this worker is stopped at ";

/// A snapshot of the environment (tests pass their own).
pub type Env = HashMap<String, String>;

pub fn process_env() -> Env {
    std::env::vars().collect()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentLimits {
    pub budget: Option<SubagentBudget>,
    pub timeout_ms: Option<i64>,
    pub reap_after_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BudgetUsage {
    pub cost: f64,
    pub turns: f64,
    pub tool_call_count: f64,
    pub usage_tokens: f64,
}

/// Whether this process is a babysit Claude agent.
pub fn is_agent(env: &Env) -> bool {
    env.get(agent_env::SUBAGENT).map(String::as_str) == Some("1")
}

fn positive(env: &Env, name: &str) -> Option<f64> {
    env.get(name)
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

pub fn read_limits(env: &Env) -> AgentLimits {
    let budget = SubagentBudget {
        max_cost: positive(env, agent_env::MAX_COST),
        max_turns: positive(env, agent_env::MAX_TURNS),
        max_tool_calls: positive(env, agent_env::MAX_TOOL_CALLS),
        max_usage_tokens: positive(env, agent_env::MAX_USAGE_TOKENS),
    };
    let timeout_ms =
        parse_duration_ms(env.get(agent_env::TIMEOUT).map(String::as_str)).filter(|ms| *ms != 0);
    let reap_raw = env
        .get(agent_env::REAP_AFTER)
        .map(String::as_str)
        .unwrap_or("120s");
    let reap_ms = if matches!(
        reap_raw.trim().to_ascii_lowercase().as_str(),
        "none" | "off"
    ) {
        None
    } else {
        parse_duration_ms(Some(reap_raw))
    };
    AgentLimits {
        budget: (!budget.is_empty()).then_some(budget),
        timeout_ms,
        reap_after_ms: reap_ms.filter(|ms| *ms != 0),
    }
}

/// The environment that hands limits to an agent (unset limits are omitted),
/// in a stable order.
pub fn limits_env(
    budget: Option<&SubagentBudget>,
    timeout_ms: Option<i64>,
    reap_after: &str,
) -> Vec<(String, String)> {
    let mut env = vec![
        (agent_env::SUBAGENT.to_string(), "1".to_string()),
        (agent_env::REAP_AFTER.to_string(), reap_after.to_string()),
    ];
    if let Some(ms) = timeout_ms.filter(|ms| *ms > 0) {
        env.push((agent_env::TIMEOUT.into(), format!("{ms}ms")));
    }
    if let Some(budget) = budget {
        for (name, value) in [
            (agent_env::MAX_COST, budget.max_cost),
            (agent_env::MAX_TURNS, budget.max_turns),
            (agent_env::MAX_TOOL_CALLS, budget.max_tool_calls),
            (agent_env::MAX_USAGE_TOKENS, budget.max_usage_tokens),
        ] {
            if let Some(value) = value {
                env.push((name.to_string(), js_num(value)));
            }
        }
    }
    env
}

fn at_least_one_ceil(value: f64) -> f64 {
    value.ceil().max(1.0)
}

pub fn budget_violation(usage: &BudgetUsage, budget: Option<&SubagentBudget>) -> Option<String> {
    let budget = budget?;
    if let Some(max) = budget.max_cost
        && usage.cost >= max
    {
        return Some(format!("cost ${:.4} reached maxCost ${max:.4}", usage.cost));
    }
    if let Some(max) = budget.max_turns
        && usage.turns >= max
    {
        return Some(format!(
            "{} turns reached maxTurns {}",
            js_num(usage.turns),
            js_num(max)
        ));
    }
    if let Some(max) = budget.max_tool_calls
        && usage.tool_call_count >= max
    {
        return Some(format!(
            "{} tool calls reached maxToolCalls {}",
            js_num(usage.tool_call_count),
            js_num(max)
        ));
    }
    if let Some(max) = budget.max_usage_tokens
        && usage.usage_tokens >= max
    {
        return Some(format!(
            "{} usage tokens reached maxUsageTokens {}",
            js_num(usage.usage_tokens),
            js_num(max)
        ));
    }
    None
}

pub fn budget_soft_violation(
    usage: &BudgetUsage,
    budget: Option<&SubagentBudget>,
    ratio: f64,
) -> Option<String> {
    let budget = budget?;
    let percent = (ratio * 100.0).round();
    if let Some(max) = budget.max_cost
        && usage.cost >= max * ratio
    {
        return Some(format!(
            "cost ${:.4} reached {percent}% of maxCost ${max:.4}",
            usage.cost
        ));
    }
    if let Some(max) = budget.max_turns
        && usage.turns >= at_least_one_ceil(max * ratio)
    {
        return Some(format!(
            "{} turns reached {percent}% of maxTurns {}",
            js_num(usage.turns),
            js_num(max)
        ));
    }
    if let Some(max) = budget.max_tool_calls
        && usage.tool_call_count >= at_least_one_ceil(max * ratio)
    {
        return Some(format!(
            "{} tool calls reached {percent}% of maxToolCalls {}",
            js_num(usage.tool_call_count),
            js_num(max)
        ));
    }
    if let Some(max) = budget.max_usage_tokens
        && usage.usage_tokens >= at_least_one_ceil(max * ratio)
    {
        return Some(format!(
            "{} usage tokens reached {percent}% of maxUsageTokens {}",
            js_num(usage.usage_tokens),
            js_num(max)
        ));
    }
    None
}

pub fn time_warning_due(deadline_at: Option<i64>, timeout_ms: Option<i64>, now: i64) -> bool {
    let (Some(deadline), Some(timeout)) = (deadline_at, timeout_ms) else {
        return false;
    };
    if timeout <= 0 {
        return false;
    }
    (now as f64) >= deadline as f64 - timeout as f64 * (1.0 - TIME_WARNING_RATIO) && now < deadline
}

pub fn time_warning(deadline_at: i64, now: i64) -> String {
    format!(
        "Time check: about {} remain before this worker is stopped at {}. Finish now, or give your final answer and state what remains unfinished.",
        fmt_duration(deadline_at - now),
        iso_seconds(deadline_at)
    )
}

/// The time note a task message carries (the launcher adds it).
pub fn time_note(deadline_at: Option<i64>, timeout_ms: Option<i64>, now: i64) -> Option<String> {
    let (deadline, timeout) = (deadline_at?, timeout_ms?);
    Some(
        [
            format!(
                "{TIME_NOTE_PREFIX}{} (its {} timeout);",
                iso_seconds(deadline),
                fmt_duration(timeout)
            ),
            format!("about {} remain now.", fmt_duration(deadline - now)),
            "Use the time the task needs, but give your final answer before then: unfinished work is lost when the worker stops.".into(),
            "`date -u` shows the current time.".into(),
        ]
        .join(" "),
    )
}

// ---------------------------------------------------------------------------
// cost estimate
// ---------------------------------------------------------------------------

/// Token counts, weighted relative to the input price (Anthropic's price
/// structure).
#[derive(Clone, Copy, Debug, Default)]
pub struct TokenCounts {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}

pub fn weighted_units(t: &TokenCounts) -> f64 {
    t.input + t.output * 5.0 + t.cache_read * 0.1 + t.cache_write_5m * 1.25 + t.cache_write_1h * 2.0
}

/// List input price per token by model family, used before a result reports
/// the exact rate.
pub fn fallback_rate(model: Option<&str>) -> f64 {
    let m = model.unwrap_or_default().to_lowercase();
    if m.contains("haiku") {
        1e-6
    } else if m.contains("sonnet") {
        3e-6
    } else {
        5e-6
    }
}

/// Input price per token per model from a `result` line's
/// `model_usage_since_last_result` (or `modelUsage`): costUSD divided by its
/// weighted tokens.
pub fn rates_from_result(result: &Value) -> BTreeMap<String, f64> {
    let mut rates = BTreeMap::new();
    let models = match &result["model_usage_since_last_result"] {
        Value::Null => &result["modelUsage"],
        other => other,
    };
    let Some(models) = models.as_object() else {
        return rates;
    };
    for (model, u) in models {
        let n = |key: &str| u.get(key).and_then(Value::as_f64);
        let write_1h = n("cacheCreationEphemeral1hInputTokens").unwrap_or(0.0);
        let write_5m = n("cacheCreationEphemeral5mInputTokens")
            .unwrap_or_else(|| (n("cacheCreationInputTokens").unwrap_or(0.0) - write_1h).max(0.0));
        let units = weighted_units(&TokenCounts {
            input: n("inputTokens").unwrap_or(0.0),
            output: n("outputTokens").unwrap_or(0.0),
            cache_read: n("cacheReadInputTokens").unwrap_or(0.0),
            cache_write_5m: write_5m,
            cache_write_1h: write_1h,
        });
        if let Some(cost) = n("costUSD")
            && units > 0.0
            && cost > 0.0
        {
            rates.insert(model.clone(), cost / units);
        }
    }
    rates
}

// ---------------------------------------------------------------------------
// per-task counters (limits.json in the agent's state directory)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskCounters {
    /// When the task started (ms).
    #[serde(default)]
    pub task_started_at: i64,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub usage_tokens: f64,
    #[serde(default)]
    pub cost: f64,
    /// Transcript bytes already read.
    #[serde(default)]
    pub transcript_offset: u64,
    /// Assistant message ids counted in this task.
    #[serde(default)]
    pub message_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_sent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_warned: Option<bool>,
    /// Learned input price per token per model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rates: Option<BTreeMap<String, f64>>,
}

pub fn counters_file(dir: &Path) -> PathBuf {
    dir.join("limits.json")
}

pub fn read_counters(dir: &Path) -> Option<TaskCounters> {
    read_json(&counters_file(dir))
}

pub fn write_counters(dir: &Path, counters: &TaskCounters) {
    if let Ok(text) = serde_json::to_string(counters) {
        let _ = write_atomic(&counters_file(dir), &text);
    }
}

pub fn new_task(previous: Option<&TaskCounters>, now: i64, transcript_offset: u64) -> TaskCounters {
    TaskCounters {
        task_started_at: now,
        transcript_offset,
        rates: previous.and_then(|p| p.rates.clone()),
        time_warned: previous.and_then(|p| p.time_warned),
        ..TaskCounters::default()
    }
}

/// Add the assistant messages appended to the transcript since the last read
/// (each message id once) to the task's turns, tokens and cost.
pub fn read_transcript(counters: &mut TaskCounters, transcript_path: Option<&str>) {
    let Some(path) = transcript_path.filter(|p| !p.is_empty()) else {
        return;
    };
    let Ok(size) = std::fs::metadata(path).map(|m| m.len()) else {
        return;
    };
    if size < counters.transcript_offset {
        counters.transcript_offset = 0;
    }
    if size == counters.transcript_offset {
        return;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return;
    };
    let mut buffer = vec![0u8; (size - counters.transcript_offset) as usize];
    if file
        .seek(SeekFrom::Start(counters.transcript_offset))
        .is_err()
        || file.read_exact(&mut buffer).is_err()
    {
        return;
    }
    let Some(last_newline) = buffer.iter().rposition(|b| *b == b'\n') else {
        return;
    };
    counters.transcript_offset += last_newline as u64 + 1;
    let text = String::from_utf8_lossy(&buffer[..last_newline]);
    let mut seen: HashSet<String> = counters.message_ids.iter().cloned().collect();
    for line in text.split('\n') {
        if !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let message = &entry["message"];
        let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if entry["type"] != "assistant" || seen.contains(id) {
            continue;
        }
        seen.insert(id.to_string());
        counters.message_ids.push(id.to_string());
        counters.turns += 1;
        let usage = &message["usage"];
        let n = |value: &Value| value.as_f64().filter(|v| v.is_finite()).unwrap_or(0.0);
        let write_1h = n(&usage["cache_creation"]["ephemeral_1h_input_tokens"]);
        let write = n(&usage["cache_creation_input_tokens"]);
        let tokens = TokenCounts {
            input: n(&usage["input_tokens"]),
            output: n(&usage["output_tokens"]),
            cache_read: n(&usage["cache_read_input_tokens"]),
            cache_write_1h: write_1h,
            cache_write_5m: (write - write_1h).max(0.0),
        };
        counters.usage_tokens += tokens.input + tokens.output + tokens.cache_read + write;
        let model = message["model"].as_str();
        let rate = model
            .and_then(|m| counters.rates.as_ref()?.get(m).copied())
            .filter(|r| *r != 0.0)
            .unwrap_or_else(|| fallback_rate(model));
        counters.cost += weighted_units(&tokens) * rate;
    }
    if counters.message_ids.len() > 2000 {
        let excess = counters.message_ids.len() - 2000;
        counters.message_ids.drain(..excess);
    }
}

pub fn budget_usage(counters: &TaskCounters) -> BudgetUsage {
    BudgetUsage {
        cost: counters.cost,
        turns: counters.turns as f64,
        tool_call_count: counters.tool_calls as f64,
        usage_tokens: counters.usage_tokens,
    }
}

pub fn grace_ms(env: &Env) -> i64 {
    env.get(TEST_GRACE_ENV)
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map_or(BUDGET_GRACE_MS, |v| v as i64)
}

#[derive(Clone, Debug, PartialEq)]
pub enum LimitAction {
    None,
    Context(String),
    Stop(String),
}

/// What the counters call for now: nothing, guidance for the model, or a
/// hard stop (the grace after a reached limit is over). Updates the
/// counters' flags.
pub fn limit_action(
    counters: &mut TaskCounters,
    limits: &AgentLimits,
    now: i64,
    grace: i64,
    deadline_at: Option<i64>,
) -> LimitAction {
    let usage = budget_usage(counters);
    if let Some(hard_at) = counters.hard_at {
        if now >= hard_at + grace {
            return LimitAction::Stop(format!(
                "Budget limit reached ({}); the grace period is over, so this task is stopped.",
                counters.hard_reason.as_deref().unwrap_or_default()
            ));
        }
        return LimitAction::None;
    }
    if let Some(hard) = budget_violation(&usage, limits.budget.as_ref()) {
        counters.hard_at = Some(now);
        counters.hard_reason = Some(hard.clone());
        return LimitAction::Context(format!(
            "babysit budget: {hard}. Stop calling tools now and give your final answer: what you did, what you found, and what remains. The task is stopped in {}.",
            fmt_duration(grace)
        ));
    }
    let mut notes = Vec::new();
    if counters.soft_sent != Some(true)
        && let Some(soft) = budget_soft_violation(&usage, limits.budget.as_ref(), SOFT_RATIO)
    {
        counters.soft_sent = Some(true);
        notes.push(format!(
            "babysit budget: {soft}. Wrap up: finish the essential part and give your final answer soon."
        ));
    }
    if counters.time_warned != Some(true)
        && time_warning_due(deadline_at, limits.timeout_ms, now)
        && let Some(deadline) = deadline_at
    {
        counters.time_warned = Some(true);
        notes.push(time_warning(deadline, now));
    }
    if notes.is_empty() {
        LimitAction::None
    } else {
        LimitAction::Context(notes.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(String, String)]) -> Env {
        pairs.iter().cloned().collect()
    }

    #[test]
    fn env_round_trip_violations_and_actions() {
        let budget = SubagentBudget {
            max_turns: Some(5.0),
            max_cost: Some(0.5),
            ..SubagentBudget::default()
        };
        let pairs = limits_env(Some(&budget), Some(60_000), "30s");
        assert_eq!(pairs[2], ("BABYSIT_AGENT_TIMEOUT".into(), "60000ms".into()));
        let limits = read_limits(&env(&pairs));
        assert_eq!(limits.budget, Some(budget));
        assert_eq!(limits.timeout_ms, Some(60_000));
        assert_eq!(limits.reap_after_ms, Some(30_000));
        let mut none = env(&pairs);
        none.insert("BABYSIT_AGENT_REAP_AFTER".into(), "none".into());
        assert_eq!(read_limits(&none).reap_after_ms, None);
        assert_eq!(read_limits(&Env::new()).reap_after_ms, Some(120_000));
        let usage = |turns: f64| BudgetUsage {
            turns,
            ..BudgetUsage::default()
        };
        assert!(
            budget_violation(&usage(5.0), limits.budget.as_ref())
                .unwrap()
                .contains("maxTurns")
        );
        assert_eq!(
            budget_soft_violation(&usage(4.0), limits.budget.as_ref(), SOFT_RATIO).unwrap(),
            "4 turns reached 80% of maxTurns 5"
        );

        let mut counters = new_task(None, 0, 0);
        counters.turns = 4;
        assert!(matches!(
            limit_action(&mut counters, &limits, 1_000, 10_000, None),
            LimitAction::Context(_)
        ));
        assert_eq!(
            limit_action(&mut counters, &limits, 1_100, 10_000, None),
            LimitAction::None
        );
        counters.turns = 5;
        match limit_action(&mut counters, &limits, 2_000, 10_000, None) {
            LimitAction::Context(text) => {
                assert!(text.contains("Stop calling tools") && text.contains("10s"))
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            limit_action(&mut counters, &limits, 5_000, 10_000, None),
            LimitAction::None
        );
        assert!(matches!(
            limit_action(&mut counters, &limits, 12_000, 10_000, None),
            LimitAction::Stop(_)
        ));
    }

    #[test]
    fn time_warning_window_and_note() {
        assert!(!time_warning_due(Some(100_000), Some(100_000), 79_000));
        assert!(time_warning_due(Some(100_000), Some(100_000), 81_000));
        assert!(!time_warning_due(Some(100_000), Some(100_000), 100_001));
        let note = time_note(Some(18_000_000), Some(18_000_000), 60_000).unwrap();
        assert!(note.starts_with("Time limit: this worker is stopped at 1970-01-01T05:00:00Z (its 5h00m timeout); about 4h59m remain now."));
        let mut counters = new_task(None, 0, 0);
        let limits = AgentLimits {
            timeout_ms: Some(100_000),
            ..AgentLimits::default()
        };
        match limit_action(&mut counters, &limits, 85_000, 0, Some(100_000)) {
            LimitAction::Context(text) => assert!(text.starts_with("Time check: about 15s remain")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            limit_action(&mut counters, &limits, 86_000, 0, Some(100_000)),
            LimitAction::None
        );
    }

    #[test]
    fn rates_from_a_result_reproduce_its_cost_and_the_transcript_counts_each_message_once() {
        let fixture = std::fs::read_to_string(format!(
            "{}/tests/fixtures/claude/claude-two-tasks.jsonl",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let results: Vec<Value> = fixture
            .lines()
            .filter(|l| l.contains("\"type\":\"result\""))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let rates = rates_from_result(&results[1]);
        let usage = &results[1]["model_usage_since_last_result"]["claude-haiku-5-5"];
        let units = weighted_units(&TokenCounts {
            input: usage["inputTokens"].as_f64().unwrap(),
            output: usage["outputTokens"].as_f64().unwrap(),
            cache_read: usage["cacheReadInputTokens"].as_f64().unwrap(),
            cache_write_5m: 0.0,
            cache_write_1h: usage["cacheCreationEphemeral1hInputTokens"]
                .as_f64()
                .unwrap(),
        });
        let rate = rates["claude-haiku-5-5"];
        assert!((units * rate - usage["costUSD"].as_f64().unwrap()).abs() < 1e-10);

        let dir =
            std::env::temp_dir().join(format!("babysit-claude-transcript-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("t.jsonl");
        let message = |id: &str| {
            serde_json::json!({"type":"assistant","message":{"id":id,"model":"claude-haiku-5-5","usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":100,"cache_creation_input_tokens":0}}}).to_string()
        };
        std::fs::write(
            &transcript,
            format!("{}\n{}\n{}\n", message("a"), message("a"), message("b")),
        )
        .unwrap();
        let mut counters = new_task(None, 0, 0);
        counters.rates = Some(rates.clone());
        let path = transcript.to_string_lossy().into_owned();
        read_transcript(&mut counters, Some(&path));
        assert_eq!(counters.turns, 2);
        assert_eq!(counters.usage_tokens, 224.0);
        assert!((counters.cost - 2.0 * 30.0 * rate).abs() < 1e-12);
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        writeln!(file, "{}", message("c")).unwrap();
        read_transcript(&mut counters, Some(&path));
        assert_eq!(counters.turns, 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
