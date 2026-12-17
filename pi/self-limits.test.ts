import { expect, test } from "bun:test";
import { parseEvents } from "./index.ts";
import {
	BUDGET_EXIT_CODE,
	BUDGET_STATUS_KEY,
	installSelfLimits,
	LIMIT_MESSAGE_TYPE,
	readSelfLimits,
	SUBAGENT_BUDGET_GRACE_MS,
	type SelfLimits,
	type SelfLimitsDeps,
	selfLimitsEnv,
	testBudgetGraceMs,
	TIME_NOTE_PREFIX,
} from "./self-limits.ts";

/** A subagent pi with a manual clock: events, self-steering, status and exit. */
function harness(limits: SelfLimits, startedAt = 0, extra: SelfLimitsDeps = {}) {
	let clock = startedAt;
	const hooks = new Map<string, Array<(event: unknown, ctx: unknown) => void>>();
	const timers: Array<{ at: number; fn: () => void; cancelled: boolean }> = [];
	const steered: Array<{ text: string; limit: string; deliverAs?: string }> = [];
	const statuses: Array<[string, string | undefined]> = [];
	const exits: number[] = [];
	const notified: string[] = [];
	const ctx = { ui: { setStatus: (key: string, text: string | undefined) => statuses.push([key, text]) } };
	const pi = {
		on: (name: string, handler: (event: unknown, ctx: unknown) => void) => {
			hooks.set(name, [...(hooks.get(name) ?? []), handler]);
		},
		sendMessage: (message: { customType: string; content: string; details?: { limit?: string } }, options?: { deliverAs?: string }) => {
			expect(message.customType).toBe(LIMIT_MESSAGE_TYPE);
			steered.push({ text: message.content, limit: String(message.details?.limit), deliverAs: options?.deliverAs });
		},
	};
	const installed = installSelfLimits(pi as never, limits, {
		now: () => clock,
		startedAt,
		setTimer: (fn, ms) => {
			const timer = { at: clock + ms, fn, cancelled: false };
			timers.push(timer);
			return timer;
		},
		clearTimer: (timer) => {
			(timer as { cancelled: boolean }).cancelled = true;
		},
		exit: (code) => exits.push(code),
		onSteer: (customType) => notified.push(customType),
		exitFlushMs: 10,
		...extra,
	});
	const emit = (name: string, event: Record<string, unknown> = {}): unknown[] =>
		(hooks.get(name) ?? []).map((handler) => handler({ type: name, ...event }, ctx));
	const advance = (ms: number) => {
		const until = clock + ms;
		for (;;) {
			const due = timers.filter((timer) => !timer.cancelled && timer.at <= until).sort((a, b) => a.at - b.at)[0];
			if (!due) break;
			due.cancelled = true;
			clock = due.at;
			due.fn();
		}
		clock = until;
	};
	return {
		installed,
		steered,
		statuses,
		exits,
		notified,
		emit,
		advance,
		prompt: (prompt = "Work") => emit("before_agent_start", { messageType: "user", prompt }),
		assistant: (cost: number, totalTokens = 0) =>
			emit("message_end", { message: { role: "assistant", content: [], usage: { totalTokens, cost: { total: cost } } } }),
		settle: (messages: unknown[] = []) => {
			emit("agent_end", { messages });
			emit("agent_settled");
		},
	};
}

test("the test-only grace override replaces the hard budget grace", () => {
	expect(testBudgetGraceMs({ PI_BABYSIT_TEST_BUDGET_GRACE_MS: "2000" })).toBe(2_000);
	expect(testBudgetGraceMs({ PI_BABYSIT_TEST_BUDGET_GRACE_MS: "soon" })).toBeUndefined();
	expect(testBudgetGraceMs({ PI_BABYSIT_TEST_BUDGET_GRACE_MS: "-1" })).toBeUndefined();
	expect(testBudgetGraceMs({})).toBeUndefined();

	const h = harness({ budget: { maxTurns: 1 } }, 0, { budgetGraceMs: 2_000 });
	h.prompt();
	h.emit("turn_start");
	expect(h.steered.map((steer) => steer.limit)).toEqual(["budget-hard"]);
	h.advance(1_999);
	expect(h.exits).toEqual([]);
	h.advance(11);
	expect(h.exits).toEqual([BUDGET_EXIT_CODE]);
});

test("limits travel through the environment and back", () => {
	const env = selfLimitsEnv({ timeoutMs: 900_000, budget: { maxCost: 0.25, maxTurns: 4, maxToolCalls: 10, maxUsageTokens: 50_000 } });
	expect(env).toEqual({
		PI_BABYSIT_TIMEOUT: "900000ms",
		PI_BABYSIT_MAX_COST: "0.25",
		PI_BABYSIT_MAX_TURNS: "4",
		PI_BABYSIT_MAX_TOOL_CALLS: "10",
		PI_BABYSIT_MAX_USAGE_TOKENS: "50000",
	});
	expect(readSelfLimits(env)).toEqual({ timeoutMs: 900_000, budget: { maxCost: 0.25, maxTurns: 4, maxToolCalls: 10, maxUsageTokens: 50_000 } });
	expect(selfLimitsEnv({})).toEqual({});
	expect(readSelfLimits({})).toEqual({});
	expect(readSelfLimits({ PI_BABYSIT_TIMEOUT: "none", PI_BABYSIT_MAX_TURNS: "x", PI_BABYSIT_MAX_COST: "-1" })).toEqual({});
	// Nothing to enforce: no handlers.
	expect(harness({}).installed).toBe(false);
});

test("a task steers itself at 80% and at its hard limit, then exits after the grace", () => {
	const h = harness({ budget: { maxTurns: 5 } });
	h.prompt();
	for (let i = 0; i < 3; i++) h.emit("turn_start");
	expect(h.steered).toEqual([]);
	h.emit("turn_start");
	expect(h.steered).toEqual([
		{ text: "Budget is approaching its limit (4 turns reached 80% of maxTurns 5). Wrap up now and preserve your best findings.", limit: "budget-soft", deliverAs: "steer" },
	]);
	h.emit("turn_start");
	expect(h.steered.at(-1)).toEqual({
		text: "Hard budget reached (5 turns reached maxTurns 5). Stop calling tools and return your best answer now.",
		limit: "budget-hard",
		deliverAs: "steer",
	});
	// Each steering is announced to the steering tracker first.
	expect(h.notified).toEqual([LIMIT_MESSAGE_TYPE, LIMIT_MESSAGE_TYPE]);
	// Steered once per level, however far the task overshoots.
	h.emit("turn_start");
	expect(h.steered).toHaveLength(2);

	h.advance(SUBAGENT_BUDGET_GRACE_MS - 1);
	expect(h.exits).toEqual([]);
	h.advance(1);
	expect(h.statuses).toEqual([[BUDGET_STATUS_KEY, "Subagent budget exceeded: 5 turns reached maxTurns 5"]]);
	expect(h.exits).toEqual([]);
	h.advance(10);
	expect(h.exits).toEqual([BUDGET_EXIT_CODE]);
});

test("cost, tool calls and usage tokens count the current task only", () => {
	const h = harness({ budget: { maxCost: 1, maxToolCalls: 10, maxUsageTokens: 1_000 } });
	// Events outside a task are not counted.
	h.assistant(5, 5_000);
	h.prompt();
	h.assistant(0.5, 100);
	h.emit("message_end", { message: { role: "user", usage: { totalTokens: 900, cost: { total: 1 } } } });
	expect(h.steered).toEqual([]);
	h.assistant(0.3, 100);
	expect(h.steered.map((s) => s.text)).toEqual([
		"Budget is approaching its limit (cost $0.8000 reached 80% of maxCost $1.0000). Wrap up now and preserve your best findings.",
	]);
	h.settle();
	// A new task starts with fresh counters and a fresh soft warning.
	h.prompt();
	for (let i = 0; i < 7; i++) h.emit("tool_execution_start", { toolName: "read" });
	expect(h.steered).toHaveLength(1);
	h.emit("tool_execution_start", { toolName: "read" });
	expect(h.steered.at(-1)?.text).toContain("8 tool calls reached 80% of maxToolCalls 10");
	h.assistant(0, 1_000);
	expect(h.steered.at(-1)?.text).toContain("Hard budget reached (1000 usage tokens reached maxUsageTokens 1000)");
});

test("a task that finishes within the grace is not stopped, and the next task starts fresh", () => {
	const h = harness({ budget: { maxTurns: 1 } });
	h.prompt();
	h.emit("turn_start");
	expect(h.steered.at(-1)?.limit).toBe("budget-hard");
	h.advance(1_000);
	h.settle();
	h.advance(SUBAGENT_BUDGET_GRACE_MS);
	expect(h.exits).toEqual([]);
	h.prompt();
	h.emit("turn_start");
	expect(h.steered.filter((s) => s.limit === "budget-hard")).toHaveLength(2);
});

test("a parked task stays under its budget until it really settles", () => {
	const h = harness({ budget: { maxTurns: 1 } });
	h.prompt();
	h.emit("turn_start");
	// Parked on a background process: babysit_run started it with notify-on-exit.
	h.settle([
		{
			role: "toolResult",
			toolName: "babysit_run",
			content: [{ type: "text", text: "Process started (id: build). [notify-on-exit]\nLog: x" }],
			details: { id: "build", kind: "process", status: "started" },
		},
	]);
	// The process-exit notification resumes the same task.
	h.emit("before_agent_start", { messageType: "custom" });
	h.emit("turn_start");
	h.advance(SUBAGENT_BUDGET_GRACE_MS + 10);
	expect(h.exits).toEqual([BUDGET_EXIT_CODE]);
});

test("an aborted run interrupts the task: the next run, whoever started it, continues it with the same counters", () => {
	const h = harness({ budget: { maxTurns: 5 } });
	h.prompt();
	h.emit("turn_start");
	h.emit("turn_start");
	// An Esc (or a compaction) aborts the run.
	h.emit("agent_end", { messages: [] });
	h.emit("agent_settled", { aborted: true });
	// The re-sent prompt (or the compaction's continuation) continues the task.
	h.prompt();
	for (let i = 0; i < 3; i++) h.emit("turn_start");
	expect(h.steered.map((s) => s.limit)).toEqual(["budget-soft", "budget-hard"]);
	h.advance(SUBAGENT_BUDGET_GRACE_MS + 10);
	expect(h.exits).toEqual([BUDGET_EXIT_CODE]);

	// The first settle that is not aborted ends the task; the next prompt starts fresh.
	const g = harness({ budget: { maxTurns: 3 } });
	g.prompt();
	g.emit("turn_start");
	g.emit("turn_start");
	g.emit("agent_end", { messages: [] });
	g.emit("agent_settled", { aborted: true });
	g.prompt();
	g.settle();
	g.prompt();
	g.emit("turn_start");
	g.emit("turn_start");
	expect(g.steered).toEqual([]);
});

test("a running task is warned once at 80% of the timeout; a task starting later is not", () => {
	const timeoutMs = 10 * 60_000;
	const h = harness({ timeoutMs }, 1_000_000);
	h.prompt();
	h.advance(timeoutMs * 0.8 - 1);
	expect(h.steered).toEqual([]);
	h.advance(1);
	expect(h.steered).toHaveLength(1);
	expect(h.steered[0]?.limit).toBe("time");
	expect(h.steered[0]?.text).toContain("Time check: about 2m00s remain before this worker is stopped at 1970-01-01T00:26:40Z.");
	h.settle();
	h.prompt();
	h.advance(60_000);
	expect(h.steered).toHaveLength(1);

	// Idle at the warning time: nothing to warn, and a later task's prompt
	// already states the remaining time.
	const idle = harness({ timeoutMs });
	idle.advance(timeoutMs * 0.9);
	expect(idle.prompt(`Next task\n\n${TIME_NOTE_PREFIX}1970-01-01T00:10:00Z (its 10m00s timeout); about 1m00s remain now.`)).toEqual([undefined]);
	idle.advance(timeoutMs);
	expect(idle.steered).toEqual([]);
});

test("a late task whose prompt lacks the time note is told the remaining time at its start", () => {
	// A message from someone other than the launcher (another pi, a human in
	// babysit-app) carries no time note.
	const timeoutMs = 10 * 60_000;
	const h = harness({ timeoutMs });
	h.advance(timeoutMs * 0.9);
	const [started] = h.prompt("Message from agent \"lead\" (host local, session lead):\n\nOne more thing");
	expect(started).toEqual({
		message: {
			customType: LIMIT_MESSAGE_TYPE,
			content: "Time check: about 1m00s remain before this worker is stopped at 1970-01-01T00:10:00Z. Finish now, or give your final answer and state what remains unfinished.",
			display: false,
			details: { limit: "time" },
		},
	});
	// Once per task: the timer does not warn it again.
	h.advance(30_000);
	expect(h.steered).toEqual([]);
	// A task before the window gets nothing at its start.
	const early = harness({ timeoutMs });
	expect(early.prompt("Work")).toEqual([undefined]);
	// A run resumed by a process-exit notification is not a new task.
	h.settle();
	expect(h.emit("before_agent_start", { messageType: "custom" })).toEqual([undefined]);
});

test("the budget exit runs the quit cleanup first, and exits after its bound if it hangs", async () => {
	const order: string[] = [];
	const h = harness({ budget: { maxTurns: 1 } }, 0, {
		beforeExit: async () => {
			order.push("cleanup");
		},
		exit: (code) => order.push(`exit ${code}`),
	});
	h.prompt();
	h.emit("turn_start");
	h.advance(SUBAGENT_BUDGET_GRACE_MS + 10);
	await new Promise((resolve) => setTimeout(resolve, 0));
	expect(order).toEqual(["cleanup", `exit ${BUDGET_EXIT_CODE}`]);

	const hung: number[] = [];
	const stuck = harness({ budget: { maxTurns: 1 } }, 0, {
		beforeExit: () => new Promise<void>(() => {}),
		beforeExitBoundMs: 20,
		exit: (code) => hung.push(code),
	});
	stuck.prompt();
	stuck.emit("turn_start");
	stuck.advance(SUBAGENT_BUDGET_GRACE_MS + 10);
	expect(hung).toEqual([]);
	await new Promise((resolve) => setTimeout(resolve, 60));
	expect(hung).toEqual([BUDGET_EXIT_CODE]);
});

test("a hard budget steer supersedes the time warning", () => {
	const timeoutMs = 60_000;
	const h = harness({ timeoutMs, budget: { maxTurns: 1 } });
	h.prompt();
	h.emit("turn_start");
	h.advance(timeoutMs * 0.8);
	expect(h.steered.map((s) => s.limit)).toEqual(["budget-hard"]);
});

test("a reload stops the replaced instance's timers", () => {
	const h = harness({ timeoutMs: 60_000, budget: { maxTurns: 1 } });
	h.prompt();
	h.emit("turn_start");
	h.emit("session_shutdown", { reason: "reload" });
	h.advance(SUBAGENT_BUDGET_GRACE_MS + 60_000);
	expect(h.exits).toEqual([]);
	expect(h.steered.map((s) => s.limit)).toEqual(["budget-hard"]);
});

test("the parent shows why a worker stopped itself at its budget", () => {
	const log = [
		{ type: "agent_start" },
		{ type: "turn_start" },
		{ type: "extension_ui_request", id: "1", method: "setStatus", statusKey: "other", statusText: "ignored" },
		{ type: "extension_ui_request", id: "2", method: "setStatus", statusKey: BUDGET_STATUS_KEY, statusText: "Subagent budget exceeded: 1 turns reached maxTurns 1" },
	]
		.map((event) => JSON.stringify(event))
		.join("\n");
	expect(parseEvents(log).errorMsg).toBe("Subagent budget exceeded: 1 turns reached maxTurns 1");
});
