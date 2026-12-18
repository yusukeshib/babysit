/**
 * Agent-side limits: a Claude agent started by babysit_run enforces its own
 * task budget, time warning and idle reap through its hooks, so they hold
 * after the session that started it is gone. The launcher hands them over in
 * the environment (AGENT_ENV); nothing else watches them.
 *
 * Budget (`maxCost`, `maxTurns`, `maxToolCalls`, `maxUsageTokens`), per task:
 *   - A task starts with a message the agent receives while idle
 *     (UserPromptSubmit outside a turn); its counters are reset then. Steering
 *     and the runs woken by notifications belong to the running task.
 *   - Tool calls are counted in PostToolUse. Turns (model calls), usage tokens
 *     and cost come from the transcript (`transcript_path`): each assistant
 *     message counts once. Cost is estimated from the tokens at the model's
 *     rate, learned from the agent's own earlier `result` lines (exact per
 *     model) or, before the first one, from list prices per model family.
 *   - At 80 % of a limit the agent is told once to wrap up (additionalContext).
 *     Reaching a limit tells it to stop calling tools and answer, and starts
 *     the hard grace. After the grace, tool calls are refused and the turn is
 *     stopped (`continue: false`).
 *
 * Time warning: babysit stops the worker at its absolute timeout, measured
 * from launch. When 80 % has elapsed a running task is told once to finish; a
 * task that starts inside that window is told at its start unless its message
 * already states the remaining time (TIME_NOTE_PREFIX).
 */
import * as fs from "node:fs";
import * as path from "node:path";
import { AGENT_ENV } from "./babysit";
import { readJson, type SubagentBudget, writeAtomic } from "./state";
import { fmtDuration, isoSeconds, parseDurationMs } from "./util";

export const SOFT_RATIO = 0.8;
export const BUDGET_GRACE_MS = 90_000;
/** Tests only: replaces BUDGET_GRACE_MS (milliseconds). */
export const TEST_GRACE_ENV = "BABYSIT_AGENT_TEST_GRACE_MS";
export const TIME_WARNING_RATIO = 0.8;
export const TIME_NOTE_PREFIX = "Time limit: this worker is stopped at ";

export interface AgentLimits {
	budget?: SubagentBudget;
	timeoutMs?: number;
	reapAfterMs: number | null;
}

export interface BudgetUsage {
	cost: number;
	turns: number;
	toolCallCount: number;
	usageTokens: number;
}

/** Whether this process is a babysit Claude agent. */
export function isAgent(env: NodeJS.ProcessEnv = process.env): boolean {
	return env[AGENT_ENV.subagent] === "1";
}

export function readLimits(env: NodeJS.ProcessEnv = process.env): AgentLimits {
	const budget: SubagentBudget = {};
	for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"] as const) {
		const raw = env[AGENT_ENV[key]]?.trim();
		const value = raw ? Number(raw) : NaN;
		if (Number.isFinite(value) && value > 0) budget[key] = value;
	}
	const timeoutMs = parseDurationMs(env[AGENT_ENV.timeout]) ?? undefined;
	const reapRaw = env[AGENT_ENV.reapAfter] ?? "120s";
	const reapMs = ["none", "off"].includes(reapRaw.trim().toLowerCase()) ? null : parseDurationMs(reapRaw);
	return {
		...(Object.keys(budget).length > 0 ? { budget } : {}),
		...(timeoutMs ? { timeoutMs } : {}),
		reapAfterMs: reapMs ? reapMs : null,
	};
}

/** The environment that hands limits to an agent (unset limits are omitted). */
export function limitsEnv(limits: { budget?: SubagentBudget; timeoutMs?: number; reapAfter: string }): Record<string, string> {
	const env: Record<string, string> = { [AGENT_ENV.subagent]: "1", [AGENT_ENV.reapAfter]: limits.reapAfter };
	if (limits.timeoutMs !== undefined && limits.timeoutMs > 0) env[AGENT_ENV.timeout] = `${limits.timeoutMs}ms`;
	for (const key of ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"] as const) {
		const value = limits.budget?.[key];
		if (value !== undefined) env[AGENT_ENV[key]] = String(value);
	}
	return env;
}

export function budgetViolation(usage: BudgetUsage, budget?: SubagentBudget): string | null {
	if (!budget) return null;
	if (budget.maxCost != null && usage.cost >= budget.maxCost) return `cost $${usage.cost.toFixed(4)} reached maxCost $${budget.maxCost.toFixed(4)}`;
	if (budget.maxTurns != null && usage.turns >= budget.maxTurns) return `${usage.turns} turns reached maxTurns ${budget.maxTurns}`;
	if (budget.maxToolCalls != null && usage.toolCallCount >= budget.maxToolCalls) return `${usage.toolCallCount} tool calls reached maxToolCalls ${budget.maxToolCalls}`;
	if (budget.maxUsageTokens != null && usage.usageTokens >= budget.maxUsageTokens) return `${usage.usageTokens} usage tokens reached maxUsageTokens ${budget.maxUsageTokens}`;
	return null;
}

export function budgetSoftViolation(usage: BudgetUsage, budget?: SubagentBudget, ratio = SOFT_RATIO): string | null {
	if (!budget) return null;
	const percent = Math.round(ratio * 100);
	if (budget.maxCost != null && usage.cost >= budget.maxCost * ratio) return `cost $${usage.cost.toFixed(4)} reached ${percent}% of maxCost $${budget.maxCost.toFixed(4)}`;
	if (budget.maxTurns != null && usage.turns >= Math.max(1, Math.ceil(budget.maxTurns * ratio))) return `${usage.turns} turns reached ${percent}% of maxTurns ${budget.maxTurns}`;
	if (budget.maxToolCalls != null && usage.toolCallCount >= Math.max(1, Math.ceil(budget.maxToolCalls * ratio))) return `${usage.toolCallCount} tool calls reached ${percent}% of maxToolCalls ${budget.maxToolCalls}`;
	if (budget.maxUsageTokens != null && usage.usageTokens >= Math.max(1, Math.ceil(budget.maxUsageTokens * ratio))) return `${usage.usageTokens} usage tokens reached ${percent}% of maxUsageTokens ${budget.maxUsageTokens}`;
	return null;
}

export function timeWarningDue(deadlineAt: number | undefined, timeoutMs: number | undefined, now: number): boolean {
	if (deadlineAt === undefined || timeoutMs === undefined || timeoutMs <= 0) return false;
	return now >= deadlineAt - timeoutMs * (1 - TIME_WARNING_RATIO) && now < deadlineAt;
}

export function timeWarning(deadlineAt: number, now: number): string {
	return `Time check: about ${fmtDuration(deadlineAt - now)} remain before this worker is stopped at ${isoSeconds(deadlineAt)}. Finish now, or give your final answer and state what remains unfinished.`;
}

/** The time note a task message carries (the launcher adds it). */
export function timeNote(deadlineAt: number | undefined, timeoutMs: number | undefined, now: number): string | null {
	if (deadlineAt === undefined || timeoutMs === undefined) return null;
	return [
		`${TIME_NOTE_PREFIX}${isoSeconds(deadlineAt)} (its ${fmtDuration(timeoutMs)} timeout);`,
		`about ${fmtDuration(deadlineAt - now)} remain now.`,
		"Use the time the task needs, but give your final answer before then: unfinished work is lost when the worker stops.",
		"`date -u` shows the current time.",
	].join(" ");
}

// ---------------------------------------------------------------------------
// cost estimate
// ---------------------------------------------------------------------------

/** Token weights relative to the input price (Anthropic's price structure). */
export interface TokenCounts {
	input: number;
	output: number;
	cacheRead: number;
	cacheWrite5m: number;
	cacheWrite1h: number;
}

export function weightedUnits(t: TokenCounts): number {
	return t.input + t.output * 5 + t.cacheRead * 0.1 + t.cacheWrite5m * 1.25 + t.cacheWrite1h * 2;
}

/** List input price per token by model family, used before a result reports the exact rate. */
export function fallbackRate(model: string | undefined): number {
	const m = (model ?? "").toLowerCase();
	if (m.includes("haiku")) return 1e-6;
	if (m.includes("sonnet")) return 3e-6;
	return 5e-6;
}

/**
 * Input price per token per model from a `result` line's
 * `model_usage_since_last_result` (or `modelUsage`): costUSD divided by its
 * weighted tokens.
 */
export function ratesFromResult(result: Record<string, unknown>): Record<string, number> {
	const rates: Record<string, number> = {};
	const models = (result.model_usage_since_last_result ?? result.modelUsage) as Record<string, Record<string, number>> | undefined;
	if (!models || typeof models !== "object") return rates;
	for (const [model, u] of Object.entries(models)) {
		const write1h = u.cacheCreationEphemeral1hInputTokens ?? 0;
		const write5m = u.cacheCreationEphemeral5mInputTokens ?? Math.max(0, (u.cacheCreationInputTokens ?? 0) - write1h);
		const units = weightedUnits({ input: u.inputTokens ?? 0, output: u.outputTokens ?? 0, cacheRead: u.cacheReadInputTokens ?? 0, cacheWrite5m: write5m, cacheWrite1h: write1h });
		if (units > 0 && typeof u.costUSD === "number" && u.costUSD > 0) rates[model] = u.costUSD / units;
	}
	return rates;
}

// ---------------------------------------------------------------------------
// per-task counters (limits.json in the agent's state directory)
// ---------------------------------------------------------------------------

export interface TaskCounters {
	/** When the task started (ms). */
	taskStartedAt: number;
	toolCalls: number;
	turns: number;
	usageTokens: number;
	cost: number;
	/** Transcript bytes already read. */
	transcriptOffset: number;
	/** Assistant message ids counted in this task. */
	messageIds: string[];
	softSent?: boolean;
	hardAt?: number;
	hardReason?: string;
	timeWarned?: boolean;
	/** Learned input price per token per model. */
	rates?: Record<string, number>;
}

export function countersFile(dir: string): string {
	return path.join(dir, "limits.json");
}

export function readCounters(dir: string): TaskCounters | undefined {
	return readJson<TaskCounters>(countersFile(dir));
}

export function writeCounters(dir: string, counters: TaskCounters): void {
	writeAtomic(countersFile(dir), JSON.stringify(counters));
}

export function newTask(previous: TaskCounters | undefined, now: number, transcriptOffset: number): TaskCounters {
	return { taskStartedAt: now, toolCalls: 0, turns: 0, usageTokens: 0, cost: 0, transcriptOffset, messageIds: [], rates: previous?.rates, timeWarned: previous?.timeWarned };
}

/**
 * Add the assistant messages appended to the transcript since the last read
 * (each message id once) to the task's turns, tokens and cost.
 */
export function readTranscript(counters: TaskCounters, transcriptPath: string | undefined): void {
	if (!transcriptPath) return;
	let size: number;
	try {
		size = fs.statSync(transcriptPath).size;
	} catch {
		return;
	}
	if (size < counters.transcriptOffset) counters.transcriptOffset = 0;
	if (size === counters.transcriptOffset) return;
	const fd = fs.openSync(transcriptPath, "r");
	try {
		const buffer = Buffer.alloc(size - counters.transcriptOffset);
		fs.readSync(fd, buffer, 0, buffer.length, counters.transcriptOffset);
		const text = buffer.toString("utf8");
		const lastNewline = text.lastIndexOf("\n");
		if (lastNewline < 0) return;
		counters.transcriptOffset += Buffer.byteLength(text.slice(0, lastNewline + 1));
		const seen = new Set(counters.messageIds);
		for (const line of text.slice(0, lastNewline).split("\n")) {
			if (!line.includes('"assistant"')) continue;
			let entry: { type?: string; message?: { id?: string; model?: string; usage?: Record<string, unknown> } };
			try {
				entry = JSON.parse(line);
			} catch {
				continue;
			}
			const message = entry.message;
			if (entry.type !== "assistant" || !message?.id || seen.has(message.id)) continue;
			seen.add(message.id);
			counters.messageIds.push(message.id);
			counters.turns++;
			const usage = message.usage ?? {};
			const n = (value: unknown) => (typeof value === "number" && Number.isFinite(value) ? value : 0);
			const cacheCreation = (usage.cache_creation ?? {}) as Record<string, unknown>;
			const write1h = n(cacheCreation.ephemeral_1h_input_tokens);
			const write = n(usage.cache_creation_input_tokens);
			const tokens: TokenCounts = {
				input: n(usage.input_tokens),
				output: n(usage.output_tokens),
				cacheRead: n(usage.cache_read_input_tokens),
				cacheWrite1h: write1h,
				cacheWrite5m: Math.max(0, write - write1h),
			};
			counters.usageTokens += tokens.input + tokens.output + tokens.cacheRead + write;
			const rate = (message.model && counters.rates?.[message.model]) || fallbackRate(message.model);
			counters.cost += weightedUnits(tokens) * rate;
		}
		if (counters.messageIds.length > 2000) counters.messageIds.splice(0, counters.messageIds.length - 2000);
	} finally {
		fs.closeSync(fd);
	}
}

export function budgetUsage(counters: TaskCounters): BudgetUsage {
	return { cost: counters.cost, turns: counters.turns, toolCallCount: counters.toolCalls, usageTokens: counters.usageTokens };
}

export function graceMs(env: NodeJS.ProcessEnv = process.env): number {
	const raw = env[TEST_GRACE_ENV]?.trim();
	const value = raw ? Number(raw) : NaN;
	return Number.isFinite(value) && value >= 0 ? value : BUDGET_GRACE_MS;
}

export type LimitAction =
	| { kind: "none" }
	| { kind: "context"; text: string }
	| { kind: "stop"; reason: string };

/**
 * What the counters call for now: nothing, guidance for the model, or a hard
 * stop (the grace after a reached limit is over). Updates the counters' flags.
 */
export function limitAction(counters: TaskCounters, limits: AgentLimits, now: number, grace: number, deadlineAt?: number): LimitAction {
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
			text: `babysit budget: ${hard}. Stop calling tools now and give your final answer: what you did, what you found, and what remains. The task is stopped in ${fmtDuration(grace)}.`,
		};
	}
	const notes: string[] = [];
	if (!counters.softSent) {
		const soft = budgetSoftViolation(usage, limits.budget);
		if (soft) {
			counters.softSent = true;
			notes.push(`babysit budget: ${soft}. Wrap up: finish the essential part and give your final answer soon.`);
		}
	}
	if (!counters.timeWarned && timeWarningDue(deadlineAt, limits.timeoutMs, now)) {
		counters.timeWarned = true;
		notes.push(timeWarning(deadlineAt!, now));
	}
	return notes.length > 0 ? { kind: "context", text: notes.join("\n") } : { kind: "none" };
}
