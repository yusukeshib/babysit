/**
 * self-limits.ts — runs INSIDE each agent (`pi --mode rpc` started by
 * pi-babysit), installed by that pi's own pi-babysit next to self-reap.ts.
 *
 * The agent enforces its own task budget and time warning, so the limits keep
 * working when the pi that started it is gone. The launcher hands the limits
 * over in the environment (LIMIT_ENV); nothing else watches them.
 *
 * Budget (`maxCost`, `maxTurns`, `maxToolCalls`, `maxUsageTokens`), per task:
 *   - A task starts with a prompt (a run started by a user message). Its
 *     counters are reset then; steering, follow-ups, retries and process-exit
 *     notifications belong to the running task. The task ends at its first
 *     `agent_settled` that neither parks on a background process nor ends an
 *     aborted run. An aborted run (an Esc, a compaction, another client's
 *     `abort`) interrupts the task: whatever run starts next, whoever started
 *     it, continues the same task with the same counters.
 *   - Turns count `turn_start`, tool calls `tool_execution_start`, cost and
 *     usage tokens each assistant `message_end` with usage: the same events the
 *     starter counts in an agent's log, so check/wait show the same numbers.
 *   - At 80 % of a limit the agent steers itself once to wrap up. Reaching a
 *     limit steers it to stop calling tools and answer, and starts the hard
 *     grace (SUBAGENT_BUDGET_GRACE_MS) at once, even if a wedged run never
 *     delivers the steering. If the task is still running when the grace ends,
 *     the agent reports the reason in its event stream (a `setStatus` UI
 *     request with key BUDGET_STATUS_KEY, which the starter shows as the task's
 *     error), runs the quit cleanup (`beforeExit`, bounded) and exits.
 *
 * Time warning: babysit stops the worker at its absolute `--timeout`, measured
 * from launch. The deadline is this process's start plus the timeout, on this
 * host's clock. When 80 % of the timeout has elapsed, a running task is
 * steered once to finish. A task that starts inside that window is warned at
 * its start instead (a message added to its run), unless its prompt already
 * states the remaining time (the launcher's time note, TIME_NOTE_PREFIX).
 *
 * Self-steering is a custom message delivered as steering (LIMIT_MESSAGE_TYPE):
 * while a run streams, Pi delivers it before the next model call; while the
 * agent idles parked on a process, it is appended for the run that resumes.
 */
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { type BeforeExit, exitAfterCleanup, fmtDuration, isParked, parseDurationMs, refuseWorkWhileExiting } from "./self-reap";

export interface SubagentBudget {
	maxCost?: number;
	maxTurns?: number;
	maxToolCalls?: number;
	maxUsageTokens?: number;
}

/** The counters a budget limits, for the current task. */
export interface BudgetUsage {
	cost: number;
	turns: number;
	toolCallCount: number;
	usageTokens: number;
}

/** Fraction of a budget limit at which the agent steers itself to wrap up. */
export const SUBAGENT_BUDGET_SOFT_RATIO = 0.8;
/** Time between reaching a hard budget limit and exiting a task still running. */
export const SUBAGENT_BUDGET_GRACE_MS = 90_000;
/**
 * Internal, for tests only (the end-to-end tests): replaces
 * SUBAGENT_BUDGET_GRACE_MS, in milliseconds. Not a user setting; not documented
 * for users.
 */
export const TEST_BUDGET_GRACE_ENV = "PI_BABYSIT_TEST_BUDGET_GRACE_MS";
/** Fraction of the absolute timeout after which a running task is steered to finish. */
export const SUBAGENT_TIME_WARNING_RATIO = 0.8;

/** Environment variables that hand an agent its limits at launch. */
export const LIMIT_ENV = {
	/** Absolute timeout in babysit's duration grammar; absent when unbounded. */
	timeout: "PI_BABYSIT_TIMEOUT",
	maxCost: "PI_BABYSIT_MAX_COST",
	maxTurns: "PI_BABYSIT_MAX_TURNS",
	maxToolCalls: "PI_BABYSIT_MAX_TOOL_CALLS",
	maxUsageTokens: "PI_BABYSIT_MAX_USAGE_TOKENS",
} as const;

/** `customType` of the steering messages an agent sends itself. */
export const LIMIT_MESSAGE_TYPE = "pi-babysit-limit";
/** `setStatus` key whose text is the reason an agent exited at its budget. */
export const BUDGET_STATUS_KEY = "pi-babysit-budget";
/** Exit code of an agent that stopped itself at its budget. */
export const BUDGET_EXIT_CODE = 1;
// Pi writes RPC output asynchronously; give the budget report time to reach
// the log before the process exits.
const EXIT_FLUSH_MS = 500;
// setTimeout fires at once for delays above this (about 24.8 days).
const MAX_TIMER_MS = 2 ** 31 - 1;

export function subagentBudgetViolation(usage: BudgetUsage, budget?: SubagentBudget): string | null {
	if (!budget) return null;
	if (budget.maxCost != null && usage.cost >= budget.maxCost) {
		return `cost $${usage.cost.toFixed(4)} reached maxCost $${budget.maxCost.toFixed(4)}`;
	}
	if (budget.maxTurns != null && usage.turns >= budget.maxTurns) {
		return `${usage.turns} turns reached maxTurns ${budget.maxTurns}`;
	}
	if (budget.maxToolCalls != null && usage.toolCallCount >= budget.maxToolCalls) {
		return `${usage.toolCallCount} tool calls reached maxToolCalls ${budget.maxToolCalls}`;
	}
	if (budget.maxUsageTokens != null && usage.usageTokens >= budget.maxUsageTokens) {
		return `${usage.usageTokens} usage tokens reached maxUsageTokens ${budget.maxUsageTokens}`;
	}
	return null;
}

export function subagentBudgetSoftViolation(
	usage: BudgetUsage,
	budget?: SubagentBudget,
	ratio = SUBAGENT_BUDGET_SOFT_RATIO,
): string | null {
	if (!budget || ratio <= 0 || ratio >= 1) return null;
	const percent = Math.round(ratio * 100);
	if (budget.maxCost != null && usage.cost >= budget.maxCost * ratio) {
		return `cost $${usage.cost.toFixed(4)} reached ${percent}% of maxCost $${budget.maxCost.toFixed(4)}`;
	}
	if (budget.maxTurns != null && usage.turns >= Math.max(1, Math.ceil(budget.maxTurns * ratio))) {
		return `${usage.turns} turns reached ${percent}% of maxTurns ${budget.maxTurns}`;
	}
	if (budget.maxToolCalls != null && usage.toolCallCount >= Math.max(1, Math.ceil(budget.maxToolCalls * ratio))) {
		return `${usage.toolCallCount} tool calls reached ${percent}% of maxToolCalls ${budget.maxToolCalls}`;
	}
	if (budget.maxUsageTokens != null && usage.usageTokens >= Math.max(1, Math.ceil(budget.maxUsageTokens * ratio))) {
		return `${usage.usageTokens} usage tokens reached ${percent}% of maxUsageTokens ${budget.maxUsageTokens}`;
	}
	return null;
}

export function isoSeconds(ms: number): string {
	return new Date(ms).toISOString().replace(/\.\d{3}Z$/, "Z");
}

export function subagentTimeWarningDue(
	deadlineAt: number | undefined,
	timeoutMs: number | undefined,
	now: number,
	ratio = SUBAGENT_TIME_WARNING_RATIO,
): boolean {
	if (deadlineAt === undefined || timeoutMs === undefined || timeoutMs <= 0) return false;
	return now >= deadlineAt - timeoutMs * (1 - ratio) && now < deadlineAt;
}

/**
 * How the time note in a task's prompt starts (index.ts subagentTimeNote): a
 * task whose prompt has it already knows the remaining time.
 */
export const TIME_NOTE_PREFIX = "Time limit: this worker is stopped at ";

export function subagentTimeWarning(deadlineAt: number, now: number): string {
	return (
		`Time check: about ${fmtDuration(deadlineAt - now)} remain before this worker is stopped at ${isoSeconds(deadlineAt)}. ` +
		"Finish now, or give your final answer and state what remains unfinished."
	);
}

export interface SelfLimits {
	budget?: SubagentBudget;
	/** Absolute timeout; undefined when unbounded. */
	timeoutMs?: number;
}

/** The environment that hands `limits` to an agent (unset limits are omitted). */
export function selfLimitsEnv(limits: SelfLimits): Record<string, string | undefined> {
	const env: Record<string, string | undefined> = {};
	if (limits.timeoutMs !== undefined && limits.timeoutMs > 0) env[LIMIT_ENV.timeout] = `${limits.timeoutMs}ms`;
	for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"] as const) {
		const value = limits.budget?.[key];
		if (value !== undefined) env[LIMIT_ENV[key]] = String(value);
	}
	return env;
}

/** The limits in `env`; values that are not positive numbers are ignored. */
export function readSelfLimits(env: NodeJS.ProcessEnv): SelfLimits {
	const limits: SelfLimits = {};
	const timeoutMs = parseDurationMs(env[LIMIT_ENV.timeout]);
	if (timeoutMs) limits.timeoutMs = timeoutMs;
	const budget: SubagentBudget = {};
	for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"] as const) {
		const raw = env[LIMIT_ENV[key]]?.trim();
		const value = raw ? Number(raw) : NaN;
		if (Number.isFinite(value) && value > 0) budget[key] = value;
	}
	if (Object.keys(budget).length > 0) limits.budget = budget;
	return limits;
}

export interface SelfLimitsDeps {
	now?: () => number;
	/** Epoch ms when babysit launched this worker; defaults to this process's start. */
	startedAt?: number;
	setTimer?: (fn: () => void, ms: number) => unknown;
	clearTimer?: (timer: unknown) => void;
	exit?: (code: number) => void;
	/**
	 * Cleanup before the budget exit (the quit cleanup, which process.exit would
	 * skip), bounded by `beforeExitBoundMs` (default BEFORE_EXIT_BOUND_MS).
	 */
	beforeExit?: BeforeExit;
	beforeExitBoundMs?: number;
	/** Called just before a self-steering message is queued (its `customType`). */
	onSteer?: (customType: string) => void;
	exitFlushMs?: number;
	/** Replaces SUBAGENT_BUDGET_GRACE_MS (tests). */
	budgetGraceMs?: number;
}

type LimitKind = "budget-soft" | "budget-hard" | "time";
type UiContext = { ui?: { setStatus?: (key: string, text: string | undefined) => void } };

/**
 * Install budget and time-warning enforcement for `limits` on `pi`. Returns
 * false when there is nothing to enforce (no handlers are registered then).
 */
export function installSelfLimits(
	pi: Pick<ExtensionAPI, "on" | "sendMessage">,
	limits: SelfLimits,
	deps: SelfLimitsDeps = {},
): boolean {
	const { budget, timeoutMs } = limits;
	if (!budget && timeoutMs === undefined) return false;
	const now = deps.now ?? Date.now;
	const setTimer = deps.setTimer ?? ((fn: () => void, ms: number) => {
		const timer = setTimeout(fn, ms);
		timer.unref?.();
		return timer;
	});
	const clearTimer = deps.clearTimer ?? ((timer: unknown) => clearTimeout(timer as ReturnType<typeof setTimeout>));
	const exit = deps.exit ?? ((code: number) => process.exit(code));
	const exitFlushMs = deps.exitFlushMs ?? EXIT_FLUSH_MS;
	const budgetGraceMs = deps.budgetGraceMs ?? SUBAGENT_BUDGET_GRACE_MS;
	const startedAt = deps.startedAt ?? Date.now() - process.uptime() * 1000;
	const deadlineAt = timeoutMs === undefined ? undefined : startedAt + timeoutMs;

	let usage: BudgetUsage = { cost: 0, turns: 0, toolCallCount: 0, usageTokens: 0 };
	let taskActive = false;
	/** The active task's latest run was aborted; the next run continues it. */
	let interrupted = false;
	let lastEndWasParked = false;
	let softWarned = false;
	let hardReason: string | undefined;
	let timeWarned = false;
	let exiting = false;
	let ui: UiContext["ui"];
	const timers = new Set<unknown>();
	let hardTimer: { cancel(): void } | undefined;

	/** Run `fn` at epoch ms `at`, in steps setTimeout can represent. */
	function scheduleAt(at: number, fn: () => void): { cancel(): void } {
		let current: unknown;
		const arm = () => {
			const delay = Math.max(0, at - now());
			current = setTimer(() => {
				timers.delete(current);
				if (delay > MAX_TIMER_MS) arm();
				else fn();
			}, Math.min(delay, MAX_TIMER_MS));
			timers.add(current);
		};
		arm();
		return {
			cancel() {
				timers.delete(current);
				clearTimer(current);
			},
		};
	}

	function steer(kind: LimitKind, text: string, reason?: string): void {
		deps.onSteer?.(LIMIT_MESSAGE_TYPE);
		try {
			pi.sendMessage(
				{ customType: LIMIT_MESSAGE_TYPE, content: text, display: false, details: { limit: kind, ...(reason ? { reason } : {}) } },
				{ deliverAs: "steer" },
			);
		} catch {
			// Best effort: the hard grace still ends the task.
		}
	}

	function stopTask(): void {
		taskActive = false;
		interrupted = false;
		hardTimer?.cancel();
		hardTimer = undefined;
	}

	function checkBudget(): void {
		if (!budget || !taskActive || exiting || hardReason !== undefined) return;
		const hard = subagentBudgetViolation(usage, budget);
		if (hard) {
			// The grace starts when the limit is reached, not when the steering is
			// delivered, so a wedged run cannot outlive it.
			hardReason = hard;
			steer("budget-hard", `Hard budget reached (${hard}). Stop calling tools and return your best answer now.`, hard);
			hardTimer = scheduleAt(now() + budgetGraceMs, () => {
				hardTimer = undefined;
				if (!taskActive || exiting) return;
				exiting = true;
				try {
					ui?.setStatus?.(BUDGET_STATUS_KEY, `Subagent budget exceeded: ${hard}`);
				} catch {
					// Exit regardless.
				}
				setTimer(() => void exitAfterCleanup(BUDGET_EXIT_CODE, deps.beforeExit, exit, deps.beforeExitBoundMs), exitFlushMs);
			});
			return;
		}
		if (softWarned) return;
		const soft = subagentBudgetSoftViolation(usage, budget);
		if (!soft) return;
		softWarned = true;
		steer("budget-soft", `Budget is approaching its limit (${soft}). Wrap up now and preserve your best findings.`, soft);
	}

	if (deadlineAt !== undefined && timeoutMs !== undefined && now() < deadlineAt) {
		scheduleAt(deadlineAt - timeoutMs * (1 - SUBAGENT_TIME_WARNING_RATIO), () => {
			const at = now();
			// A hard budget steer supersedes the time warning.
			if (!taskActive || timeWarned || exiting || hardReason !== undefined) return;
			if (!subagentTimeWarningDue(deadlineAt, timeoutMs, at)) return;
			timeWarned = true;
			steer("time", subagentTimeWarning(deadlineAt, at));
		});
	}

	const remember = (ctx: unknown) => {
		const candidate = (ctx as UiContext | undefined)?.ui;
		if (candidate) ui = candidate;
	};

	pi.on("before_agent_start", (event, ctx) => {
		remember(ctx);
		// A run started by a custom message (a process-exit notification) resumes
		// the current task, as does any run after an interruption; otherwise a
		// prompt starts a new one.
		if (taskActive && interrupted) {
			interrupted = false;
			return;
		}
		const start = event as { messageType?: string; prompt?: unknown };
		if (start.messageType === "custom") return;
		stopTask();
		taskActive = true;
		lastEndWasParked = false;
		usage = { cost: 0, turns: 0, toolCallCount: 0, usageTokens: 0 };
		softWarned = false;
		hardReason = undefined;
		const at = now();
		timeWarned = subagentTimeWarningDue(deadlineAt, timeoutMs, at);
		// A task that starts inside the warning window is warned now unless its
		// prompt states the remaining time: one from someone other than the
		// launcher (another pi, a human in babysit-app) does not.
		if (timeWarned && deadlineAt !== undefined && !(typeof start.prompt === "string" && start.prompt.includes(TIME_NOTE_PREFIX))) {
			return {
				message: {
					customType: LIMIT_MESSAGE_TYPE,
					content: subagentTimeWarning(deadlineAt, at),
					display: false,
					details: { limit: "time" satisfies LimitKind },
				},
			};
		}
	});

	pi.on("turn_start", (_event, ctx) => {
		remember(ctx);
		if (!taskActive) return;
		usage.turns++;
		checkBudget();
	});

	pi.on("tool_execution_start", (_event, ctx) => {
		remember(ctx);
		if (!taskActive) return;
		usage.toolCallCount++;
		checkBudget();
	});

	pi.on("message_end", (event, ctx) => {
		remember(ctx);
		if (!taskActive) return;
		const message = (event as {
			message?: { role?: string; usage?: { totalTokens?: number; cost?: { total?: number } } };
		}).message;
		if (message?.role !== "assistant" || !message.usage) return;
		const finite = (value: number | undefined) => (typeof value === "number" && Number.isFinite(value) ? value : 0);
		usage.usageTokens += finite(message.usage.totalTokens);
		usage.cost += finite(message.usage.cost?.total);
		checkBudget();
	});

	pi.on("agent_end", (event) => {
		lastEndWasParked = isParked((event as { messages?: Parameters<typeof isParked>[0] }).messages);
	});

	// The over-budget run keeps going until the exit, after its cleanup: it
	// must start no process the cleanup has already missed, and take no task.
	refuseWorkWhileExiting(pi, () => exiting);

	pi.on("agent_settled", (event, ctx) => {
		remember(ctx);
		// An aborted run interrupts the task; it does not end it.
		if ((event as { aborted?: boolean } | undefined)?.aborted === true) {
			if (taskActive) interrupted = true;
			return;
		}
		// A settle that only parks on a background process does not end the task.
		if (!lastEndWasParked) stopTask();
	});

	// `/reload` replaces this instance; its timers must not act afterwards.
	pi.on("session_shutdown", () => {
		for (const timer of timers) clearTimer(timer);
		timers.clear();
		hardTimer = undefined;
		taskActive = false;
	});
	return true;
}

/** Installs enforcement of the limits in this process's environment. */
export default function (pi: ExtensionAPI, deps: SelfLimitsDeps = {}): boolean {
	return installSelfLimits(pi, readSelfLimits(process.env), { budgetGraceMs: testBudgetGraceMs(process.env), ...deps });
}

/** The test-only grace override in `env` (TEST_BUDGET_GRACE_ENV), if it is a non-negative number. */
export function testBudgetGraceMs(env: NodeJS.ProcessEnv): number | undefined {
	const raw = env[TEST_BUDGET_GRACE_ENV]?.trim();
	const value = raw ? Number(raw) : NaN;
	return Number.isFinite(value) && value >= 0 ? value : undefined;
}
