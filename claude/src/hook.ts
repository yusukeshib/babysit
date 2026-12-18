/**
 * Claude Code hook handler: `node hook.mjs <Event>` with the hook input on
 * stdin. See hooks/hooks.json for the wiring and state.ts for the files.
 *
 * Every Claude that loads the plugin (the starter side):
 * - SessionStart: record the Claude session; idle.
 * - UserPromptSubmit: busy; pending notifications join the prompt.
 * - Stop: deliver pending notifications by continuing the turn, else idle;
 *   honor babysit_kill { id: "self" }.
 * - PreToolUse (Bash): refuse interactive claude/pi launches.
 * - PostToolUse (babysit tools, asyncRewake): the one notification waiter;
 *   exits 2 with the notification text to wake Claude.
 * - SessionEnd: the quit cleanup (bounded).
 * A Claude under babysit also reports busy/idle with `babysit activity`.
 *
 * A Claude agent ($BABYSIT_SUBAGENT=1, limits.ts) additionally counts its task
 * in AgentPostToolUse / UserPromptSubmit / Stop, refuses tools after a hard
 * budget stop (AgentPreToolUse), and arms its idle reap at Stop: a detached
 * timer process (`hook.mjs __reap`), cancelled by the next UserPromptSubmit,
 * which runs the quit cleanup (bounded) and then ends the agent.
 */
import { spawn } from "node:child_process";
import * as fs from "node:fs";
import * as path from "node:path";
import { bs, bsDetached } from "./babysit";
import { tuiAgentViolation } from "./guard";
import {
	graceMs,
	isAgent,
	limitAction,
	newTask,
	ratesFromResult,
	readCounters,
	readLimits,
	readTranscript,
	TIME_NOTE_PREFIX,
	timeWarning,
	timeWarningDue,
	writeCounters,
} from "./limits";
import {
	type Activity,
	allMeta,
	claimNotifications,
	isAlive,
	notificationText,
	pendingNotifications,
	processStartTime,
	readActivity,
	readJson,
	readText,
	stateDirFor,
	writeActivity,
	writeAtomic,
} from "./state";
import { BabysitTools } from "./tools";
import { sleep } from "./util";

/** How long the quit cleanup may take (SessionEnd, self-exits). */
export const QUIT_BOUND_MS = 20_000;
const WAITER_POLL_MS = 250;
/** The waiter's own lifetime, below the hook timeout in hooks.json. */
const WAITER_LIFETIME_MS = 23 * 3_600_000;
const EXITING_REFUSAL = "This agent is stopping itself and takes no new work.";

interface HookInput {
	session_id?: string;
	transcript_path?: string;
	cwd?: string;
	model?: string | { id?: string };
	source?: string;
	reason?: string;
	prompt?: string;
	tool_name?: string;
	tool_input?: Record<string, unknown>;
	stop_hook_active?: boolean;
}

function output(value: unknown): void {
	process.stdout.write(JSON.stringify(value));
}

function setActivity(dir: string, activity: Activity, env: NodeJS.ProcessEnv): void {
	writeActivity(dir, activity);
	if (env.BABYSIT_SESSION_ID) bsDetached(["activity", "-s", env.BABYSIT_SESSION_ID, activity]);
}

/** Run the quit cleanup of the session in `dir`, bounded. */
export async function quitCleanup(dir: string, env: NodeJS.ProcessEnv = process.env): Promise<void> {
	const tools = new BabysitTools({ stateDir: dir, ownSessionId: env.BABYSIT_SESSION_ID || undefined });
	await Promise.race([tools.quitCleanup().catch(() => []), sleep(QUIT_BOUND_MS)]);
	writeAtomic(path.join(dir, "quit-done"), String(Date.now()));
}

/** Whether this Claude waits for work it started (a process or an agent whose end is still to be reported). */
function hasPendingWork(dir: string): boolean {
	return allMeta(dir).some((meta) => !meta.reference && (meta.kind === "process" ? !meta.notified && !meta.suppressed : meta.owed === true));
}

function agentDeadline(claudePid: number, timeoutMs: number | undefined): number | undefined {
	if (!timeoutMs) return undefined;
	const start = processStartTime(claudePid);
	return start === undefined ? undefined : start * 1000 + timeoutMs;
}

/** The agent's learned price rates: from its latest `result` line in its babysit log. */
async function learnRates(env: NodeJS.ProcessEnv): Promise<Record<string, number>> {
	if (!env.BABYSIT_SESSION_ID) return {};
	const r = await bs(["log", "-s", env.BABYSIT_SESSION_ID, "--grep", '^\\{"type":"result"', "--tail", "1"], { timeoutMs: 5_000, maxStdoutBytes: 4_000_000 });
	const line = r.stdout.trim().split("\n").pop();
	if (!line) return {};
	try {
		return ratesFromResult(JSON.parse(line));
	} catch {
		return {};
	}
}

export async function handleHook(event: string, input: HookInput, env: NodeJS.ProcessEnv = process.env): Promise<number> {
	const claudePid = Number(env.CLAUDE_PID || process.ppid);
	const dir = stateDirFor(claudePid);
	if (!dir) return 0;
	const agent = isAgent(env);
	const limits = agent ? readLimits(env) : undefined;
	switch (event) {
		case "SessionStart": {
			const model = typeof input.model === "string" ? input.model : input.model?.id;
			const previous = readJson<Record<string, unknown>>(path.join(dir, "session.json")) ?? {};
			writeAtomic(
				path.join(dir, "session.json"),
				JSON.stringify({ ...previous, sessionId: input.session_id, transcriptPath: input.transcript_path, cwd: input.cwd, source: input.source, ...(model ? { model } : {}) }),
			);
			setActivity(dir, "idle", env);
			return 0;
		}
		case "UserPromptSubmit": {
			const wasBusy = readActivity(dir) === "busy";
			fs.rmSync(path.join(dir, "reaper"), { force: true });
			if (fs.existsSync(path.join(dir, "exiting"))) {
				output({ decision: "block", reason: EXITING_REFUSAL });
				return 0;
			}
			setActivity(dir, "busy", env);
			const context: string[] = [];
			if (agent && limits && !wasBusy) {
				// A message to an idle agent starts a task: fresh counters.
				const previous = readCounters(dir);
				let transcriptOffset = 0;
				try {
					transcriptOffset = input.transcript_path ? fs.statSync(input.transcript_path).size : 0;
				} catch {
					/* new transcript */
				}
				const counters = newTask(previous, Date.now(), transcriptOffset);
				if (limits.budget?.maxCost) counters.rates = { ...counters.rates, ...(await learnRates(env)) };
				const deadlineAt = agentDeadline(claudePid, limits.timeoutMs);
				const now = Date.now();
				counters.timeWarned = false;
				if (timeWarningDue(deadlineAt, limits.timeoutMs, now)) {
					counters.timeWarned = true;
					if (!(input.prompt ?? "").includes(TIME_NOTE_PREFIX)) context.push(timeWarning(deadlineAt!, now));
				}
				writeCounters(dir, counters);
			}
			const pending = claimNotifications(dir);
			if (pending.length > 0) context.push(notificationText(pending));
			if (context.length > 0) output({ hookSpecificOutput: { hookEventName: "UserPromptSubmit", additionalContext: context.join("\n\n") } });
			return 0;
		}
		case "Stop": {
			if (fs.existsSync(path.join(dir, "shutdown-request"))) {
				// babysit_kill { id: "self" }: end this Claude once its reply is out.
				setActivity(dir, "idle", env);
				setTimeout(() => {
					try {
						process.kill(claudePid, "SIGTERM");
					} catch {
						/* gone */
					}
				}, 500).unref();
				await sleep(600);
				return 0;
			}
			let stopped = false;
			if (agent) {
				const counters = readCounters(dir);
				if (counters) {
					readTranscript(counters, input.transcript_path);
					stopped = counters.hardAt !== undefined;
					writeCounters(dir, counters);
				}
			}
			const pending = stopped || fs.existsSync(path.join(dir, "exiting")) ? [] : claimNotifications(dir);
			if (pending.length > 0) {
				output({ decision: "block", reason: notificationText(pending) });
				return 0;
			}
			setActivity(dir, "idle", env);
			if (agent && limits?.reapAfterMs && !hasPendingWork(dir)) armReaper(dir, claudePid, limits.reapAfterMs, env);
			return 0;
		}
		case "PreToolUse": {
			const deny = (reason: string) => {
				output({ hookSpecificOutput: { hookEventName: "PreToolUse", permissionDecision: "deny", permissionDecisionReason: reason } });
				return 0;
			};
			if (fs.existsSync(path.join(dir, "exiting"))) return deny(EXITING_REFUSAL);
			if (input.tool_name === "Bash") {
				const command = typeof input.tool_input?.command === "string" ? input.tool_input.command : "";
				const violation = tuiAgentViolation(command);
				if (violation) return deny(violation);
			}
			return 0;
		}
		case "AgentPreToolUse": {
			if (!agent || !limits) return 0;
			const counters = readCounters(dir);
			if (counters?.hardAt !== undefined && Date.now() >= counters.hardAt + graceMs(env)) {
				output({ continue: false, stopReason: `Budget limit reached (${counters.hardReason}); the grace period is over, so this task is stopped.` });
			}
			return 0;
		}
		case "AgentPostToolUse": {
			if (!agent || !limits) return 0;
			const counters = readCounters(dir) ?? newTask(undefined, Date.now(), 0);
			counters.toolCalls++;
			readTranscript(counters, input.transcript_path);
			const action = limitAction(counters, limits, Date.now(), graceMs(env), agentDeadline(claudePid, limits.timeoutMs));
			writeCounters(dir, counters);
			if (action.kind === "context") output({ hookSpecificOutput: { hookEventName: "PostToolUse", additionalContext: action.text } });
			else if (action.kind === "stop") output({ continue: false, stopReason: action.reason });
			return 0;
		}
		case "PostToolUse":
			return await waitForNotification(dir, claudePid);
		case "SessionEnd": {
			// `/clear` switches sessions inside the same Claude: no quit.
			if (input.reason === "clear") return 0;
			await quitCleanup(dir, env);
			return 0;
		}
		default:
			return 0;
	}
}

/** Start the idle-reap timer: a detached process that ends the agent after `ms` idle. */
function armReaper(dir: string, claudePid: number, ms: number, env: NodeJS.ProcessEnv): void {
	const token = `${Date.now()}-${process.pid}`;
	writeAtomic(path.join(dir, "reaper"), token);
	// Only the hook script itself runs the timer (not a test runner).
	if (!/hook\.mjs$/.test(process.argv[1] ?? "")) return;
	try {
		const child = spawn(process.execPath, [process.argv[1], "__reap", dir, String(claudePid), String(ms), token], {
			env,
			stdio: "ignore",
			detached: true,
		});
		child.unref();
	} catch {
		/* no reap */
	}
}

/** The idle-reap timer process. */
export async function reap(dir: string, claudePid: number, ms: number, token: string, env: NodeJS.ProcessEnv = process.env): Promise<void> {
	await sleep(ms);
	const current = () => readText(path.join(dir, "reaper")) === token;
	if (!current() || !isAlive(claudePid) || readActivity(dir) !== "idle" || pendingNotifications(dir).length > 0 || hasPendingWork(dir)) return;
	writeAtomic(path.join(dir, "exiting"), "reap");
	await quitCleanup(dir, env);
	try {
		process.kill(claudePid, "SIGTERM");
	} catch {
		/* gone */
	}
}

/**
 * The notification waiter. The newest waiter wins (each start writes its pid
 * to `waiter`; an older one sees another pid and leaves), so one process
 * waits at any time. It ends with exit 2 and the notification on stderr,
 * which wakes an idle Claude; it leaves quietly when Claude is gone.
 */
async function waitForNotification(dir: string, claudePid: number): Promise<number> {
	const waiterFile = path.join(dir, "waiter");
	const me = `${process.pid}-${Math.random().toString(36).slice(2)}`;
	writeAtomic(waiterFile, me);
	const deadline = Date.now() + WAITER_LIFETIME_MS;
	while (Date.now() < deadline) {
		if (readText(waiterFile) !== me) return 0;
		if (!isAlive(claudePid)) return 0;
		if (pendingNotifications(dir).length > 0) {
			const claimed = claimNotifications(dir);
			if (claimed.length > 0) {
				writeActivity(dir, "busy");
				fs.rmSync(waiterFile, { force: true });
				process.stderr.write(notificationText(claimed));
				return 2;
			}
		}
		await sleep(WAITER_POLL_MS);
	}
	return 0;
}

async function main(): Promise<void> {
	const event = process.argv[2] ?? "";
	if (event === "__reap") {
		await reap(process.argv[3], Number(process.argv[4]), Number(process.argv[5]), process.argv[6]);
		process.exit(0);
	}
	let input: HookInput = {};
	try {
		const text = fs.readFileSync(0, "utf8");
		if (text.trim()) input = JSON.parse(text);
	} catch {
		/* no input */
	}
	let code = 0;
	try {
		code = await handleHook(event, input);
	} catch (error) {
		process.stderr.write(`babysit hook ${event}: ${error instanceof Error ? error.message : String(error)}\n`);
		code = 0;
	}
	process.exit(code);
}

if (process.argv[1] && /hook\.(mjs|ts)$/.test(process.argv[1])) void main();
