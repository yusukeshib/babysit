/** The tools' names, descriptions and input schemas (pi-babysit's parameters). */

const description = { type: "string", description: "Required short human-readable purpose for this operation. Explain what it does and why; shown to the user." };
const host = { type: "string", description: "Host of the session: `local` or a tailnet host `ts://<name>`. With `host` (or an id this session does not track), `id` is a babysit id in that host's registry, so any session there can be addressed." };

export const TOOLS = [
	{
		name: "babysit_run",
		description:
			"Run a supervised shell command, or start a Claude Code agent session with `profile: \"subagent\"`: an independent agent (`claude -p` in stream-json mode under babysit) that records this session as its parent (`noParent: true` starts it top-level in babysit-app), bounded by its own timeout, idle reap and budget, never by this session's lifetime. `host` runs either on any tailnet host. " +
			"Use `foreground` for results needed now; otherwise a background start returns at once and you are woken by a notification when it ends: END YOUR TURN after a background start, do not poll or sleep. Full logs stay on disk. `returnPattern`/`returnLines` bound foreground output. Sessions support check, wait, send, and kill. " +
			"Guidelines: use it instead of Bash for anything that lasts more than a few seconds and give meaningful sessions a stable name. Before work that takes more than a few minutes or needs a GPU, run babysit_check { scope: \"hosts\" } and pick a host that fits. Commands default to a 60s timeout (agents: 15m plus a 120s idle reap); `timeout: \"none\"` only for background processes and long-lived agents. Never issue sibling foreground runs in parallel; for parallel checks start background runs and collect them with one multi-session babysit_wait. Use retryOnWorkerDeath never: it is accepted for compatibility only. " +
			"A command must never start an interactive (TUI) claude or pi, nor `babysit run ... claude|pi`: use `claude -p` for one-shot answers and this profile for agents.",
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
				retryOnWorkerDeath: { type: "boolean", description: "Accepted for compatibility; ignored." },
			},
			required: ["description"],
		},
	},
	{
		name: "babysit_check",
		description:
			"Inspect babysit session(s). Without an id: lists this session's running sessions by default (`state: \"all\"` for history) and the usage of agents charged to this session. With an id: a process shows state + recent output, searches its log with `pattern`, or captures the rendered screen with `screen: true`; an agent shows its progress on your task and the latest answer of its most recent settled task, whoever asked, labeled with that task's sender line and settle time. " +
			"`scope: \"agents\"` lists running agent sessions on every tailnet host (Claude agents can be addressed; pi agents are listed for information); `scope: \"hosts\"` lists this machine and every babysit host with its label, description and current usage. With `host` (or an id not tracked here), `id` is a babysit id on that host. Do NOT poll this while merely waiting for a process to end — the exit notification is automatic.",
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
				screen: { type: "boolean", description: "Process: capture the rendered terminal screen instead of the log stream." },
			},
			required: ["description"],
		},
	},
	{
		name: "babysit_send",
		description:
			"Send input to a babysit session. Process: `text` types a line into its stdin, `keys` presses named keys (Enter, Tab, Esc, Up/Down/Left/Right, C-c, F1…). Agent: `text` (it starts with a sender line naming you) is STEERING while it works, or a NEW TASK after the current task settles (mode: auto/steer/task) — this is how you resume a finished agent with full context. Any Claude agent session can be messaged, on any host (`host` + its babysit id); read its answer with babysit_wait if you need it.",
		inputSchema: {
			type: "object",
			properties: {
				description,
				id: { type: "string", description: "Session id." },
				host,
				text: { type: "string", description: "Text to send (a line for processes; a message for agents)." },
				keys: { type: "array", items: { type: "string" }, description: "Process: named keys pressed in order. Agent: [\"Esc\"] interrupts its running turn (abort)." },
				mode: { type: "string", enum: ["auto", "steer", "task"], description: "Agent only. auto (default): steer unless the current task is settled. task requires an idle, settled agent; steer always joins the running turn." },
				noNewline: { type: "boolean", description: "Process only: don't press Enter after `text`." },
			},
			required: ["description", "id"],
		},
	},
	{
		name: "babysit_wait",
		description:
			"Block until babysit session(s) finish, then return the result. A process finishes when it EXITS (or, with `expect`, as soon as a regex appears in its output). An agent finishes when its current TASK completes; the answer is its reply to your task or message. Pass `id`, or `ids` + `mode`: 'all' (default) or 'any' (first finisher). With `latest: true`, an agent that owes you no answer returns its latest answer, whoever asked, labeled with that task's sender line and settle time. Prefer ending your turn over babysit_wait when a result is not needed this turn — the notification will wake you. Esc cancels a wait; the sessions keep running.",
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
				maxBytes: { type: "integer", minimum: 1000, maximum: 24000, description: "Multi-session result cap in bytes (default 8000)." },
			},
			required: ["description"],
		},
	},
	{
		name: "babysit_kill",
		description:
			"Terminate a babysit session (process or agent), or with id \"self\" end this Claude Code session once the current reply is delivered (call it when the user asks to end, stop, quit or kill this session). With `host` (or an id not tracked here), `id` is a babysit id on that host: an explicit kill is the only way a session this session did not start is ever terminated.",
		inputSchema: {
			type: "object",
			properties: {
				description,
				id: { type: "string", description: 'Session id, or "self" for this session itself.' },
				host,
			},
			required: ["description", "id"],
		},
	},
] as const;
