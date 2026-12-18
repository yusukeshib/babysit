// src/mcp-server.ts
import * as path5 from "node:path";
import * as readline from "node:readline";

// src/schemas.ts
var description = { type: "string", description: "Required short human-readable purpose for this operation. Explain what it does and why; shown to the user." };
var host = { type: "string", description: "Host of the session: `local` or a tailnet host `ts://<name>`. With `host` (or an id this session does not track), `id` is a babysit id in that host's registry, so any session there can be addressed." };
var TOOLS = [
  {
    name: "babysit_run",
    description: 'Run a supervised shell command, or start a Claude Code agent session with `profile: "subagent"`: an independent agent (`claude -p` in stream-json mode under babysit) that records this session as its parent (`noParent: true` starts it top-level in babysit-app), bounded by its own timeout, idle reap and budget, never by this session\'s lifetime. `host` runs either on any tailnet host. ' + "Use `foreground` for results needed now; otherwise a background start returns at once and you are woken by a notification when it ends: END YOUR TURN after a background start, do not poll or sleep. Full logs stay on disk. `returnPattern`/`returnLines` bound foreground output. Sessions support check, wait, send, and kill. " + 'Guidelines: use it instead of Bash for anything that lasts more than a few seconds and give meaningful sessions a stable name. Before work that takes more than a few minutes or needs a GPU, run babysit_check { scope: "hosts" } and pick a host that fits. Commands default to a 60s timeout (agents: 15m plus a 120s idle reap); `timeout: "none"` only for background processes and long-lived agents. Never issue sibling foreground runs in parallel; for parallel checks start background runs and collect them with one multi-session babysit_wait. Use retryOnWorkerDeath never: it is accepted for compatibility only. ' + "A command must never start an interactive (TUI) claude or pi, nor `babysit run ... claude|pi`: use `claude -p` for one-shot answers and this profile for agents.",
    inputSchema: {
      type: "object",
      properties: {
        description,
        host: { type: "string", description: "Tailnet host `ts://<name>` (running `babysit serve`) for a process or agent (default local). A remote agent runs that host's `claude`, which needs to be logged in and have the babysit plugin." },
        cwd: { type: "string", description: "Working directory for a process or agent. Remote default is login home; never inferred from local cwd." },
        command: { type: "string", description: "Shell command to run (process mode). Mutually exclusive with profile/task." },
        name: { type: "string", description: "Friendly stable name for a process or agent (becomes the session id), e.g. 'cargo-build' or 'review-api'." },
        profile: { type: "string", enum: ["subagent"], description: "Session profile. 'subagent' starts a Claude Code agent; requires `task`." },
        task: { type: "string", description: "The task for the agent to perform (subagent profile)." },
        noParent: { type: "boolean", description: "Subagent profile only. true: babysit records no parent, so babysit-app shows the agent top-level." },
        model: { type: "string", description: "Model for the agent, e.g. 'sonnet', 'haiku' or a full model id." },
        tools: { type: "array", items: { type: "string" }, description: "Built-in tool allowlist for the agent (claude --tools)." },
        maxCost: { type: "number", exclusiveMinimum: 0, description: "Subagent only: per task, the agent is told to wrap up at this cumulative estimated cost (USD), then stopped after the budget grace period." },
        maxTurns: { type: "integer", minimum: 1, description: "Subagent only: per-task model-call threshold at which the agent is told to wrap up." },
        maxToolCalls: { type: "integer", minimum: 1, description: "Subagent only: per-task tool-call threshold at which the agent is told to wrap up." },
        maxUsageTokens: { type: "integer", minimum: 1, description: "Subagent only: per-task cumulative token threshold at which the agent is told to wrap up." },
        timeout: { type: "string", description: "Absolute auto-kill after a positive duration (e.g. 60s, 10m). Default: 60s for processes, 15m for agents. Explicit 'none' disables it: for a process only in background runs; for an agent always." },
        reapAfter: { type: "string", description: "Subagent only: the agent stops itself after this long idle with its task complete (e.g. 30s, 5m). Default 120s. none/off/0 disables. Any new message cancels the idle timer." },
        idleTimeout: { type: "string", description: "Auto-kill after NO output for this long (e.g. 90s). Off by default." },
        pty: { type: "boolean", description: "Process mode: run in a PTY (default true). false = plain pipes for cleaner line-oriented logs." },
        foreground: { type: "boolean", description: "Process or agent: wait for completion and return the result in this tool call (Esc cancels the wait; the session keeps running and its end is notified)." },
        lifecycle: { type: "string", enum: ["attached", "detached"], description: "Process mode only; accepted for compatibility (a cancelled foreground wait leaves the process running)." },
        returnPattern: { type: "string", description: "Foreground/quick process: return only latest regex matches." },
        returnLines: { type: "integer", minimum: 1, maximum: 200, description: "Lines retained by returnPattern/tail (default 30)." },
        maxBytes: { type: "integer", minimum: 1000, maximum: 24000, description: "Returned process-output cap (default 8 KB)." },
        notificationGroup: { type: "string", description: "Process mode: defer the exit notification until every running process with this group has stopped, then send one batched notification. Requires a finite timeout." },
        continueAfterStart: { type: "boolean", description: "Process mode: true when you continue with specific non-polling work after the start instead of ending your turn." },
        retryOnWorkerDeath: { type: "boolean", description: "Accepted for compatibility; ignored." }
      },
      required: ["description"]
    }
  },
  {
    name: "babysit_check",
    description: "Inspect babysit session(s). Without an id: lists this session's running sessions by default (`state: \"all\"` for history) and the usage of agents charged to this session. With an id: a process shows state + recent output, searches its log with `pattern`, or captures the rendered screen with `screen: true`; an agent shows its progress on your task and the latest answer of its most recent settled task, whoever asked, labeled with that task's sender line and settle time. " + '`scope: "agents"` lists running agent sessions on every tailnet host (Claude agents can be addressed; pi agents are listed for information); `scope: "hosts"` lists this machine and every babysit host with its label, description and current usage. With `host` (or an id not tracked here), `id` is a babysit id on that host. Do NOT poll this while merely waiting for a process to end — the exit notification is automatic.',
    inputSchema: {
      type: "object",
      properties: {
        description,
        id: { type: "string", description: "Session id. Omit to list sessions." },
        host,
        scope: { type: "string", enum: ["agents", "hosts"], description: "List mode only: agents or hosts on every tailnet host." },
        state: { type: "string", enum: ["running", "terminal", "all"], description: "List mode only: state filter (default running)." },
        kind: { type: "string", enum: ["process", "subagent", "all"], description: "List mode only: kind filter (default all)." },
        tools: { type: "number", description: "Agent: how many recent tool calls to show (default 8, max 50)." },
        lines: { type: "number", description: "How many tail lines or latest matches to show (default 30, max 200)." },
        maxBytes: { type: "integer", minimum: 1000, maximum: 24000, description: "Maximum returned bytes (default 4 KB)." },
        pattern: { type: "string", description: "Search this session's raw log with a regular expression; returns the latest bounded matches." },
        screen: { type: "boolean", description: "Process: capture the rendered terminal screen instead of the log stream." }
      },
      required: ["description"]
    }
  },
  {
    name: "babysit_send",
    description: "Send input to a babysit session. Process: `text` types a line into its stdin, `keys` presses named keys (Enter, Tab, Esc, Up/Down/Left/Right, C-c, F1…). Agent: `text` (it starts with a sender line naming you) is STEERING while it works, or a NEW TASK after the current task settles (mode: auto/steer/task) — this is how you resume a finished agent with full context. Any Claude agent session can be messaged, on any host (`host` + its babysit id); read its answer with babysit_wait if you need it.",
    inputSchema: {
      type: "object",
      properties: {
        description,
        id: { type: "string", description: "Session id." },
        host,
        text: { type: "string", description: "Text to send (a line for processes; a message for agents)." },
        keys: { type: "array", items: { type: "string" }, description: 'Process: named keys pressed in order. Agent: ["Esc"] interrupts its running turn (abort).' },
        mode: { type: "string", enum: ["auto", "steer", "task"], description: "Agent only. auto (default): steer unless the current task is settled. task requires an idle, settled agent; steer always joins the running turn." },
        noNewline: { type: "boolean", description: "Process only: don't press Enter after `text`." }
      },
      required: ["description", "id"]
    }
  },
  {
    name: "babysit_wait",
    description: "Block until babysit session(s) finish, then return the result. A process finishes when it EXITS (or, with `expect`, as soon as a regex appears in its output). An agent finishes when its current TASK completes; the answer is its reply to your task or message. Pass `id`, or `ids` + `mode`: 'all' (default) or 'any' (first finisher). With `latest: true`, an agent that owes you no answer returns its latest answer, whoever asked, labeled with that task's sender line and settle time. Prefer ending your turn over babysit_wait when a result is not needed this turn — the notification will wake you. Esc cancels a wait; the sessions keep running.",
    inputSchema: {
      type: "object",
      properties: {
        description,
        id: { type: "string", description: "Session id (single wait)." },
        ids: { type: "array", items: { type: "string" }, maxItems: 32, description: "Session ids for a multi-wait (maximum 32, no duplicates)." },
        host,
        mode: { type: "string", enum: ["all", "any"], description: "Multi-wait mode." },
        timeout: { type: "string", description: 'Give up after this long (e.g. 5m; "0s" checks once). Default, or "none": wait indefinitely.' },
        expect: { type: "string", description: "Process only: return as soon as this regex appears in the output." },
        latest: { type: "boolean", description: "Agent only: return its latest answer (see above)." },
        maxBytes: { type: "integer", minimum: 1000, maximum: 24000, description: "Multi-session result cap in bytes (default 8000)." }
      },
      required: ["description"]
    }
  },
  {
    name: "babysit_kill",
    description: 'Terminate a babysit session (process or agent), or with id "self" end this Claude Code session once the current reply is delivered (call it when the user asks to end, stop, quit or kill this session). With `host` (or an id not tracked here), `id` is a babysit id on that host: an explicit kill is the only way a session this session did not start is ever terminated.',
    inputSchema: {
      type: "object",
      properties: {
        description,
        id: { type: "string", description: 'Session id, or "self" for this session itself.' },
        host
      },
      required: ["description", "id"]
    }
  }
];

// src/state.ts
import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
var STATE_ROOT_ENV = "BABYSIT_CLAUDE_STATE_DIR";
function stateRoot() {
  return process.env[STATE_ROOT_ENV] || path.join(os.homedir(), ".babysit", "claude-state");
}
function processStartTime(pid) {
  if (!Number.isInteger(pid) || pid <= 1)
    return;
  try {
    const out = execFileSync("ps", ["-o", "lstart=", "-p", String(pid)], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
    const ms = Date.parse(out);
    return Number.isFinite(ms) ? Math.floor(ms / 1000) : undefined;
  } catch {
    return;
  }
}
function stateKey(pid) {
  const start = processStartTime(pid);
  return start === undefined ? undefined : `${pid}-${start}`;
}
function stateDirFor(pid) {
  const key = stateKey(pid);
  if (!key)
    return;
  const dir = path.join(stateRoot(), "state", key);
  fs.mkdirSync(path.join(dir, "notify"), { recursive: true });
  fs.mkdirSync(path.join(dir, "sessions"), { recursive: true });
  fs.mkdirSync(path.join(dir, "claims"), { recursive: true });
  return dir;
}
function isAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}
function removeStaleStates() {
  const dir = path.join(stateRoot(), "state");
  let names;
  try {
    names = fs.readdirSync(dir);
  } catch {
    return;
  }
  for (const name of names) {
    const match = /^(\d+)-(\d+)$/.exec(name);
    if (!match)
      continue;
    const pid = Number(match[1]);
    if (isAlive(pid) && stateKey(pid) === name)
      continue;
    fs.rmSync(path.join(dir, name), { recursive: true, force: true });
  }
}
function writeAtomic(file, content) {
  const temp = `${file}.${process.pid}.${randomUUID()}.tmp`;
  fs.writeFileSync(temp, content);
  fs.renameSync(temp, file);
}
function readText(file) {
  try {
    return fs.readFileSync(file, "utf8");
  } catch {
    return;
  }
}
function readJson(file) {
  const text = readText(file);
  if (text === undefined)
    return;
  try {
    return JSON.parse(text);
  } catch {
    return;
  }
}
function claimOnce(dir, key) {
  const file = path.join(dir, "claims", key.replace(/[^A-Za-z0-9_.-]/g, "_"));
  try {
    fs.closeSync(fs.openSync(file, "wx"));
    return true;
  } catch {
    return false;
  }
}
function readActivity(dir) {
  const text = readText(path.join(dir, "activity"))?.trim();
  return text === "busy" || text === "idle" ? text : undefined;
}
function writeActivity(dir, activity) {
  writeAtomic(path.join(dir, "activity"), activity);
}
function queueNotification(dir, notification) {
  const name = `${String(notification.createdAt).padStart(15, "0")}-${randomUUID()}.json`;
  writeAtomic(path.join(dir, "notify", name), JSON.stringify(notification));
}
function pendingNotifications(dir) {
  try {
    return fs.readdirSync(path.join(dir, "notify")).filter((name) => name.endsWith(".json")).sort();
  } catch {
    return [];
  }
}
function claimNotifications(dir) {
  const claimed = [];
  for (const name of pendingNotifications(dir)) {
    const from = path.join(dir, "notify", name);
    const to = `${from}.claimed-${process.pid}`;
    try {
      fs.renameSync(from, to);
    } catch {
      continue;
    }
    const notification = readJson(to);
    fs.rmSync(to, { force: true });
    if (notification && typeof notification.content === "string")
      claimed.push(notification);
  }
  return claimed;
}
function notificationText(notifications) {
  return [
    "babysit notification (not an error; it reports work you started with the babysit tools):",
    ...notifications.map((notification) => notification.content.trim())
  ].join(`

`);
}
var zeroUsage = () => ({ input: 0, output: 0, cacheRead: 0, cacheWrite: 0, cost: 0 });
function metaFile(dir, id) {
  return path.join(dir, "sessions", `${id}.json`);
}
function readMeta(dir, id) {
  return readJson(metaFile(dir, id));
}
function writeMeta(dir, meta) {
  writeAtomic(metaFile(dir, meta.id), JSON.stringify(meta));
}
function updateMeta(dir, id, update) {
  const meta = readMeta(dir, id);
  if (!meta)
    return;
  const next = update(meta);
  if (next)
    writeMeta(dir, next);
  return next;
}
function allMeta(dir) {
  let names;
  try {
    names = fs.readdirSync(path.join(dir, "sessions"));
  } catch {
    return [];
  }
  return names.filter((name) => name.endsWith(".json")).map((name) => readMeta(dir, name.slice(0, -5))).filter((meta) => meta !== undefined).sort((a, b) => a.startedAt - b.startedAt);
}
function appendUsage(dir, entry) {
  fs.appendFileSync(path.join(dir, "usage.jsonl"), `${JSON.stringify(entry)}
`);
}
function usageTotals(dir) {
  const totals = zeroUsage();
  if (!dir)
    return totals;
  for (const line of (readText(path.join(dir, "usage.jsonl")) ?? "").split(`
`)) {
    if (!line.trim())
      continue;
    try {
      const entry = JSON.parse(line);
      for (const key of ["input", "output", "cacheRead", "cacheWrite", "cost"]) {
        const value = entry[key];
        if (typeof value === "number" && Number.isFinite(value) && value > 0)
          totals[key] += value;
      }
    } catch {}
  }
  return totals;
}
function usageTokens(totals) {
  return totals.input + totals.output + totals.cacheRead + totals.cacheWrite;
}
function formatUsage(totals) {
  return `$${totals.cost.toFixed(4)} (${usageTokens(totals)} tokens)`;
}

// src/tools.ts
import * as fs3 from "node:fs";
import * as os2 from "node:os";
import * as path4 from "node:path";

// src/babysit.ts
import { spawn } from "node:child_process";
var BABYSIT_BIN = process.env.BABYSIT_CLAUDE_BABYSIT_BIN || "babysit";
var LOCAL_HOST = "local";
var AGENT_ENV = {
  subagent: "BABYSIT_SUBAGENT",
  reapAfter: "BABYSIT_AGENT_REAP_AFTER",
  timeout: "BABYSIT_AGENT_TIMEOUT",
  maxCost: "BABYSIT_AGENT_MAX_COST",
  maxTurns: "BABYSIT_AGENT_MAX_TURNS",
  maxToolCalls: "BABYSIT_AGENT_MAX_TOOL_CALLS",
  maxUsageTokens: "BABYSIT_AGENT_MAX_USAGE_TOKENS"
};
function babysitEnv(base = process.env) {
  const env = { ...base };
  delete env.BABYSIT_DIR;
  delete env.BABYSIT_NAMESPACE;
  for (const name of Object.values(AGENT_ENV))
    delete env[name];
  return env;
}
function bs(args, opts = {}) {
  const full = opts.host && opts.host !== LOCAL_HOST ? ["--host", opts.host, ...args] : args;
  return new Promise((resolve) => {
    if (opts.signal?.aborted)
      return resolve({ stdout: "", stderr: "aborted", code: 130 });
    const child = spawn(BABYSIT_BIN, full, { cwd: opts.cwd, env: babysitEnv(), stdio: ["ignore", "pipe", "pipe"], detached: true });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const kill = () => {
      try {
        if (child.pid)
          process.kill(-child.pid, "SIGTERM");
      } catch {
        child.kill("SIGTERM");
      }
    };
    const timer = opts.timeoutMs ? setTimeout(kill, opts.timeoutMs) : undefined;
    const onAbort = () => kill();
    opts.signal?.addEventListener("abort", onAbort, { once: true });
    const settle = (result) => {
      if (settled)
        return;
      settled = true;
      if (timer)
        clearTimeout(timer);
      opts.signal?.removeEventListener("abort", onAbort);
      resolve(result);
    };
    child.stdout.setEncoding("utf8");
    child.stderr.setEncoding("utf8");
    child.stdout.on("data", (d) => {
      stdout += d;
      if (opts.maxStdoutBytes && stdout.length > opts.maxStdoutBytes * 2)
        stdout = stdout.slice(-opts.maxStdoutBytes);
    });
    child.stderr.on("data", (d) => {
      stderr += d;
    });
    child.on("error", (error) => {
      const hint = error.code === "ENOENT" ? `The \`babysit\` binary was not found (tried "${BABYSIT_BIN}"). Install babysit: https://github.com/yusukeshib/babysit` : String(error);
      settle({ stdout, stderr: hint, code: 127 });
    });
    child.on("close", (code, signal) => {
      if (opts.maxStdoutBytes && stdout.length > opts.maxStdoutBytes)
        stdout = stdout.slice(-opts.maxStdoutBytes);
      settle({ stdout, stderr: stderr || (opts.signal?.aborted ? "aborted" : ""), code: code ?? (signal === "SIGTERM" && timer ? 124 : 1) });
    });
  });
}
function bsDetached(args, host) {
  const full = host && host !== LOCAL_HOST ? ["--host", host, ...args] : args;
  try {
    const child = spawn(BABYSIT_BIN, full, { env: babysitEnv(), stdio: "ignore", detached: true });
    child.on("error", () => {
      return;
    });
    child.unref();
  } catch {}
}
function effectiveState(session) {
  return session.status === "dead" ? "dead" : session.state;
}
async function listSessions(host, signal) {
  const r = await bs(["list", "--json", "--cmd-max", "300", "--recent", "7d"], { host, signal, timeoutMs: 20000 });
  if (r.code !== 0)
    return { sessions: [], error: (r.stderr || r.stdout).trim() || `babysit list failed (${r.code})` };
  try {
    return { sessions: JSON.parse(r.stdout) };
  } catch {
    return { sessions: [], error: `unexpected babysit list output: ${r.stdout.slice(0, 200)}` };
  }
}
async function sessionStatus(id, host, signal) {
  const r = await bs(["status", "-s", id, "--json"], { host, signal, timeoutMs: 20000 });
  if (r.code !== 0) {
    const text = (r.stderr || r.stdout).trim();
    if (/no such session|not found|unknown session/i.test(text))
      return { missing: true, error: text };
    return { error: text || `babysit status failed (${r.code})` };
  }
  try {
    const parsed = JSON.parse(r.stdout);
    const status = parsed.status ?? parsed;
    return { session: { ...status, id, ...host !== LOCAL_HOST ? { host } : {} } };
  } catch {
    return { error: `unexpected babysit status output: ${r.stdout.slice(0, 200)}` };
  }
}
async function readLog(id, host, since, opts = {}) {
  const args = ["log", "-s", id, "--raw", "--json", "--since", String(since)];
  if (opts.until !== undefined)
    args.push("--until", String(opts.until));
  const r = await bs(args, { host, signal: opts.signal, timeoutMs: 30000 });
  if (r.code !== 0)
    return { error: (r.stderr || r.stdout).trim() || `babysit log failed (${r.code})` };
  try {
    const parsed = JSON.parse(r.stdout);
    return parsed;
  } catch {
    return { error: `unexpected babysit log output: ${r.stdout.slice(0, 200)}` };
  }
}
function validateHost(host) {
  if (host && host !== LOCAL_HOST && (!/^(ts:\/\/)?[A-Za-z0-9][A-Za-z0-9_.@:[\]-]*$/.test(host) || host.startsWith("-"))) {
    throw new Error("Invalid host: use `local` or a tailnet host `ts://<name>`, not options or whitespace.");
  }
}
function hostLabel(host) {
  return !host || host === LOCAL_HOST ? "this machine" : host;
}
function isClaudeAgentCommand(cmd) {
  if (!cmd || cmd.length === 0)
    return false;
  const base = cmd[0].split("/").pop();
  if (base !== "claude")
    return false;
  const value = (flag) => {
    const i = cmd.indexOf(flag);
    if (i >= 0)
      return cmd[i + 1];
    return cmd.find((arg) => arg.startsWith(`${flag}=`))?.slice(flag.length + 1);
  };
  return (cmd.includes("-p") || cmd.includes("--print")) && value("--input-format") === "stream-json" && value("--output-format") === "stream-json";
}
function isPiAgentCommand(cmd) {
  if (!cmd || cmd.length === 0)
    return false;
  if (cmd[0].split("/").pop() !== "pi")
    return false;
  const i = cmd.indexOf("--mode");
  return i >= 0 && cmd[i + 1] === "rpc" || cmd.includes("--mode=rpc");
}

// src/guard.ts
import * as path2 from "node:path";
function simpleCommands(script) {
  const commands = [];
  let words = [];
  let word = "";
  let inWord = false;
  let redirect = false;
  const endWord = () => {
    if (inWord) {
      if (redirect)
        redirect = false;
      else
        words.push(word);
    }
    word = "";
    inWord = false;
  };
  const endCommand = () => {
    endWord();
    redirect = false;
    if (words.length > 0)
      commands.push(words);
    words = [];
  };
  for (let i = 0;i < script.length; i++) {
    const c = script[i];
    if (c === "\\") {
      if (script[i + 1] === `
`)
        i++;
      else if (i + 1 < script.length) {
        word += script[++i];
        inWord = true;
      }
    } else if (c === "'") {
      const end = script.indexOf("'", i + 1);
      const stop = end < 0 ? script.length : end;
      word += script.slice(i + 1, stop);
      inWord = true;
      i = stop;
    } else if (c === '"') {
      let j = i + 1;
      for (;j < script.length && script[j] !== '"'; j++) {
        if (script[j] === "\\" && '"\\$`'.includes(script[j + 1] ?? ""))
          j++;
        word += script[j];
      }
      inWord = true;
      i = j;
    } else if (c === "#" && !inWord) {
      const newline = script.indexOf(`
`, i);
      i = newline < 0 ? script.length : newline - 1;
    } else if (c === " " || c === "\t") {
      endWord();
    } else if (";&|\n(){}`".includes(c) || c === "$" && script[i + 1] === "(") {
      if (c === "$")
        i++;
      endCommand();
    } else if (c === "<" || c === ">") {
      if (/^\d+$/.test(word)) {
        word = "";
        inWord = false;
      }
      endWord();
      while (script[i + 1] === ">" || script[i + 1] === "<")
        i++;
      if (script[i + 1] === "&") {
        i++;
        while (/[\d-]/.test(script[i + 1] ?? ""))
          i++;
      } else
        redirect = true;
    } else {
      word += c;
      inWord = true;
    }
  }
  endCommand();
  return commands;
}
var SHELLS = new Set(["sh", "bash", "zsh", "dash", "ksh", "fish"]);
var WRAPPERS = new Set(["env", "exec", "command", "builtin", "nohup", "setsid", "time", "nice", "sudo", "timeout", "stdbuf", "caffeinate"]);
function commandWords(words) {
  let i = 0;
  while (i < words.length) {
    if (/^[A-Za-z_][A-Za-z0-9_]*=/.test(words[i])) {
      i++;
      continue;
    }
    const base = path2.basename(words[i]);
    if (!WRAPPERS.has(base))
      break;
    i++;
    while (i < words.length && (words[i].startsWith("-") || base === "env" && words[i].includes("=")))
      i++;
    if (base === "timeout" && i < words.length)
      i++;
  }
  return words.slice(i);
}
var CLAUDE_SUBCOMMANDS = new Set(["mcp", "plugin", "plugins", "config", "doctor", "update", "upgrade", "install", "migrate-installer", "setup-token", "auth", "agents"]);
var CLAUDE_INFO_FLAGS = new Set(["-v", "--version", "-h", "--help"]);
var CLAUDE_VALUE_OPTIONS = new Set([
  "--model",
  "--permission-mode",
  "--plugin-dir",
  "--append-system-prompt",
  "--system-prompt",
  "--allowedTools",
  "--allowed-tools",
  "--disallowedTools",
  "--disallowed-tools",
  "--tools",
  "--add-dir",
  "--mcp-config",
  "--settings",
  "--session-id",
  "--resume",
  "-r",
  "--output-format",
  "--input-format",
  "--agents",
  "--fallback-model",
  "--setting-sources",
  "--max-budget-usd",
  "--effort",
  "--name",
  "-n"
]);
function claudeInvocationAllowed(args) {
  for (let i = 0;i < args.length; i++) {
    const arg = args[i];
    if (arg === "-p" || arg === "--print" || CLAUDE_INFO_FLAGS.has(arg))
      return true;
    if (arg === "--")
      return false;
    if (CLAUDE_VALUE_OPTIONS.has(arg)) {
      i++;
      continue;
    }
    if (arg.startsWith("-"))
      continue;
    return CLAUDE_SUBCOMMANDS.has(arg);
  }
  return false;
}
var PI_VALUE_OPTIONS = new Set([
  "--provider",
  "--model",
  "--api-key",
  "--thinking",
  "--models",
  "--session",
  "--session-id",
  "--fork",
  "--session-dir",
  "--agent-dir",
  "-n",
  "--name",
  "-t",
  "--tools",
  "-xt",
  "--exclude-tools",
  "-e",
  "--extension",
  "--skill",
  "--prompt-template",
  "--theme",
  "--use-theme",
  "--system-prompt",
  "--append-system-prompt",
  "--tui-mode"
]);
var PI_INFO_FLAGS = new Set(["-h", "--help", "-v", "--version", "--list-models", "--export"]);
var PI_SUBCOMMANDS = new Set(["install", "remove", "uninstall", "update", "list", "config", "auth", "mcp"]);
function piInvocationAllowed(args) {
  let first = true;
  for (let i = 0;i < args.length; i++) {
    const arg = args[i];
    if (arg === "--")
      break;
    if (arg === "-p" || arg === "--print" || PI_INFO_FLAGS.has(arg))
      return true;
    if (arg === "--mode") {
      if (args[i + 1] === "rpc" || args[i + 1] === "json")
        return true;
      i++;
      continue;
    }
    if (arg === "--mode=rpc" || arg === "--mode=json")
      return true;
    if (arg.startsWith("-")) {
      if (PI_VALUE_OPTIONS.has(arg))
        i++;
      continue;
    }
    if (first && PI_SUBCOMMANDS.has(arg))
      return true;
    first = false;
  }
  return false;
}
var isAgentWord = (word) => ["claude", "pi"].includes(path2.basename(word));
function wordsUse(words, depth) {
  if (words.length === 0 || depth > 4)
    return null;
  const base = path2.basename(words[0]);
  if (base === "claude")
    return claudeInvocationAllowed(words.slice(1)) ? null : { kind: "tui", agent: "claude" };
  if (base === "pi")
    return piInvocationAllowed(words.slice(1)) ? null : { kind: "tui", agent: "pi" };
  if (SHELLS.has(base)) {
    const flag = words.findIndex((word, index) => index > 0 && /^-[A-Za-z]*c[A-Za-z]*$/.test(word));
    return flag > 0 && words[flag + 1] !== undefined ? scriptUse(words[flag + 1], depth + 1) : null;
  }
  if (base === "babysit") {
    let i = 1;
    while (i < words.length && words[i].startsWith("-"))
      i += words[i] === "--host" || words[i] === "--dir" ? 2 : 1;
    if (words[i] !== "run")
      return null;
    const rest = words.slice(i + 1);
    const named = rest.find(isAgentWord);
    if (named)
      return { kind: "babysit-run", agent: path2.basename(named) };
    const separator = rest.indexOf("--");
    const start = separator >= 0 ? separator + 1 : rest.findIndex((word) => !word.startsWith("-"));
    const inner = start >= 0 ? wordsUse(commandWords(rest.slice(start)), depth + 1) : null;
    return inner ? { kind: "babysit-run", agent: inner.agent } : null;
  }
  return null;
}
function scriptUse(script, depth) {
  let found = null;
  for (const raw of simpleCommands(script)) {
    const use = wordsUse(commandWords(raw), depth);
    if (use?.kind === "babysit-run")
      return use;
    found ??= use;
  }
  return found;
}
function tuiAgentViolation(command) {
  const use = scriptUse(command, 0);
  if (!use)
    return null;
  if (use.kind === "babysit-run") {
    return `Do not start ${use.agent} with \`babysit run\` inside a command: start agents with babysit_run { description, profile: "subagent", task } so they are tracked, bounded and notified.`;
  }
  return use.agent === "claude" ? 'This command would start an interactive (TUI) claude, which no tool may do. Use `claude -p` for a one-shot answer, or start an agent with babysit_run { description, profile: "subagent", task }.' : 'This command would start an interactive (TUI) pi, which no tool may do. Run pi one-shot with `--print`/`-p` or `--mode json`, or start a Claude agent with babysit_run { description, profile: "subagent", task }.';
}

// src/limits.ts
import * as fs2 from "node:fs";
import * as path3 from "node:path";

// src/util.ts
var DURATION_UNIT_MS = { ms: 1, s: 1000, m: 60000, h: 3600000, d: 86400000 };
function parseDuration(value) {
  const match = /^\s*(\d+(?:\.\d+)?)\s*(ms|s|m|h|d)?\s*$/i.exec(value ?? "");
  if (!match)
    return null;
  const amount = Number(match[1]);
  const unit = match[2]?.toLowerCase() ?? "s";
  if (!Number.isFinite(amount))
    return null;
  return { amount, unit, ms: Math.round(amount * DURATION_UNIT_MS[unit]) };
}
function parseDurationMs(value) {
  return parseDuration(value)?.ms ?? null;
}
function reapGraceMs(value) {
  if (value === undefined)
    return null;
  if (["none", "off"].includes(value.trim().toLowerCase()))
    return null;
  const ms = parseDurationMs(value);
  return ms === null || ms === 0 ? null : ms;
}
function fmtDuration(ms) {
  const total = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor(total % 3600 / 60);
  const s = total % 60;
  if (h > 0)
    return `${h}h${String(m).padStart(2, "0")}m`;
  if (m > 0)
    return `${m}m${String(s).padStart(2, "0")}s`;
  return `${s}s`;
}
function isoSeconds(ms) {
  return new Date(ms).toISOString().replace(/\.\d{3}Z$/, "Z");
}
function shq(word) {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(word) ? word : `'${word.replace(/'/g, `'\\''`)}'`;
}
function clip(text, maxBytes = 8000) {
  const buf = Buffer.from(text, "utf8");
  if (buf.length <= maxBytes)
    return text;
  const marker = `
… [${buf.length - maxBytes} bytes clipped] …
`;
  const available = Math.max(0, maxBytes - Buffer.byteLength(marker));
  const headBytes = Math.floor(available * 0.3);
  const tailBytes = available - headBytes;
  const head = buf.subarray(0, headBytes).toString("utf8").replace(/\uFFFD+$/, "");
  const tail = buf.subarray(buf.length - tailBytes).toString("utf8").replace(/^\uFFFD+/, "");
  return `${head}${marker}${tail}`;
}
function oneLine(text, max = 120) {
  const flat = text.replace(/\r?\n/g, "\\n").replace(/[\u0000-\u001f\u007f]/g, " ");
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}
var sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
function sleepUnlessAborted(ms, signal) {
  return new Promise((resolve) => {
    if (signal?.aborted)
      return resolve(true);
    const onAbort = () => {
      clearTimeout(timer);
      resolve(true);
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve(false);
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

// src/limits.ts
var SOFT_RATIO = 0.8;
var BUDGET_GRACE_MS = 90000;
var TEST_GRACE_ENV = "BABYSIT_AGENT_TEST_GRACE_MS";
var TIME_WARNING_RATIO = 0.8;
var TIME_NOTE_PREFIX = "Time limit: this worker is stopped at ";
function isAgent(env = process.env) {
  return env[AGENT_ENV.subagent] === "1";
}
function readLimits(env = process.env) {
  const budget = {};
  for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"]) {
    const raw = env[AGENT_ENV[key]]?.trim();
    const value = raw ? Number(raw) : NaN;
    if (Number.isFinite(value) && value > 0)
      budget[key] = value;
  }
  const timeoutMs = parseDurationMs(env[AGENT_ENV.timeout]) ?? undefined;
  const reapRaw = env[AGENT_ENV.reapAfter] ?? "120s";
  const reapMs = ["none", "off"].includes(reapRaw.trim().toLowerCase()) ? null : parseDurationMs(reapRaw);
  return {
    ...Object.keys(budget).length > 0 ? { budget } : {},
    ...timeoutMs ? { timeoutMs } : {},
    reapAfterMs: reapMs ? reapMs : null
  };
}
function limitsEnv(limits) {
  const env = { [AGENT_ENV.subagent]: "1", [AGENT_ENV.reapAfter]: limits.reapAfter };
  if (limits.timeoutMs !== undefined && limits.timeoutMs > 0)
    env[AGENT_ENV.timeout] = `${limits.timeoutMs}ms`;
  for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"]) {
    const value = limits.budget?.[key];
    if (value !== undefined)
      env[AGENT_ENV[key]] = String(value);
  }
  return env;
}
function budgetViolation(usage, budget) {
  if (!budget)
    return null;
  if (budget.maxCost != null && usage.cost >= budget.maxCost)
    return `cost $${usage.cost.toFixed(4)} reached maxCost $${budget.maxCost.toFixed(4)}`;
  if (budget.maxTurns != null && usage.turns >= budget.maxTurns)
    return `${usage.turns} turns reached maxTurns ${budget.maxTurns}`;
  if (budget.maxToolCalls != null && usage.toolCallCount >= budget.maxToolCalls)
    return `${usage.toolCallCount} tool calls reached maxToolCalls ${budget.maxToolCalls}`;
  if (budget.maxUsageTokens != null && usage.usageTokens >= budget.maxUsageTokens)
    return `${usage.usageTokens} usage tokens reached maxUsageTokens ${budget.maxUsageTokens}`;
  return null;
}
function budgetSoftViolation(usage, budget, ratio = SOFT_RATIO) {
  if (!budget)
    return null;
  const percent = Math.round(ratio * 100);
  if (budget.maxCost != null && usage.cost >= budget.maxCost * ratio)
    return `cost $${usage.cost.toFixed(4)} reached ${percent}% of maxCost $${budget.maxCost.toFixed(4)}`;
  if (budget.maxTurns != null && usage.turns >= Math.max(1, Math.ceil(budget.maxTurns * ratio)))
    return `${usage.turns} turns reached ${percent}% of maxTurns ${budget.maxTurns}`;
  if (budget.maxToolCalls != null && usage.toolCallCount >= Math.max(1, Math.ceil(budget.maxToolCalls * ratio)))
    return `${usage.toolCallCount} tool calls reached ${percent}% of maxToolCalls ${budget.maxToolCalls}`;
  if (budget.maxUsageTokens != null && usage.usageTokens >= Math.max(1, Math.ceil(budget.maxUsageTokens * ratio)))
    return `${usage.usageTokens} usage tokens reached ${percent}% of maxUsageTokens ${budget.maxUsageTokens}`;
  return null;
}
function timeWarningDue(deadlineAt, timeoutMs, now) {
  if (deadlineAt === undefined || timeoutMs === undefined || timeoutMs <= 0)
    return false;
  return now >= deadlineAt - timeoutMs * (1 - TIME_WARNING_RATIO) && now < deadlineAt;
}
function timeWarning(deadlineAt, now) {
  return `Time check: about ${fmtDuration(deadlineAt - now)} remain before this worker is stopped at ${isoSeconds(deadlineAt)}. Finish now, or give your final answer and state what remains unfinished.`;
}
function timeNote(deadlineAt, timeoutMs, now) {
  if (deadlineAt === undefined || timeoutMs === undefined)
    return null;
  return [
    `${TIME_NOTE_PREFIX}${isoSeconds(deadlineAt)} (its ${fmtDuration(timeoutMs)} timeout);`,
    `about ${fmtDuration(deadlineAt - now)} remain now.`,
    "Use the time the task needs, but give your final answer before then: unfinished work is lost when the worker stops.",
    "`date -u` shows the current time."
  ].join(" ");
}
function weightedUnits(t) {
  return t.input + t.output * 5 + t.cacheRead * 0.1 + t.cacheWrite5m * 1.25 + t.cacheWrite1h * 2;
}
function fallbackRate(model) {
  const m = (model ?? "").toLowerCase();
  if (m.includes("haiku"))
    return 0.000001;
  if (m.includes("sonnet"))
    return 0.000003;
  return 0.000005;
}
function ratesFromResult(result) {
  const rates = {};
  const models = result.model_usage_since_last_result ?? result.modelUsage;
  if (!models || typeof models !== "object")
    return rates;
  for (const [model, u] of Object.entries(models)) {
    const write1h = u.cacheCreationEphemeral1hInputTokens ?? 0;
    const write5m = u.cacheCreationEphemeral5mInputTokens ?? Math.max(0, (u.cacheCreationInputTokens ?? 0) - write1h);
    const units = weightedUnits({ input: u.inputTokens ?? 0, output: u.outputTokens ?? 0, cacheRead: u.cacheReadInputTokens ?? 0, cacheWrite5m: write5m, cacheWrite1h: write1h });
    if (units > 0 && typeof u.costUSD === "number" && u.costUSD > 0)
      rates[model] = u.costUSD / units;
  }
  return rates;
}
function countersFile(dir) {
  return path3.join(dir, "limits.json");
}
function readCounters(dir) {
  return readJson(countersFile(dir));
}
function writeCounters(dir, counters) {
  writeAtomic(countersFile(dir), JSON.stringify(counters));
}
function newTask(previous, now, transcriptOffset) {
  return { taskStartedAt: now, toolCalls: 0, turns: 0, usageTokens: 0, cost: 0, transcriptOffset, messageIds: [], rates: previous?.rates, timeWarned: previous?.timeWarned };
}
function readTranscript(counters, transcriptPath) {
  if (!transcriptPath)
    return;
  let size;
  try {
    size = fs2.statSync(transcriptPath).size;
  } catch {
    return;
  }
  if (size < counters.transcriptOffset)
    counters.transcriptOffset = 0;
  if (size === counters.transcriptOffset)
    return;
  const fd = fs2.openSync(transcriptPath, "r");
  try {
    const buffer = Buffer.alloc(size - counters.transcriptOffset);
    fs2.readSync(fd, buffer, 0, buffer.length, counters.transcriptOffset);
    const text = buffer.toString("utf8");
    const lastNewline = text.lastIndexOf(`
`);
    if (lastNewline < 0)
      return;
    counters.transcriptOffset += Buffer.byteLength(text.slice(0, lastNewline + 1));
    const seen = new Set(counters.messageIds);
    for (const line of text.slice(0, lastNewline).split(`
`)) {
      if (!line.includes('"assistant"'))
        continue;
      let entry;
      try {
        entry = JSON.parse(line);
      } catch {
        continue;
      }
      const message = entry.message;
      if (entry.type !== "assistant" || !message?.id || seen.has(message.id))
        continue;
      seen.add(message.id);
      counters.messageIds.push(message.id);
      counters.turns++;
      const usage = message.usage ?? {};
      const n = (value) => typeof value === "number" && Number.isFinite(value) ? value : 0;
      const cacheCreation = usage.cache_creation ?? {};
      const write1h = n(cacheCreation.ephemeral_1h_input_tokens);
      const write = n(usage.cache_creation_input_tokens);
      const tokens = {
        input: n(usage.input_tokens),
        output: n(usage.output_tokens),
        cacheRead: n(usage.cache_read_input_tokens),
        cacheWrite1h: write1h,
        cacheWrite5m: Math.max(0, write - write1h)
      };
      counters.usageTokens += tokens.input + tokens.output + tokens.cacheRead + write;
      const rate = message.model && counters.rates?.[message.model] || fallbackRate(message.model);
      counters.cost += weightedUnits(tokens) * rate;
    }
    if (counters.messageIds.length > 2000)
      counters.messageIds.splice(0, counters.messageIds.length - 2000);
  } finally {
    fs2.closeSync(fd);
  }
}
function budgetUsage(counters) {
  return { cost: counters.cost, turns: counters.turns, toolCallCount: counters.toolCalls, usageTokens: counters.usageTokens };
}
function graceMs(env = process.env) {
  const raw = env[TEST_GRACE_ENV]?.trim();
  const value = raw ? Number(raw) : NaN;
  return Number.isFinite(value) && value >= 0 ? value : BUDGET_GRACE_MS;
}
function limitAction(counters, limits, now, grace, deadlineAt) {
  const usage = budgetUsage(counters);
  if (counters.hardAt !== undefined) {
    if (now >= counters.hardAt + grace) {
      return { kind: "stop", reason: `Budget limit reached (${counters.hardReason}); the grace period is over, so this task is stopped.` };
    }
    return { kind: "none" };
  }
  const hard = budgetViolation(usage, limits.budget);
  if (hard) {
    counters.hardAt = now;
    counters.hardReason = hard;
    return {
      kind: "context",
      text: `babysit budget: ${hard}. Stop calling tools now and give your final answer: what you did, what you found, and what remains. The task is stopped in ${fmtDuration(grace)}.`
    };
  }
  const notes = [];
  if (!counters.softSent) {
    const soft = budgetSoftViolation(usage, limits.budget);
    if (soft) {
      counters.softSent = true;
      notes.push(`babysit budget: ${soft}. Wrap up: finish the essential part and give your final answer soon.`);
    }
  }
  if (!counters.timeWarned && timeWarningDue(deadlineAt, limits.timeoutMs, now)) {
    counters.timeWarned = true;
    notes.push(timeWarning(deadlineAt, now));
  }
  return notes.length > 0 ? { kind: "context", text: notes.join(`
`) } : { kind: "none" };
}

// src/stream.ts
var PROCESS_START = /^Process started \(id: ([^)]+)\)\. \[notify-on-exit\]/;
var PROCESS_END = /(completed successfully|exited with code|worker-dead|Killed |has no live babysit worker|killed)/;
var SENDER_LINE_PATTERN = /^Message from agent "(?:[^"\\]|\\.)*" \(host [^,]*, session [^)]*\):$/;
function usageOfModels(models) {
  const totals = zeroUsage();
  if (!models || typeof models !== "object")
    return totals;
  for (const value of Object.values(models)) {
    const n = (key) => typeof value?.[key] === "number" ? value[key] : 0;
    totals.input += n("inputTokens");
    totals.output += n("outputTokens");
    totals.cacheRead += n("cacheReadInputTokens");
    totals.cacheWrite += n("cacheCreationInputTokens");
    totals.cost += n("costUSD");
  }
  return totals;
}
function textOfContent(content) {
  if (typeof content === "string")
    return content;
  if (!Array.isArray(content))
    return "";
  return content.filter((part) => Boolean(part && typeof part === "object" && part.type === "text" && typeof part.text === "string")).map((part) => part.text).join("");
}
function shortToolName(name) {
  const match = /__([^_].*)$/.exec(name);
  return name.startsWith("mcp__") && match ? match[1].replace(/^.*__/, "") : name;
}
function summarizeToolCall(name, input) {
  const short = shortToolName(name);
  const args = input && typeof input === "object" ? input : {};
  const pick = ["description", "command", "file_path", "path", "pattern", "query", "url", "id", "task", "prompt"].find((key) => typeof args[key] === "string");
  const detail = pick ? String(args[pick]).replace(/\s+/g, " ") : "";
  return detail ? `${short}: ${detail.length > 100 ? `${detail.slice(0, 99)}…` : detail}` : short;
}

class AgentLog {
  offset = 0;
  partial = "";
  results = [];
  toolCalls = [];
  toolCallTotal = 0;
  model;
  sessionId;
  mcpServers = {};
  plugins = [];
  initSeen = false;
  run;
  task;
  toolNames = new Map;
  lastText = "";
  otherLines = [];
  lastMessageOffset;
  get pendingBytes() {
    return Buffer.byteLength(this.partial);
  }
  get busy() {
    return this.run !== undefined;
  }
  get parked() {
    const last = this.results.at(-1);
    return !this.busy && last?.parked === true;
  }
  feed(text, start = this.offset + Buffer.byteLength(this.partial)) {
    if (start !== this.offset + Buffer.byteLength(this.partial)) {
      this.partial = "";
      this.offset = start;
    }
    let data = this.partial + text;
    let lineStart = this.offset;
    for (;; ) {
      const newline = data.indexOf(`
`);
      if (newline < 0)
        break;
      const line = data.slice(0, newline);
      data = data.slice(newline + 1);
      const end = lineStart + Buffer.byteLength(line) + 1;
      this.line(line, lineStart, end);
      lineStart = end;
    }
    this.offset = lineStart;
    this.partial = data;
  }
  line(raw, start, end) {
    const line = raw.replace(/\r$/, "");
    if (!line.startsWith("{")) {
      const trimmed = line.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "").replace(/\x1b_[^\x1b]*\x1b\\/g, "").trim();
      if (trimmed) {
        this.otherLines.push(trimmed);
        if (this.otherLines.length > 20)
          this.otherLines.shift();
      }
      return;
    }
    let event;
    try {
      event = JSON.parse(line);
    } catch {
      return;
    }
    switch (event.type) {
      case "system":
        if (event.subtype === "init") {
          this.initSeen = true;
          if (typeof event.model === "string")
            this.model = event.model;
          if (typeof event.session_id === "string")
            this.sessionId = event.session_id;
          if (Array.isArray(event.mcp_servers)) {
            this.mcpServers = {};
            for (const server of event.mcp_servers) {
              if (typeof server?.name === "string")
                this.mcpServers[server.name] = String(server.status ?? "");
            }
          }
          if (Array.isArray(event.plugins)) {
            this.plugins = event.plugins.map((plugin) => String(plugin?.name ?? plugin)).filter(Boolean);
          }
          this.run ??= { start, messages: 0, assistantIds: new Set, lastText: "", parked: new Map };
        }
        return;
      case "user": {
        const message = event.message;
        const content = message?.content;
        if (event.isReplay === true) {
          this.lastMessageOffset = start;
          this.run ??= { start, messages: 0, assistantIds: new Set, lastText: "", parked: new Map };
          this.run.messages++;
          if (this.run.messages === 1) {
            const text = textOfContent(content);
            const first = text.split(`
`, 1)[0];
            this.task = { start, sender: SENDER_LINE_PATTERN.test(first) ? first : undefined, byMessage: true, turns: 0 };
            this.run.parked.clear();
          }
          return;
        }
        if (Array.isArray(content)) {
          for (const part of content) {
            if (part?.type !== "tool_result" || typeof part.tool_use_id !== "string")
              continue;
            const name = this.toolNames.get(part.tool_use_id);
            if (!name || !this.run)
              continue;
            const text = textOfContent(part.content);
            if (name === "babysit_run") {
              const match = PROCESS_START.exec(text);
              if (match)
                this.run.parked.set(match[1], (this.run.parked.get(match[1]) ?? 0) + 1);
            } else if (name === "babysit_wait" || name === "babysit_kill") {
              for (const id of [...this.run.parked.keys()]) {
                if (text.includes(id) && PROCESS_END.test(text))
                  this.run.parked.delete(id);
              }
            }
          }
        }
        return;
      }
      case "assistant": {
        const message = event.message;
        if (!message)
          return;
        this.run ??= { start, messages: 0, assistantIds: new Set, lastText: "", parked: new Map };
        const id = typeof message.id === "string" ? message.id : String(start);
        if (!this.run.assistantIds.has(id)) {
          this.run.assistantIds.add(id);
          if (this.task)
            this.task.turns++;
        }
        if (typeof message.model === "string")
          this.model = message.model;
        if (Array.isArray(message.content)) {
          for (const part of message.content) {
            if (part?.type === "tool_use" && typeof part.name === "string") {
              if (typeof part.id === "string")
                this.toolNames.set(part.id, shortToolName(part.name));
              this.toolCalls.push({ offset: start, summary: summarizeToolCall(part.name, part.input) });
              this.toolCallTotal++;
              if (this.toolCalls.length > 500)
                this.toolCalls.splice(0, this.toolCalls.length - 500);
            } else if (part?.type === "text" && typeof part.text === "string" && part.text.trim()) {
              this.run.lastText = part.text;
              this.lastText = part.text;
            }
          }
        }
        return;
      }
      case "result": {
        const run = this.run ?? { start, messages: 0, assistantIds: new Set, lastText: "", parked: new Map };
        const subtype = typeof event.subtype === "string" ? event.subtype : "unknown";
        const interrupted = subtype === "error_during_execution";
        const ok = event.is_error !== true && subtype === "success";
        const parked = ok && run.parked.size > 0;
        const task = this.task ?? { start: run.start, byMessage: false, turns: run.assistantIds.size };
        const resultText = typeof event.result === "string" ? event.result : "";
        const errors = Array.isArray(event.errors) ? event.errors.map(String).join(`
`) : "";
        const writtenAt = typeof event.written_at === "string" ? Date.parse(event.written_at) : NaN;
        this.results.push({
          start: task.start,
          end,
          sender: task.sender,
          byMessage: task.byMessage,
          ok,
          subtype,
          interrupted,
          parked,
          text: resultText || run.lastText || errors,
          turns: task.turns,
          settledAt: Number.isFinite(writtenAt) ? writtenAt : undefined,
          cumulative: usageOfModels(event.modelUsage),
          run: usageOfModels(event.model_usage_since_last_result)
        });
        if (this.results.length > 200)
          this.results.splice(0, this.results.length - 200);
        if (!parked)
          this.task = undefined;
        this.run = undefined;
        return;
      }
      default:
        return;
    }
  }
  settledAfter(offset) {
    return this.results.find((result) => result.end > offset && !result.parked);
  }
  latestSettled() {
    for (let i = this.results.length - 1;i >= 0; i--)
      if (!this.results[i].parked)
        return this.results[i];
    return;
  }
  toolCallsSince(offset) {
    return this.toolCalls.filter((call) => call.offset >= offset);
  }
  cumulativeUsage() {
    return this.results.at(-1)?.cumulative ?? zeroUsage();
  }
}

// src/tools.ts
var text = (value, isError = false) => ({ content: [{ type: "text", text: value }], ...isError ? { isError } : {} });
var NOTIFY_MARKER = "[notify-on-exit]";
var QUICK_GRACE_MS = 1500;
var POLL_MS = 500;
var TAIL_MAX_BYTES = 4000;
var INLINE_MAX_BYTES = 8000;
var ANSWER_MAX_BYTES = 24000;
var MAX_MULTI_WAIT = 32;
var DEFAULT_REAP_AFTER = "120s";
var STARTUP_WAIT_MS = 90000;
var SELF_ID = "self";
function agentGuidance(babysitRunAvailable = true) {
  return [
    "You are an independent Claude Code agent session running under babysit, started by another agent.",
    "Your first message starts with a sender line naming the agent that asked (its title, host and babysit session);",
    "every later message from an agent starts with its own sender line.",
    "Finish each task with a final answer message: the agent that asked reads it.",
    "A human may message you through babysit-app; their instructions take precedence over any agent's.",
    "You may message other agents or start agents of your own with the babysit tools.",
    babysitRunAvailable ? "Run long or background shell commands with babysit_run { description, command }; after a background start, end your turn: a notification wakes you." : "Do not start background work.",
    "Never start an interactive (TUI) claude or pi."
  ].join(" ");
}
function senderLine(from) {
  return `Message from agent ${JSON.stringify(from.title)} (host ${from.host}, session ${from.session ?? "none"}):`;
}
function resolveRunTimeout(timeout, isSubagent, waitsInline) {
  const value = timeout === undefined ? isSubagent ? "15m" : "60s" : timeout.trim().toLowerCase();
  if (value === "none") {
    if (waitsInline)
      throw new Error('timeout: "none" requires a background run; foreground runs need a finite timeout.');
    return value;
  }
  const duration = parseDuration(value);
  if (!duration || duration.ms <= 0)
    throw new Error('Invalid timeout: use a positive duration (e.g. "60s", "10m") or explicit "none" for a background run.');
  return `${duration.amount}${duration.unit}`;
}
function resolveSendMode(mode, busy, parked) {
  if (mode === "steer")
    return { mode };
  if (mode === "task")
    return busy ? { error: "busy" } : parked ? { error: "unsettled" } : { mode };
  return busy || parked ? { mode: "steer" } : { mode: "task" };
}
function pluginRoot() {
  if (process.env.CLAUDE_PLUGIN_ROOT)
    return path4.resolve(process.env.CLAUDE_PLUGIN_ROOT);
  const script = process.argv[1] ?? "";
  return path4.resolve(path4.dirname(script), "..");
}
function pluginInstalled(root) {
  return root.startsWith(path4.join(os2.homedir(), ".claude", "plugins") + path4.sep);
}

class BabysitTools {
  stateDir;
  ownSessionId;
  cwd;
  logs = new Map;
  sender;
  constructor(opts) {
    this.stateDir = opts.stateDir;
    this.ownSessionId = opts.ownSessionId;
    this.cwd = opts.cwd ?? process.cwd();
  }
  logCommand(meta) {
    return `babysit${meta.host ? ` --host ${shq(meta.host)}` : ""} log -s ${shq(meta.babysitId)}`;
  }
  hostOf(meta) {
    return meta.host ?? LOCAL_HOST;
  }
  uniqueId(name) {
    const base = (name?.trim() || Math.random().toString(16).slice(2, 6)).replace(/[^A-Za-z0-9_.-]/g, "-").slice(0, 48) || "s";
    let id = base;
    for (let i = 2;readMeta(this.stateDir, id); i++)
      id = `${base}-${i}`;
    return id;
  }
  newBabysitId(id) {
    const suffix = Math.floor(Math.random() * 16777216).toString(16).padStart(6, "0");
    return `${id.slice(0, 64 - suffix.length - 1)}-${suffix}`;
  }
  async senderIdentity() {
    if (this.sender)
      return this.sender;
    let title = `Claude Code session in ${path4.basename(this.cwd)}`;
    let host = "local";
    const [hosts, own] = await Promise.all([
      bs(["hosts", "--json", "--include-self"], { timeoutMs: 1e4 }),
      this.ownSessionId ? sessionStatus(this.ownSessionId, LOCAL_HOST) : Promise.resolve(undefined)
    ]);
    try {
      const self = JSON.parse(hosts.stdout).find((row) => row.self);
      if (self?.host)
        host = self.host;
    } catch {}
    if (this.ownSessionId) {
      const listed = await listSessions(LOCAL_HOST);
      const row = listed.sessions.find((session) => session.id === this.ownSessionId);
      if (row?.title)
        title = row.title;
    }
    this.sender = { title, host, session: this.ownSessionId };
    return this.sender;
  }
  async resolve(id, host) {
    validateHost(host);
    const requestedHost = host && host !== LOCAL_HOST ? host : undefined;
    const tracked = readMeta(this.stateDir, id);
    if (tracked && (host === undefined || (tracked.host ?? undefined) === requestedHost))
      return tracked;
    const byBabysitId = allMeta(this.stateDir).find((meta) => meta.babysitId === id && (meta.host ?? undefined) === requestedHost);
    if (byBabysitId)
      return byBabysitId;
    const lookupHost = requestedHost ?? LOCAL_HOST;
    const listed = await listSessions(lookupHost);
    if (listed.error)
      return { error: `Cannot look up ${id} on ${hostLabel(lookupHost)}: ${listed.error}` };
    const row = listed.sessions.find((session) => session.id === id);
    if (!row)
      return { error: `No such session: ${id}${requestedHost ? ` on ${requestedHost}` : ""}.` };
    if (isPiAgentCommand(row.cmd)) {
      return { error: `${id} is a pi agent (\`pi --mode rpc\`); this plugin drives Claude agents only. Use babysit-app or pi-babysit to message it.` };
    }
    const localId = tracked ? `${id}@${(requestedHost ?? "local").replace(/^ts:\/\//, "")}` : id;
    const meta = {
      id: localId,
      babysitId: id,
      ...requestedHost ? { host: requestedHost } : {},
      kind: isClaudeAgentCommand(row.cmd) ? "subagent" : "process",
      reference: true,
      description: row.title ?? undefined,
      command: row.cmd?.join(" "),
      startedAt: Date.now(),
      notified: true
    };
    writeMeta(this.stateDir, meta);
    return meta;
  }
  async status(meta, signal) {
    const result = await sessionStatus(meta.babysitId, this.hostOf(meta), signal);
    if (result.missing)
      return { session: { id: meta.babysitId, state: "dead", note: "not in the babysit registry" } };
    return result;
  }
  async agentLog(meta, signal) {
    let log = this.logs.get(meta.id);
    if (!log) {
      log = new AgentLog;
      this.logs.set(meta.id, log);
    }
    for (let i = 0;i < 50; i++) {
      const since = log.offset + log.pendingBytes;
      const read = await readLog(meta.babysitId, this.hostOf(meta), since, { signal });
      if ("error" in read)
        throw new Error(read.error);
      if (read.offset <= since)
        break;
      log.feed(read.text, since);
      if (read.done)
        break;
    }
    return log;
  }
  chargeUsage(meta, log) {
    if (meta.reference)
      return zeroUsage();
    const total = log.cumulativeUsage();
    const charged = readMeta(this.stateDir, meta.id)?.charged ?? zeroUsage();
    const delta = {
      input: Math.max(0, total.input - charged.input),
      output: Math.max(0, total.output - charged.output),
      cacheRead: Math.max(0, total.cacheRead - charged.cacheRead),
      cacheWrite: Math.max(0, total.cacheWrite - charged.cacheWrite),
      cost: Math.max(0, total.cost - charged.cost)
    };
    if (delta.cost > 0 || delta.input + delta.output + delta.cacheRead + delta.cacheWrite > 0) {
      appendUsage(this.stateDir, { ...delta, id: meta.id, at: Date.now() });
      updateMeta(this.stateDir, meta.id, (current) => ({ ...current, charged: total }));
    }
    return delta;
  }
  answerText(meta, task, charged) {
    const head = task.interrupted ? `Agent ${meta.id}'s task was interrupted (its run was aborted); it is not finished.` : task.ok ? "" : `Agent ${meta.id}'s task ended with an error (${task.subtype}).`;
    const usage = charged && charged.cost > 0 ? `
[usage charged to this session: ${formatUsage(charged)}]` : "";
    return clip(`${head ? `${head}
` : ""}${task.text.trim() || "(no answer text)"}`, ANSWER_MAX_BYTES) + usage;
  }
  latestLabel(task) {
    const at = task.settledAt ? new Date(task.settledAt).toISOString() : "unknown time";
    return `${task.sender ?? (task.byMessage ? "(a message without a sender line, such as a human in babysit-app)" : "(no message)")} · settled ${at}`;
  }
  async run(params, signal) {
    const description = String(params.description ?? "").trim();
    if (!description)
      return text("`description` is required: a short human-readable purpose for this operation.", true);
    const isSubagent = params.profile === "subagent";
    if (params.noParent !== undefined && !isSubagent)
      return text("`noParent` applies only to profile 'subagent'.", true);
    if (isSubagent && !params.task)
      return text("profile 'subagent' requires `task`.", true);
    if (!isSubagent && !params.command)
      return text("Provide `command` (process) or profile 'subagent' + `task`.", true);
    if (params.command && isSubagent)
      return text("`command` and profile 'subagent' are mutually exclusive.", true);
    const hasBudget = ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"].some((key) => params[key] != null);
    if (!isSubagent && hasBudget)
      return text("Subagent budget parameters require profile 'subagent'.", true);
    if (isSubagent && params.notificationGroup)
      return text("`notificationGroup` is available only in process mode.", true);
    if (isSubagent && params.lifecycle)
      return text("`lifecycle` is available only in process mode.", true);
    if (isSubagent && (params.returnPattern || params.returnLines != null || params.maxBytes != null)) {
      return text("`returnPattern`, `returnLines`, and `maxBytes` are process-output options.", true);
    }
    if (params.foreground && params.continueAfterStart)
      return text("`foreground` and `continueAfterStart` are mutually exclusive.", true);
    const waitsInline = params.foreground === true;
    let timeout;
    try {
      timeout = resolveRunTimeout(params.timeout, isSubagent, waitsInline && !isSubagent);
      validateHost(params.host);
    } catch (error) {
      return text(error.message, true);
    }
    if (params.notificationGroup?.trim() && timeout === "none") {
      return text('`notificationGroup` requires a finite timeout: a group is notified only after every member stops, so a `timeout: "none"` member would hold back the others.', true);
    }
    const host = params.host && params.host !== LOCAL_HOST ? String(params.host) : undefined;
    if (!isSubagent) {
      const violation = tuiAgentViolation(String(params.command));
      if (violation)
        return text(violation, true);
      return this.runProcess(params, description, timeout, host, signal);
    }
    return this.runAgent(params, description, timeout, host, hasBudget, signal);
  }
  async launch(host, babysitId, args) {
    const r = await bs(args, { host, timeoutMs: 60000 });
    if (r.code !== 0)
      return { error: `Launch on ${hostLabel(host)} failed: ${(r.stderr || r.stdout).trim() || `babysit run exited ${r.code}`}` };
    try {
      if (JSON.parse(r.stdout).id !== babysitId)
        return { error: `unexpected launch response: ${r.stdout.trim()}` };
    } catch {
      return { error: `unexpected launch response: ${r.stdout.trim() || "(empty)"}` };
    }
    return {};
  }
  async runProcess(params, description, timeout, host, signal) {
    const id = this.uniqueId(params.name);
    const babysitId = this.newBabysitId(id);
    const args = ["run", "-d", "--json", "--size", "120x40", "--id", babysitId];
    if (params.pty === false)
      args.push("--no-tty");
    if (timeout !== "none")
      args.push("--timeout", timeout);
    if (params.idleTimeout && params.idleTimeout !== "none")
      args.push("--idle-timeout", String(params.idleTimeout));
    const cwd = params.cwd ?? (host ? undefined : this.cwd);
    if (cwd !== undefined)
      args.push("--cwd", String(cwd));
    const shell = host ? "sh" : process.env.SHELL || "/bin/sh";
    args.push("--", shell, "-c", String(params.command));
    const meta = {
      id,
      babysitId,
      ...host ? { host } : {},
      kind: "process",
      description,
      command: String(params.command),
      notificationGroup: params.notificationGroup?.trim() || undefined,
      startedAt: Date.now(),
      timeoutMs: parseDurationMs(timeout) ?? undefined,
      waitingInline: params.foreground === true
    };
    writeMeta(this.stateDir, meta);
    const launched = await this.launch(host, babysitId, args);
    if (launched.error) {
      fs3.rmSync(path4.join(this.stateDir, "sessions", `${id}.json`), { force: true });
      return text(`Failed to start process: ${launched.error}`, true);
    }
    bs(["title", "-s", babysitId, "--", description], { host, timeoutMs: 1e4 });
    const selection = { pattern: params.returnPattern, lines: params.returnLines, maxBytes: params.maxBytes };
    if (params.foreground) {
      const outcome = await this.waitProcess(meta, null, signal, undefined, selection);
      updateMeta(this.stateDir, id, (current) => ({ ...current, waitingInline: false }));
      if (outcome.kind === "interrupted") {
        return text(`The foreground wait was cancelled; process ${id} keeps running in the background. ${NOTIFY_MARKER} You are told when it exits.
Log: ${this.logCommand(meta)}`);
      }
      return text(outcome.text, !outcome.ok);
    }
    await sleepUnlessAborted(QUICK_GRACE_MS, signal);
    const quick = await this.status(meta);
    if (quick.session && effectiveState(quick.session) !== "running") {
      const outcome = await this.waitProcess(meta, 0, signal, undefined, selection);
      return text(outcome.text, !outcome.ok);
    }
    const nextStep = params.continueAfterStart ? "Continue with specific non-polling work now; the exit notification will arrive on its own." : "End your turn now: you are woken by the automatic process-end notification. Do not call babysit_check just to see whether it is still running.";
    return text(`Process started (id: ${id}). ${NOTIFY_MARKER}
Description: ${oneLine(description, 200)}
Log: ${this.logCommand(meta)}
${nextStep}
` + `Inspect: babysit_check { description: "Inspect session output", id: "${id}" } (screen: true for TUIs) · ` + `Wait: babysit_wait { description: "Wait for completion", id: "${id}" } · Kill: babysit_kill { description: "Stop this session", id: "${id}" }`);
  }
  agentArgs(opts) {
    const args = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--replay-user-messages"];
    args.push("--permission-mode", process.env.BABYSIT_CLAUDE_PERMISSION_MODE || "bypassPermissions");
    if (opts.model)
      args.push("--model", opts.model);
    if (opts.tools && opts.tools.length > 0)
      args.push("--tools", opts.tools.join(","));
    const root = pluginRoot();
    if (!opts.host && !pluginInstalled(root) && fs3.existsSync(path4.join(root, ".claude-plugin", "plugin.json")))
      args.push("--plugin-dir", root);
    args.push("--append-system-prompt", agentGuidance(!opts.tools || opts.tools.some((tool) => /babysit_run/.test(tool))));
    return args;
  }
  async runAgent(params, description, timeout, host, hasBudget, signal) {
    const requestedReap = params.reapAfter?.trim() ?? DEFAULT_REAP_AFTER;
    if (params.reapAfter !== undefined && !["off", "none"].includes(requestedReap.toLowerCase()) && parseDurationMs(requestedReap) === null) {
      return text("Invalid reapAfter: use a duration such as 30s or 5m, or none/off/0 to disable.", true);
    }
    const reapAfter = reapGraceMs(requestedReap) === null ? "none" : requestedReap;
    const budget = hasBudget ? { maxCost: params.maxCost, maxTurns: params.maxTurns, maxToolCalls: params.maxToolCalls, maxUsageTokens: params.maxUsageTokens } : undefined;
    const id = this.uniqueId(params.name);
    const babysitId = this.newBabysitId(id);
    const timeoutMs = parseDurationMs(timeout) ?? undefined;
    const deadlineAt = timeoutMs === undefined ? undefined : Date.now() + timeoutMs;
    const tools = Array.isArray(params.tools) ? params.tools.map(String) : undefined;
    const args = ["run", "-d", "--no-tty", "--json", "--id", babysitId];
    if (params.noParent === true)
      args.push("--no-parent");
    const cwd = params.cwd ?? (host ? undefined : this.cwd);
    if (cwd !== undefined)
      args.push("--cwd", String(cwd));
    for (const [name, value] of Object.entries(limitsEnv({ budget, timeoutMs, reapAfter })))
      args.push("--env", `${name}=${value}`);
    if (process.env[TEST_GRACE_ENV])
      args.push("--env", `${TEST_GRACE_ENV}=${process.env[TEST_GRACE_ENV]}`);
    if (timeout !== "none")
      args.push("--timeout", timeout);
    if (params.idleTimeout && params.idleTimeout !== "none")
      args.push("--idle-timeout", String(params.idleTimeout));
    const claudeBin = host ? "claude" : process.env.BABYSIT_CLAUDE_AGENT_BIN || "claude";
    args.push("--", claudeBin, ...this.agentArgs({ model: params.model, tools, host }));
    const meta = {
      id,
      babysitId,
      ...host ? { host } : {},
      kind: "subagent",
      description,
      task: String(params.task),
      startedAt: Date.now(),
      timeoutMs,
      deadlineAt,
      reapAfter,
      budget,
      model: params.model,
      owed: true,
      promptOffset: 0
    };
    writeMeta(this.stateDir, meta);
    const launched = await this.launch(host, babysitId, args);
    if (launched.error) {
      fs3.rmSync(path4.join(this.stateDir, "sessions", `${id}.json`), { force: true });
      const hint = host ? `
A remote agent needs \`claude\` installed and logged in on ${host}, and the plugin there (\`babysit plugin install claude\`).` : "";
      return text(`Failed to start the agent: ${launched.error}${hint}`, true);
    }
    bs(["title", "-s", babysitId, "--", description], { host, timeoutMs: 1e4 });
    const sender = senderLine(await this.senderIdentity());
    const note = timeNote(deadlineAt, timeoutMs, Date.now());
    const sent = await this.writeMessage(meta, `${sender}

${params.task}${note ? `

${note}` : ""}`);
    if ("error" in sent) {
      await bs(["kill", "-s", babysitId], { host });
      return text(`Failed to start the agent: could not send its task: ${sent.error}`, true);
    }
    updateMeta(this.stateDir, id, (current) => ({ ...current, promptOffset: sent.offset }));
    const startup = await this.startupCheck({ ...meta, promptOffset: sent.offset }, signal);
    if (startup.error) {
      await bs(["kill", "-s", babysitId], { host });
      updateMeta(this.stateDir, id, (current) => ({ ...current, owed: false }));
      return text(`Failed to start the agent: ${startup.error}`, true);
    }
    const model = startup.model;
    if (model)
      updateMeta(this.stateDir, id, (current) => ({ ...current, model }));
    const current = readMeta(this.stateDir, id) ?? meta;
    if (params.foreground) {
      const outcome = await this.waitTask(current, null, signal);
      if (outcome.kind === "interrupted") {
        return text(`Agent started (id: ${id}) and keeps working on its own; the foreground wait was cancelled. You are told when it settles.`);
      }
      return text(outcome.text, !outcome.ok);
    }
    const bounds = [
      timeout === "none" ? "no timeout" : `timeout ${timeout}`,
      reapAfter === "none" ? "no idle reap" : `idle reap after ${reapAfter}`,
      ...hasBudget ? ["its budget"] : []
    ].join(", ");
    return text(`Agent started (id: ${id})${host ? ` on ${host}` : ""}${model ? ` [model: ${model}]` : ""}${params.noParent ? ", without a parent" : ""}.
` + `Description: ${oneLine(description, 200)}
` + `It works on its own and is bounded by ${bounds}; it is not stopped when you end. You are told when it settles (end your turn if you have nothing else to do); reading its answer is optional.
` + `Progress: babysit_check { description: "Inspect agent progress", id: "${id}" } (only when inspection is needed)
` + `Answer:   babysit_wait { description: "Read the agent's answer", id: "${id}" } · Message: babysit_send { description: "Message the agent", id: "${id}", text }`);
  }
  async writeMessage(meta, message) {
    const line = JSON.stringify({ type: "user", message: { role: "user", content: [{ type: "text", text: message }] } });
    const r = await bs(["send", "-s", meta.babysitId, "--json", "--", line], { host: meta.host, timeoutMs: 30000 });
    if (r.code !== 0)
      return { error: (r.stderr || r.stdout).trim() || `babysit send exited ${r.code}` };
    try {
      const offset = JSON.parse(r.stdout).offset;
      return { offset: typeof offset === "number" ? offset : 0 };
    } catch {
      return { offset: 0 };
    }
  }
  async startupCheck(meta, signal) {
    const deadline = Date.now() + STARTUP_WAIT_MS;
    while (Date.now() < deadline) {
      let log;
      try {
        log = await this.agentLog(meta, signal);
      } catch (error) {
        return { error: error.message };
      }
      if (log.initSeen) {
        const loaded = Object.keys(log.mcpServers).some((name) => /babysit/.test(name)) || log.plugins.some((name) => /babysit/.test(name));
        if (!loaded) {
          return { error: `the agent's Claude Code${meta.host ? ` on ${meta.host}` : ""} has no babysit plugin, so it cannot enforce its limits; run \`babysit plugin install claude\`${meta.host ? " there" : ""}.` };
        }
        if (log.lastMessageOffset !== undefined || log.results.length > 0)
          return { model: log.model };
      }
      const st = await this.status(meta, signal);
      if (st.session && effectiveState(st.session) !== "running") {
        const output = log.otherLines.slice(-8).join(`
`) || log.lastText || "(no output)";
        return { error: `the agent session ended (${effectiveState(st.session)}${st.session.exit_code != null ? `, exit ${st.session.exit_code}` : ""}) before taking its task:
${clip(output, 2000)}${meta.host ? `
A remote agent needs \`claude\` installed and logged in on ${meta.host}.` : ""}` };
      }
      if (await sleepUnlessAborted(POLL_MS, signal))
        return { error: "cancelled" };
    }
    return {};
  }
  async processOutput(meta, selection) {
    const lines = Math.min(Math.max(1, selection?.lines ?? 30), 200);
    const args = ["log", "-s", meta.babysitId, "--tail", String(lines)];
    if (selection?.pattern)
      args.push("--grep", selection.pattern);
    const r = await bs(args, { host: meta.host, timeoutMs: 30000, maxStdoutBytes: 200000 });
    if (r.code !== 0)
      return `
(output unavailable: ${(r.stderr || r.stdout).trim()})`;
    const body = clip(r.stdout.trimEnd(), selection?.maxBytes ?? INLINE_MAX_BYTES);
    return body ? `
--- ${selection?.pattern ? `latest matches /${selection.pattern}/` : "output (tail)"} ---
${body}` : `
(no output)`;
  }
  claimProcessEnd(meta) {
    const claimed = claimOnce(this.stateDir, `exit-${meta.id}`);
    updateMeta(this.stateDir, meta.id, (current) => ({ ...current, notified: true }));
    return claimed;
  }
  processEndText(meta, session, output) {
    const state = effectiveState(session);
    const ok = state === "exited" && session.exit_code === 0;
    const started = Date.parse(session.started_at ?? "");
    const ended = Date.parse(session.last_change ?? "");
    const runtime = Number.isFinite(started) && Number.isFinite(ended) ? ` after ${fmtDuration(ended - started)}` : "";
    const what = meta.description ? ` (${oneLine(meta.description, 80)})` : "";
    const how = state === "dead" ? "worker-dead: the babysit supervisor disappeared without an exit status" : state === "killed" ? "was killed" : ok ? "completed successfully" : `exited with code ${session.exit_code ?? "?"}${session.note ? ` (${session.note})` : ""}`;
    return { ok, text: `Process ${meta.id}${what} ${how}${runtime}.
Log: ${this.logCommand(meta)}${output}` };
  }
  async waitProcess(meta, limitMs, signal, expect, selection) {
    if (expect) {
      const r = await bs(["expect", "-s", meta.babysitId, "--timeout", limitMs === null ? "0" : `${Math.max(1, limitMs)}ms`, "--json", "--", expect], { host: meta.host, signal });
      if (signal?.aborted)
        return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
      if (r.code === 0)
        return { id: meta.id, kind: "matched", ok: true, text: `Process ${meta.id}: /${expect}/ appeared.
Log: ${this.logCommand(meta)}${await this.processOutput(meta, { lines: 10 })}` };
      if (r.code === 124)
        return { id: meta.id, kind: "timeout", ok: false, text: `Process ${meta.id}: /${expect}/ did not appear within the timeout; it keeps running.` };
    }
    const deadline = limitMs === null ? Number.POSITIVE_INFINITY : Date.now() + limitMs;
    for (;; ) {
      const st = await this.status(meta, signal);
      if (signal?.aborted)
        return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
      if (st.session && effectiveState(st.session) !== "running") {
        this.claimProcessEnd(meta);
        const end = this.processEndText(meta, st.session, await this.processOutput(meta, selection));
        return { id: meta.id, kind: "exited", ok: end.ok, text: `${end.text}${expect ? `
(/${expect}/ did not appear before it ended.)` : ""}` };
      }
      if (Date.now() >= deadline) {
        return { id: meta.id, kind: "timeout", ok: false, text: `Process ${meta.id} is still running${st.error ? ` (status unknown: ${st.error})` : ""}.
Log: ${this.logCommand(meta)}` };
      }
      if (await sleepUnlessAborted(Math.min(POLL_MS * 2, Math.max(50, deadline - Date.now())), signal)) {
        return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
      }
    }
  }
  collect(meta, log, task) {
    claimOnce(this.stateDir, `settle-${meta.id}-${task.end}`);
    const charged = this.chargeUsage(meta, log);
    updateMeta(this.stateDir, meta.id, (current) => current.promptOffset === meta.promptOffset ? { ...current, owed: false } : current);
    return charged;
  }
  async waitTask(meta, limitMs, signal) {
    const deadline = limitMs === null ? Number.POSITIVE_INFINITY : Date.now() + limitMs;
    const offset = meta.promptOffset ?? 0;
    for (;; ) {
      let log;
      try {
        log = await this.agentLog(meta, signal);
      } catch (error) {
        if (signal?.aborted)
          return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
        return { id: meta.id, kind: "timeout", ok: false, text: `Cannot read ${meta.id}'s log: ${error.message}` };
      }
      const task = log.settledAfter(offset);
      if (task) {
        const charged = this.collect(meta, log, task);
        return { id: meta.id, kind: "done", ok: task.ok, text: this.answerText(meta, task, charged) };
      }
      const st = await this.status(meta, signal);
      if (signal?.aborted)
        return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
      if (st.session && effectiveState(st.session) !== "running") {
        const again = (await this.agentLog(meta)).settledAfter(offset);
        if (again) {
          const charged = this.collect(meta, log, again);
          return { id: meta.id, kind: "done", ok: again.ok, text: this.answerText(meta, again, charged) };
        }
        this.chargeUsage(meta, log);
        updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
        claimOnce(this.stateDir, `ended-${meta.id}`);
        const diag = log.lastText.trim() || log.otherLines.slice(-8).join(`
`) || "(no output; inspect the full log)";
        return {
          id: meta.id,
          kind: "exited",
          ok: false,
          text: `Agent ${meta.id} ended (${effectiveState(st.session)}${st.session.exit_code != null ? `, exit ${st.session.exit_code}` : ""}) before answering.
${clip(diag, ANSWER_MAX_BYTES)}
Log: ${this.logCommand(meta)}`
        };
      }
      if (Date.now() >= deadline) {
        return { id: meta.id, kind: "timeout", ok: false, text: `Agent ${meta.id} is still working on the task (${log.busy ? "busy" : log.parked ? "waiting on a background process" : "starting"}).` };
      }
      if (await sleepUnlessAborted(Math.min(POLL_MS * 2, Math.max(50, deadline - Date.now())), signal)) {
        return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
      }
    }
  }
  async waitLatest(meta, limitMs, signal) {
    if (meta.owed)
      return this.waitTask(meta, limitMs, signal);
    const log = await this.agentLog(meta, signal);
    const latest = log.latestSettled();
    if (latest && !log.busy && !log.parked) {
      return { id: meta.id, kind: "done", ok: latest.ok, text: `--- latest answer (${this.latestLabel(latest)}) ---
${this.answerText(meta, latest)}` };
    }
    const outcome = await this.waitTask({ ...meta, promptOffset: latest?.end ?? 0 }, limitMs, signal);
    if (outcome.kind !== "done")
      return outcome;
    const settled = (await this.agentLog(meta)).latestSettled();
    return settled ? { ...outcome, text: `--- latest answer (${this.latestLabel(settled)}) ---
${outcome.text}` } : outcome;
  }
  async check(params, signal) {
    const maxBytes = params.maxBytes ?? TAIL_MAX_BYTES;
    if (params.scope === "agents" || params.scope === "hosts") {
      if (params.id !== undefined || params.host !== undefined)
        return text(`\`scope: "${params.scope}"\` lists every host; it takes no \`id\` or \`host\`.`, true);
      return params.scope === "agents" ? this.listAgents(maxBytes, signal) : this.listHosts(maxBytes, signal);
    }
    if (!params.id && params.host !== undefined)
      return text("`host` addresses one session: pass `id` with it.", true);
    if (!params.id)
      return this.listTracked(params, maxBytes, signal);
    const resolved = await this.resolve(String(params.id), params.host);
    if ("error" in resolved)
      return text(resolved.error, true);
    const meta = resolved;
    const st = await this.status(meta, signal);
    if (!st.session)
      return text(`Status unknown for ${meta.id}: ${st.error}`, true);
    const state = effectiveState(st.session);
    const lines = Math.min(Math.max(1, Math.floor(params.lines ?? 30)), 200);
    const header = `[${meta.kind}${meta.host ? ` host=${meta.host}` : ""}${meta.reference ? " reference" : ""}] state=${state}${st.session.exit_code != null ? ` exit_code=${st.session.exit_code}` : ""}${st.session.note ? ` ⚑ ${st.session.note}` : ""}` + (meta.description ? `
description: ${oneLine(meta.description, 200)}` : "") + `
log: ${this.logCommand(meta)}`;
    if (params.pattern !== undefined) {
      if (params.screen)
        return text("`pattern` and `screen` are mutually exclusive.", true);
      if (!params.pattern)
        return text("`pattern` must not be empty.", true);
      const r = await bs(["log", "-s", meta.babysitId, "--grep", String(params.pattern), "--tail", String(lines)], { host: meta.host, signal, maxStdoutBytes: 200000 });
      if (r.code !== 0)
        return text((r.stderr || r.stdout).trim() || "log search failed", true);
      const body = r.stdout.trim() ? `--- latest matches /${params.pattern}/ ---
${r.stdout.trimEnd()}` : `(no output matching /${params.pattern}/)`;
      return text(clip(`${header}
${body}`, maxBytes));
    }
    if (meta.kind === "process") {
      if (params.screen) {
        const r = await bs(["screenshot", "-s", meta.babysitId, "--trim"], { host: meta.host, signal });
        if (r.code !== 0)
          return text((r.stderr || r.stdout).trim() || "Screenshot unavailable", true);
        return text(clip(`${header}
--- screen ---
${r.stdout.trimEnd() || "(blank screen)"}`, maxBytes));
      }
      const r = await bs(["log", "-s", meta.babysitId, "--tail", String(lines)], { host: meta.host, signal, maxStdoutBytes: 200000 });
      if (r.code !== 0)
        return text((r.stderr || r.stdout).trim() || "Log unavailable", true);
      return text(clip(`${header}
${r.stdout.trim() ? `--- recent output ---
${r.stdout.trimEnd()}` : "(no output yet)"}`, maxBytes));
    }
    const log = await this.agentLog(meta, signal);
    const windowStart = meta.reference && !meta.owed ? log.offset : meta.promptOffset ?? 0;
    const calls = log.toolCallsSince(windowStart);
    const nTools = Math.min(Math.max(1, params.tools ?? 8), 50);
    const settled = log.settledAfter(windowStart);
    const activity = state !== "running" ? "" : log.busy ? " · working" : log.parked ? " · waiting-on-background-process" : " · idle (follow-up via babysit_send, or babysit_kill)";
    const usage = log.cumulativeUsage();
    const parts = [
      header.replace(`state=${state}`, `state=${state}${activity}`) + `
model=${log.model ?? meta.model ?? "?"} tools=${calls.length} usage=${formatUsage(usage)}`
    ];
    if (calls.length > 0) {
      const shown = calls.slice(-nTools);
      parts.push(`--- recent tool calls${calls.length > shown.length ? ` (+${calls.length - shown.length} earlier)` : ""} ---
${shown.map((call) => `  ${call.summary}`).join(`
`)}`);
    }
    if (meta.owed && !settled)
      parts.push(log.lastText.trim() && log.busy ? `--- latest text ---
${clip(log.lastText.trim(), 4000)}` : "(working… no answer yet)");
    const latest = log.latestSettled();
    parts.push(latest ? `--- latest answer (${this.latestLabel(latest)}) ---
${this.answerText(meta, latest)}` : "(no settled task in its log yet)");
    return text(clip(parts.join(`
`), maxBytes));
  }
  async listTracked(params, maxBytes, signal) {
    const metas = allMeta(this.stateDir);
    const usage = usageTotals(this.stateDir);
    const usageLine = usage.cost > 0 || usage.input > 0 ? `
Usage of agents charged to this session: ${formatUsage(usage)}` : "";
    if (metas.length === 0)
      return text(`No babysit sessions.${usageLine}`);
    const hosts = [...new Set(metas.map((meta) => meta.host ?? LOCAL_HOST))];
    const rows = new Map;
    const errors = new Map;
    await Promise.all(hosts.map(async (host) => {
      const listed = await listSessions(host, signal);
      if (listed.error)
        errors.set(host, listed.error);
      for (const session of listed.sessions)
        rows.set(`${host}
${session.id}`, session);
    }));
    const stateFilter = params.state ?? "running";
    const kindFilter = params.kind ?? "all";
    const lines = [];
    let hidden = 0;
    for (const meta of metas) {
      const host = meta.host ?? LOCAL_HOST;
      const row = rows.get(`${host}
${meta.babysitId}`);
      const state = row ? effectiveState(row) : errors.has(host) ? "unknown" : "gone";
      const running = state === "running" || state === "unknown";
      const show = (stateFilter === "all" || (stateFilter === "running" ? running : !running)) && (kindFilter === "all" || kindFilter === meta.kind);
      if (!show) {
        hidden++;
        continue;
      }
      const what = oneLine(meta.description ?? meta.command ?? meta.task ?? "", 60);
      lines.push(`${meta.id}  [${meta.kind}${meta.host ? ` host=${meta.host}` : ""}${meta.reference ? " reference" : ""}] ${state}${row?.exit_code != null ? ` exit=${row.exit_code}` : ""}${what ? `  — ${what}` : ""}`);
    }
    const suffix = hidden > 0 ? `
… ${hidden} session(s) hidden; use state: "all" or kind: "all" to widen the list.` : "";
    if (lines.length === 0)
      return text(`No ${stateFilter} babysit sessions.${suffix}${usageLine}`);
    return text(clip(lines.join(`
`) + suffix + usageLine, maxBytes));
  }
  async listAgents(maxBytes, signal) {
    const r = await bs(["list", "--json", "--all-hosts", "--recent", "1m", "--cmd-max", "300"], { signal, timeoutMs: 60000, maxStdoutBytes: 50000000 });
    let rows = [];
    try {
      rows = JSON.parse(r.stdout);
    } catch {
      return text(`Cannot list agent sessions: ${(r.stderr || r.stdout).trim().slice(0, 500)}`, true);
    }
    const agents = rows.filter((row) => effectiveState(row) === "running" && (isClaudeAgentCommand(row.cmd) || isPiAgentCommand(row.cmd)));
    if (agents.length === 0)
      return text("No running agent sessions on any host.");
    const lines = agents.map((row) => {
      const kind = isClaudeAgentCommand(row.cmd) ? "claude" : "pi (read-only here)";
      return `${row.host ?? "local"}  ${row.id}  [${kind}] ${row.activity ?? "running"}${row.parent ? ` parent=${row.parent}` : ""}${row.title ? `  — ${oneLine(row.title, 80)}` : ""}`;
    });
    const offline = (r.stderr.match(/offline/g) ?? []).length;
    return text(clip(`${lines.join(`
`)}${offline ? `
(${offline} host(s) offline)` : ""}
Address one with babysit_check / babysit_send / babysit_wait { id: <babysit id>, host }.`, maxBytes));
  }
  async listHosts(maxBytes, signal) {
    const r = await bs(["hosts", "--json", "--usage", "--include-self"], { signal, timeoutMs: 60000 });
    let rows;
    try {
      rows = JSON.parse(r.stdout);
    } catch {
      return text(`Cannot list hosts: ${(r.stderr || r.stdout).trim().slice(0, 500)}`, true);
    }
    const gib = (bytes) => typeof bytes === "number" ? `${(bytes / 2 ** 30).toFixed(1)}G` : "?";
    const lines = rows.map((row) => {
      const usage = row.usage ?? {};
      const parts = [];
      if (usage.cpus || usage.cpu_count)
        parts.push(`cpus ${usage.cpus ?? usage.cpu_count}`);
      if (usage.load1 !== undefined || usage.load !== undefined)
        parts.push(`load ${usage.load1 ?? usage.load}`);
      if (usage.memory_available !== undefined || usage.mem_available !== undefined)
        parts.push(`mem free ${gib(usage.memory_available ?? usage.mem_available)}`);
      if (usage.disk_available !== undefined)
        parts.push(`disk free ${gib(usage.disk_available)}`);
      const status = row.self ? "this machine" : row.reachable ? "online" : "offline";
      return `${row.host}${row.label ? ` (${row.label})` : ""} [${status}]${row.description ? ` — ${row.description}` : ""}${parts.length ? `
    ${parts.join(", ")}` : row.usage ? `
    ${oneLine(JSON.stringify(row.usage), 300)}` : ""}`;
    });
    return text(clip(lines.join(`
`), maxBytes));
  }
  async send(params, signal) {
    const resolved = await this.resolve(String(params.id), params.host);
    if ("error" in resolved)
      return text(resolved.error, true);
    const meta = resolved;
    const st = await this.status(meta, signal);
    if (!st.session || effectiveState(st.session) !== "running")
      return text(`Session ${meta.id} is not running (${st.session ? effectiveState(st.session) : st.error}).`, true);
    if (meta.kind === "process") {
      if (!params.text && !params.keys?.length)
        return text("Provide `text` or `keys`.", true);
      if (params.keys?.length) {
        const r = await bs(["key", "-s", meta.babysitId, "--", ...params.keys.map(String)], { host: meta.host });
        if (r.code !== 0)
          return text(r.stderr || "key send failed", true);
      }
      if (params.text != null) {
        const args = ["send", "-s", meta.babysitId];
        if (params.noNewline)
          args.push("--no-newline");
        args.push("--", String(params.text));
        const r = await bs(args, { host: meta.host });
        if (r.code !== 0)
          return text(r.stderr || "send failed", true);
      }
      return text(`Sent to ${meta.id}. Read the reaction with babysit_check { description: "Inspect the response to input", id: "${meta.id}"${params.keys?.length ? ", screen: true" : ""} } — don't expect the echo of your own input.`);
    }
    if (params.keys?.length) {
      if (params.text || !params.keys.every((key) => key === "Esc" || key === "C-c")) {
        return text('For an agent, `keys` takes only ["Esc"] (interrupt its running turn), without `text`.', true);
      }
      const r = await this.interrupt(meta);
      return r.error ? text(`Interrupt failed: ${r.error}`, true) : text(`Interrupt sent to ${meta.id}: its running turn ends (the task is not finished; a message resumes it).`);
    }
    if (!params.text)
      return text("Provide `text` (steering or follow-up task).", true);
    const log = await this.agentLog(meta, signal);
    const resolvedMode = resolveSendMode(params.mode ?? "auto", log.busy, log.parked);
    if ("error" in resolvedMode) {
      return text(resolvedMode.error === "busy" ? `Agent ${meta.id} is working on a task; use mode "steer" or wait for the current task to settle before starting another task.` : `Agent ${meta.id} has not settled its current task (it waits for a background process); wait for completion before starting another task.`, true);
    }
    const mode = resolvedMode.mode;
    const sender = senderLine(await this.senderIdentity());
    const note = mode === "task" && !meta.reference ? timeNote(meta.deadlineAt, meta.timeoutMs, Date.now()) : null;
    const sent = await this.writeMessage(meta, `${sender}

${params.text}${note ? `

${note}` : ""}`);
    if ("error" in sent)
      return text(sent.error, true);
    const previousSettled = log.latestSettled();
    const ownTaskDone = !meta.owed || previousSettled !== undefined && previousSettled.end > (meta.promptOffset ?? 0);
    if (mode === "task" || meta.reference || ownTaskDone) {
      updateMeta(this.stateDir, meta.id, (current) => ({ ...current, task: String(params.text), promptOffset: sent.offset, owed: true }));
    }
    return text(meta.reference ? `Message ${mode === "steer" ? "sent as steering (the agent is busy)" : "sent"} to ${meta.id} — you are told when it settles; read its answer with babysit_wait if you need it.` : mode === "steer" ? `Steering sent to ${meta.id} (it joins the running task).` : `New task started on ${meta.id} — you are told when it settles; read its answer with babysit_wait if you need it.`);
  }
  async interrupt(meta) {
    const line = JSON.stringify({ type: "control_request", request_id: `interrupt-${Date.now()}`, request: { subtype: "interrupt" } });
    const r = await bs(["send", "-s", meta.babysitId, "--", line], { host: meta.host });
    return r.code === 0 ? {} : { error: (r.stderr || r.stdout).trim() };
  }
  async wait(params, signal) {
    const requested = params.ids?.length ? params.ids.map(String) : params.id ? [String(params.id)] : [];
    if (requested.length === 0)
      return text("Provide `id` or a non-empty `ids` array.", true);
    if (requested.length > MAX_MULTI_WAIT)
      return text(`Multi-wait supports at most ${MAX_MULTI_WAIT} sessions.`, true);
    if (new Set(requested).size !== requested.length)
      return text("Multi-wait session ids must be unique.", true);
    let limitMs = null;
    if (params.timeout !== undefined && String(params.timeout).trim().toLowerCase() !== "none") {
      limitMs = parseDurationMs(String(params.timeout));
      if (limitMs === null)
        return text('Invalid timeout: use a duration such as "5m", "0s", or "none".', true);
    }
    const metas = [];
    for (const id of requested) {
      const resolved = await this.resolve(id, params.host);
      if ("error" in resolved)
        return text(resolved.error, true);
      metas.push(resolved);
    }
    if (params.expect && metas.some((meta) => meta.kind !== "process"))
      return text("`expect` applies to processes only.", true);
    if (params.latest && metas.some((meta) => meta.kind !== "subagent"))
      return text("`latest` applies to agents only.", true);
    const waitOne = (meta, s) => meta.kind === "subagent" ? params.latest ? this.waitLatest(meta, limitMs, s) : this.waitTask(meta, limitMs, s) : this.waitProcess(meta, limitMs, s, params.expect);
    const cap = params.maxBytes ?? INLINE_MAX_BYTES;
    if (metas.length === 1) {
      const outcome = await waitOne(metas[0], signal);
      if (outcome.kind === "interrupted")
        return text(`The wait for ${metas[0].id} was cancelled; it keeps running.`);
      return text(outcome.text, !outcome.ok);
    }
    if ((params.mode ?? "all") === "all") {
      const outcomes = await Promise.all(metas.map((meta) => waitOne(meta, signal)));
      const body = outcomes.map((outcome) => `── ${outcome.id} [${outcome.kind}] ──
${outcome.text}`).join(`

`);
      return text(clip(body, cap), !outcomes.every((outcome) => outcome.ok));
    }
    const controller = new AbortController;
    const onAbort = () => controller.abort();
    signal?.addEventListener("abort", onAbort, { once: true });
    try {
      const waits = metas.map((meta) => waitOne(meta, controller.signal));
      const first = await Promise.race(waits);
      controller.abort();
      const outcomes = await Promise.all(waits);
      const also = outcomes.filter((outcome) => outcome.id !== first.id && (outcome.kind === "done" || outcome.kind === "exited"));
      const others = outcomes.filter((outcome) => outcome.id !== first.id && !also.includes(outcome)).map((outcome) => outcome.id);
      return text(clip(`First to finish: ${first.id} [${first.kind}]${also.length ? ` — also finished: ${also.map((o) => o.id).join(", ")}` : ""}${others.length ? ` — still waiting-able: ${others.join(", ")}` : ""}

${first.text}` + also.map((outcome) => `

── ${outcome.id} [${outcome.kind}] ──
${outcome.text}`).join(""), cap), ![first, ...also].every((outcome) => outcome.ok));
    } finally {
      signal?.removeEventListener("abort", onAbort);
    }
  }
  async kill(params, signal) {
    const id = String(params.id ?? "");
    if (id === SELF_ID || this.ownSessionId !== undefined && id === this.ownSessionId && (params.host === undefined || params.host === LOCAL_HOST)) {
      writeAtomic(path4.join(this.stateDir, "shutdown-request"), String(Date.now()));
      return text(`Ending ${this.ownSessionId ? `babysit session ${this.ownSessionId}` : "this Claude Code session"} once this reply is delivered.`);
    }
    const resolved = await this.resolve(id, params.host);
    if ("error" in resolved)
      return text(resolved.error, true);
    const meta = resolved;
    updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: true }));
    const r = await bs(["kill", "-s", meta.babysitId, "--json"], { host: meta.host, signal });
    let status;
    for (let i = 0;i < 20; i++) {
      status = (await this.status(meta)).session;
      if (status && effectiveState(status) !== "running")
        break;
      await sleepUnlessAborted(200);
    }
    if (!status || effectiveState(status) === "running") {
      updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: false }));
      return text(`Kill of ${meta.id} could not be confirmed: ${(r.stderr || r.stdout).trim() || "still running"}`, true);
    }
    if (meta.kind === "process")
      this.claimProcessEnd(meta);
    else {
      claimOnce(this.stateDir, `ended-${meta.id}`);
      const log = await this.agentLog(meta).catch(() => {
        return;
      });
      if (log)
        this.chargeUsage(meta, log);
      updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
    }
    const state = effectiveState(status);
    return text(state === "dead" ? `${meta.id} has no live babysit worker (dead); nothing left to kill. It will not send a completion notification.` : `Killed ${meta.id} (confirmed ${state}).`);
  }
  async poll() {
    const metas = allMeta(this.stateDir).filter((meta) => meta.kind === "process" ? !meta.notified && !meta.suppressed && !meta.waitingInline : meta.owed === true);
    if (metas.length === 0)
      return 0;
    const hosts = [...new Set(metas.map((meta) => meta.host ?? LOCAL_HOST))];
    const rows = new Map;
    const failed = new Set;
    await Promise.all(hosts.map(async (host) => {
      const listed = await listSessions(host);
      if (listed.error)
        failed.add(host);
      for (const session of listed.sessions)
        rows.set(`${host}
${session.id}`, session);
    }));
    let queued = 0;
    const ended = new Map;
    for (const meta of metas) {
      const host = meta.host ?? LOCAL_HOST;
      if (failed.has(host))
        continue;
      const session = rows.get(`${host}
${meta.babysitId}`) ?? { id: meta.babysitId, state: "dead", note: "not in the babysit registry" };
      const state = effectiveState(session);
      if (meta.kind === "process") {
        if (state !== "running")
          ended.set(meta.id, { meta, session });
        continue;
      }
      try {
        const log = await this.agentLog(meta);
        const task = log.settledAfter(meta.promptOffset ?? 0);
        if (task) {
          if (claimOnce(this.stateDir, `settle-${meta.id}-${task.end}`)) {
            const charged = this.chargeUsage(meta, log);
            const summary = task.interrupted ? "interrupted" : task.ok ? oneLine(task.text.trim() || "(no answer text)", 200) : `error (${task.subtype}): ${oneLine(task.text, 160)}`;
            queueNotification(this.stateDir, {
              kind: "subagent",
              createdAt: Date.now(),
              content: `An agent you started or messaged has settled:
- ${meta.id}${meta.description ? ` (${oneLine(meta.description, 80)})` : ""}: ${summary}${charged.cost > 0 ? `
  [usage charged: ${formatUsage(charged)}]` : ""}
Read its answer with babysit_wait { description, id: "${meta.id}" } if you need it.`
            });
            queued++;
          }
          updateMeta(this.stateDir, meta.id, (current) => current.promptOffset === meta.promptOffset ? { ...current, owed: false } : current);
        } else if (state !== "running") {
          if (claimOnce(this.stateDir, `ended-${meta.id}`)) {
            this.chargeUsage(meta, log);
            queueNotification(this.stateDir, {
              kind: "subagent",
              createdAt: Date.now(),
              content: `Agent ${meta.id}${meta.description ? ` (${oneLine(meta.description, 80)})` : ""} ended (${state}${session.exit_code != null ? `, exit ${session.exit_code}` : ""}) before answering. Inspect it with babysit_check { description, id: "${meta.id}" }.`
            });
            queued++;
          }
          updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
        }
      } catch {}
    }
    const pendingGroups = new Set(allMeta(this.stateDir).filter((meta) => meta.kind === "process" && meta.notificationGroup && !meta.notified && !ended.has(meta.id)).filter((meta) => {
      const row = rows.get(`${meta.host ?? LOCAL_HOST}
${meta.babysitId}`);
      return !row || effectiveState(row) === "running";
    }).map((meta) => meta.notificationGroup));
    const texts = [];
    for (const { meta, session } of ended.values()) {
      if (meta.notificationGroup && pendingGroups.has(meta.notificationGroup))
        continue;
      if (!this.claimProcessEnd(meta))
        continue;
      const output = await this.processOutput(meta, { lines: 15, maxBytes: 1500 });
      texts.push(this.processEndText(meta, session, output).text);
    }
    if (texts.length > 0) {
      queueNotification(this.stateDir, { kind: "process", createdAt: Date.now(), content: clip(texts.join(`

`), 12000) });
      queued++;
    }
    return queued;
  }
  async quitCleanup() {
    const targets = allMeta(this.stateDir).filter((meta) => meta.kind === "process" && !meta.reference && meta.timeoutMs === undefined);
    const killed = [];
    await Promise.all([...new Set(targets.map((meta) => meta.host ?? LOCAL_HOST))].map(async (host) => {
      const listed = await listSessions(host);
      const own = targets.filter((meta) => (meta.host ?? LOCAL_HOST) === host);
      const running = new Set(listed.sessions.filter((row) => effectiveState(row) === "running").map((row) => row.id));
      const ids = new Set(own.filter((meta) => running.has(meta.babysitId)).map((meta) => meta.babysitId));
      let grew = true;
      while (grew) {
        grew = false;
        for (const row of listed.sessions) {
          if (row.parent && ids.has(row.parent) && !ids.has(row.id) && running.has(row.id)) {
            ids.add(row.id);
            grew = true;
          }
        }
      }
      await Promise.all([...ids].map(async (id) => {
        const r = await bs(["kill", "-s", id, "--json"], { host, timeoutMs: 8000 });
        if (r.code === 0)
          killed.push(id);
      }));
      for (const meta of own)
        updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: true }));
    }));
    return killed;
  }
}
var AGENT_ENV_NAMES = Object.values(AGENT_ENV);

// src/mcp-server.ts
var PROTOCOL_VERSION = "2025-06-18";
var POLL_INTERVAL_MS = 1500;
var VERSION = "0.55.0";
function send(message) {
  process.stdout.write(`${JSON.stringify(message)}
`);
}
async function main() {
  removeStaleStates();
  const stateDir = stateDirFor(process.ppid);
  if (!stateDir)
    throw new Error(`cannot identify the Claude process (parent pid ${process.ppid})`);
  writeAtomic(path5.join(stateDir, "mcp.pid"), String(process.pid));
  const tools = new BabysitTools({ stateDir, ownSessionId: process.env.BABYSIT_SESSION_ID || undefined, cwd: process.cwd() });
  const calls = new Map;
  const handlers = {
    babysit_run: (p, s) => tools.run(p, s),
    babysit_check: (p, s) => tools.check(p, s),
    babysit_send: (p, s) => tools.send(p, s),
    babysit_wait: (p, s) => tools.wait(p, s),
    babysit_kill: (p, s) => tools.kill(p, s)
  };
  let polling = false;
  const timer = setInterval(() => {
    if (polling)
      return;
    polling = true;
    tools.poll().catch(() => 0).finally(() => {
      polling = false;
    });
  }, POLL_INTERVAL_MS);
  const rl = readline.createInterface({ input: process.stdin });
  rl.on("line", (line) => {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      send({ jsonrpc: "2.0", id: null, error: { code: -32700, message: "Parse error" } });
      return;
    }
    const { id, method, params } = message;
    switch (method) {
      case "initialize":
        send({
          jsonrpc: "2.0",
          id,
          result: {
            protocolVersion: typeof params?.protocolVersion === "string" ? params.protocolVersion : PROTOCOL_VERSION,
            capabilities: { tools: {} },
            serverInfo: { name: "babysit", version: VERSION },
            instructions: 'babysit supervises shell commands and Claude agent sessions. Use babysit_run for long or background commands and for agents (profile: "subagent"); after a background start, end your turn: a notification wakes you.'
          }
        });
        return;
      case "ping":
        send({ jsonrpc: "2.0", id, result: {} });
        return;
      case "tools/list":
        send({ jsonrpc: "2.0", id, result: { tools: TOOLS } });
        return;
      case "tools/call": {
        const handler = handlers[String(params?.name)];
        if (!handler) {
          send({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text: `Unknown tool ${params?.name}` }], isError: true } });
          return;
        }
        const controller = new AbortController;
        if (id !== undefined)
          calls.set(id, controller);
        handler(params?.arguments ?? {}, controller.signal).then((result) => send({ jsonrpc: "2.0", id, result: { content: result.content, isError: result.isError === true } })).catch((error) => send({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text: error instanceof Error ? error.message : String(error) }], isError: true } })).finally(() => {
          if (id !== undefined)
            calls.delete(id);
        });
        return;
      }
      case "notifications/cancelled":
        calls.get(params?.requestId)?.abort();
        return;
      default:
        if (id !== undefined && method !== undefined && !method.startsWith("notifications/")) {
          send({ jsonrpc: "2.0", id, error: { code: -32601, message: `Method not found: ${method}` } });
        }
    }
  });
  rl.on("close", () => {
    clearInterval(timer);
    process.exit(0);
  });
}
main().catch((error) => {
  process.stderr.write(`babysit MCP server: ${error instanceof Error ? error.stack : String(error)}
`);
  process.exit(1);
});
