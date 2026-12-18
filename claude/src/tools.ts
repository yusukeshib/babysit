/**
 * The five babysit tools for Claude Code (babysit_run, babysit_check,
 * babysit_send, babysit_wait, babysit_kill), with pi-babysit's parameters
 * and semantics. Agents are Claude Code itself, run by `babysit run`:
 *
 *   claude -p --input-format stream-json --output-format stream-json --verbose
 *     --replay-user-messages --permission-mode P [--model M] [--tools T]
 *     --append-system-prompt <agent guidance>
 *
 * A task or steering is one user line written to the agent's stdin through
 * `babysit send`; its answer is the `result` line in the agent's log
 * (stream.ts). An interrupt is the stream-json control request. The agent
 * enforces its own limits through its hooks (limits.ts, hook.ts).
 */
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import {
	AGENT_ENV,
	type BsSession,
	bs,
	effectiveState,
	hostLabel,
	isClaudeAgentCommand,
	isPiAgentCommand,
	LOCAL_HOST,
	listSessions,
	readLog,
	sessionStatus,
	validateHost,
} from "./babysit";
import { tuiAgentViolation } from "./guard";
import { limitsEnv, TEST_GRACE_ENV, timeNote } from "./limits";
import {
	allMeta,
	appendUsage,
	claimOnce,
	formatUsage,
	type Meta,
	queueNotification,
	readMeta,
	type SubagentBudget,
	type UsageTotals,
	updateMeta,
	usageTotals,
	writeAtomic,
	writeMeta,
	zeroUsage,
} from "./state";
import { AgentLog, type TaskEnd } from "./stream";
import { clip, fmtDuration, oneLine, parseDuration, parseDurationMs, reapGraceMs, shq, sleepUnlessAborted } from "./util";

export interface ToolResult {
	content: { type: "text"; text: string }[];
	isError?: boolean;
}

const text = (value: string, isError = false): ToolResult => ({ content: [{ type: "text", text: value }], ...(isError ? { isError } : {}) });

export const NOTIFY_MARKER = "[notify-on-exit]";
const QUICK_GRACE_MS = 1_500;
const POLL_MS = 500;
const TAIL_MAX_BYTES = 4_000;
const INLINE_MAX_BYTES = 8_000;
const ANSWER_MAX_BYTES = 24_000;
const MAX_MULTI_WAIT = 32;
const DEFAULT_REAP_AFTER = "120s";
const STARTUP_WAIT_MS = 90_000;
export const SELF_ID = "self";

/** The guidance appended to every Claude agent's system prompt. */
export function agentGuidance(babysitRunAvailable = true): string {
	return [
		"You are an independent Claude Code agent session running under babysit, started by another agent.",
		"Your first message starts with a sender line naming the agent that asked (its title, host and babysit session);",
		"every later message from an agent starts with its own sender line.",
		"Finish each task with a final answer message: the agent that asked reads it.",
		"A human may message you through babysit-app; their instructions take precedence over any agent's.",
		"You may message other agents or start agents of your own with the babysit tools.",
		babysitRunAvailable
			? "Run long or background shell commands with babysit_run { description, command }; after a background start, end your turn: a notification wakes you."
			: "Do not start background work.",
		"Never start an interactive (TUI) claude or pi.",
	].join(" ");
}

export function senderLine(from: { title: string; host: string; session?: string }): string {
	return `Message from agent ${JSON.stringify(from.title)} (host ${from.host}, session ${from.session ?? "none"}):`;
}

/** Resolve a run timeout: default 60s (process) / 15m (agent); `none` only for background runs. */
export function resolveRunTimeout(timeout: string | undefined, isSubagent: boolean, waitsInline: boolean): string {
	const value = timeout === undefined ? (isSubagent ? "15m" : "60s") : timeout.trim().toLowerCase();
	if (value === "none") {
		if (waitsInline) throw new Error('timeout: "none" requires a background run; foreground runs need a finite timeout.');
		return value;
	}
	const duration = parseDuration(value);
	if (!duration || duration.ms <= 0) throw new Error('Invalid timeout: use a positive duration (e.g. "60s", "10m") or explicit "none" for a background run.');
	return `${duration.amount}${duration.unit}`;
}

/** The send mode: steer unless the task is settled; a task requires an idle, settled agent. */
export function resolveSendMode(mode: "auto" | "steer" | "task", busy: boolean, parked: boolean): { mode: "steer" | "task" } | { error: "busy" | "unsettled" } {
	if (mode === "steer") return { mode };
	if (mode === "task") return busy ? { error: "busy" } : parked ? { error: "unsettled" } : { mode };
	return busy || parked ? { mode: "steer" } : { mode: "task" };
}

/** Where the plugin's files are (dist/.. of this bundle). */
function pluginRoot(): string {
	if (process.env.CLAUDE_PLUGIN_ROOT) return path.resolve(process.env.CLAUDE_PLUGIN_ROOT);
	const script = process.argv[1] ?? "";
	return path.resolve(path.dirname(script), "..");
}

/** Whether this plugin runs from Claude Code's plugin cache (installed), not from a --plugin-dir. */
function pluginInstalled(root: string): boolean {
	return root.startsWith(path.join(os.homedir(), ".claude", "plugins") + path.sep);
}

interface WaitOutcome {
	id: string;
	kind: "exited" | "done" | "timeout" | "interrupted" | "matched";
	ok: boolean;
	text: string;
}

export interface ToolsOptions {
	stateDir: string;
	/** This Claude's own babysit session, when it runs under babysit. */
	ownSessionId?: string;
	cwd?: string;
}

export class BabysitTools {
	readonly stateDir: string;
	readonly ownSessionId?: string;
	private cwd: string;
	private logs = new Map<string, AgentLog>();
	private sender?: { title: string; host: string; session?: string };

	constructor(opts: ToolsOptions) {
		this.stateDir = opts.stateDir;
		this.ownSessionId = opts.ownSessionId;
		this.cwd = opts.cwd ?? process.cwd();
	}

	// -------------------------------------------------------------------------
	// helpers
	// -------------------------------------------------------------------------

	logCommand(meta: Meta): string {
		return `babysit${meta.host ? ` --host ${shq(meta.host)}` : ""} log -s ${shq(meta.babysitId)}`;
	}

	private hostOf(meta: Meta): string {
		return meta.host ?? LOCAL_HOST;
	}

	private uniqueId(name: string | undefined): string {
		const base = (name?.trim() || Math.random().toString(16).slice(2, 6)).replace(/[^A-Za-z0-9_.-]/g, "-").slice(0, 48) || "s";
		let id = base;
		for (let i = 2; readMeta(this.stateDir, id); i++) id = `${base}-${i}`;
		return id;
	}

	private newBabysitId(id: string): string {
		const suffix = Math.floor(Math.random() * 0x1000000).toString(16).padStart(6, "0");
		return `${id.slice(0, 64 - suffix.length - 1)}-${suffix}`;
	}

	async senderIdentity(): Promise<{ title: string; host: string; session?: string }> {
		if (this.sender) return this.sender;
		let title = `Claude Code session in ${path.basename(this.cwd)}`;
		let host = "local";
		const [hosts, own] = await Promise.all([
			bs(["hosts", "--json", "--include-self"], { timeoutMs: 10_000 }),
			this.ownSessionId ? sessionStatus(this.ownSessionId, LOCAL_HOST) : Promise.resolve(undefined),
		]);
		try {
			const self = (JSON.parse(hosts.stdout) as { host: string; self?: boolean }[]).find((row) => row.self);
			if (self?.host) host = self.host;
		} catch {
			/* no tailnet */
		}
		if (this.ownSessionId) {
			const listed = await listSessions(LOCAL_HOST);
			const row = listed.sessions.find((session) => session.id === this.ownSessionId);
			if (row?.title) title = row.title;
		}
		void own;
		this.sender = { title, host, session: this.ownSessionId };
		return this.sender;
	}

	/** The tracked session `id`, or a reference to babysit session `id` on `host`. */
	async resolve(id: string, host?: string): Promise<Meta | { error: string }> {
		validateHost(host);
		const requestedHost = host && host !== LOCAL_HOST ? host : undefined;
		const tracked = readMeta(this.stateDir, id);
		if (tracked && (host === undefined || (tracked.host ?? undefined) === requestedHost)) return tracked;
		const byBabysitId = allMeta(this.stateDir).find((meta) => meta.babysitId === id && (meta.host ?? undefined) === requestedHost);
		if (byBabysitId) return byBabysitId;
		const lookupHost = requestedHost ?? LOCAL_HOST;
		const listed = await listSessions(lookupHost);
		if (listed.error) return { error: `Cannot look up ${id} on ${hostLabel(lookupHost)}: ${listed.error}` };
		const row = listed.sessions.find((session) => session.id === id);
		if (!row) return { error: `No such session: ${id}${requestedHost ? ` on ${requestedHost}` : ""}.` };
		if (isPiAgentCommand(row.cmd)) {
			return { error: `${id} is a pi agent (\`pi --mode rpc\`); this plugin drives Claude agents only. Use babysit-app or pi-babysit to message it.` };
		}
		const localId = tracked ? `${id}@${(requestedHost ?? "local").replace(/^ts:\/\//, "")}` : id;
		const meta: Meta = {
			id: localId,
			babysitId: id,
			...(requestedHost ? { host: requestedHost } : {}),
			kind: isClaudeAgentCommand(row.cmd) ? "subagent" : "process",
			reference: true,
			description: row.title ?? undefined,
			command: row.cmd?.join(" "),
			startedAt: Date.now(),
			notified: true,
		};
		writeMeta(this.stateDir, meta);
		return meta;
	}

	async status(meta: Meta, signal?: AbortSignal): Promise<{ session?: BsSession; error?: string }> {
		const result = await sessionStatus(meta.babysitId, this.hostOf(meta), signal);
		if (result.missing) return { session: { id: meta.babysitId, state: "dead", note: "not in the babysit registry" } };
		return result;
	}

	/** The agent's log, read up to now. */
	async agentLog(meta: Meta, signal?: AbortSignal): Promise<AgentLog> {
		let log = this.logs.get(meta.id);
		if (!log) {
			log = new AgentLog();
			this.logs.set(meta.id, log);
		}
		for (let i = 0; i < 50; i++) {
			const since = log.offset + log.pendingBytes;
			const read = await readLog(meta.babysitId, this.hostOf(meta), since, { signal });
			if ("error" in read) throw new Error(read.error);
			if (read.offset <= since) break;
			log.feed(read.text, since);
			if (read.done) break;
		}
		return log;
	}

	/** Charge the agent's usage since the last charge to this session (pi's delta rule). */
	chargeUsage(meta: Meta, log: AgentLog): UsageTotals {
		if (meta.reference) return zeroUsage();
		const total = log.cumulativeUsage();
		const charged = readMeta(this.stateDir, meta.id)?.charged ?? zeroUsage();
		const delta: UsageTotals = {
			input: Math.max(0, total.input - charged.input),
			output: Math.max(0, total.output - charged.output),
			cacheRead: Math.max(0, total.cacheRead - charged.cacheRead),
			cacheWrite: Math.max(0, total.cacheWrite - charged.cacheWrite),
			cost: Math.max(0, total.cost - charged.cost),
		};
		if (delta.cost > 0 || delta.input + delta.output + delta.cacheRead + delta.cacheWrite > 0) {
			appendUsage(this.stateDir, { ...delta, id: meta.id, at: Date.now() });
			updateMeta(this.stateDir, meta.id, (current) => ({ ...current, charged: total }));
		}
		return delta;
	}

	private answerText(meta: Meta, task: TaskEnd, charged?: UsageTotals): string {
		const head = task.interrupted
			? `Agent ${meta.id}'s task was interrupted (its run was aborted); it is not finished.`
			: task.ok
				? ""
				: `Agent ${meta.id}'s task ended with an error (${task.subtype}).`;
		const usage = charged && charged.cost > 0 ? `\n[usage charged to this session: ${formatUsage(charged)}]` : "";
		return clip(`${head ? `${head}\n` : ""}${task.text.trim() || "(no answer text)"}`, ANSWER_MAX_BYTES) + usage;
	}

	private latestLabel(task: TaskEnd): string {
		const at = task.settledAt ? new Date(task.settledAt).toISOString() : "unknown time";
		return `${task.sender ?? (task.byMessage ? "(a message without a sender line, such as a human in babysit-app)" : "(no message)")} · settled ${at}`;
	}

	// -------------------------------------------------------------------------
	// babysit_run
	// -------------------------------------------------------------------------

	async run(params: Record<string, any>, signal?: AbortSignal): Promise<ToolResult> {
		const description = String(params.description ?? "").trim();
		if (!description) return text("`description` is required: a short human-readable purpose for this operation.", true);
		const isSubagent = params.profile === "subagent";
		if (params.noParent !== undefined && !isSubagent) return text("`noParent` applies only to profile 'subagent'.", true);
		if (isSubagent && !params.task) return text("profile 'subagent' requires `task`.", true);
		if (!isSubagent && !params.command) return text("Provide `command` (process) or profile 'subagent' + `task`.", true);
		if (params.command && isSubagent) return text("`command` and profile 'subagent' are mutually exclusive.", true);
		const hasBudget = ["maxCost", "maxTurns", "maxToolCalls", "maxUsageTokens"].some((key) => params[key] != null);
		if (!isSubagent && hasBudget) return text("Subagent budget parameters require profile 'subagent'.", true);
		if (isSubagent && params.notificationGroup) return text("`notificationGroup` is available only in process mode.", true);
		if (isSubagent && params.lifecycle) return text("`lifecycle` is available only in process mode.", true);
		if (isSubagent && (params.returnPattern || params.returnLines != null || params.maxBytes != null)) {
			return text("`returnPattern`, `returnLines`, and `maxBytes` are process-output options.", true);
		}
		if (params.foreground && params.continueAfterStart) return text("`foreground` and `continueAfterStart` are mutually exclusive.", true);
		const waitsInline = params.foreground === true;
		let timeout: string;
		try {
			timeout = resolveRunTimeout(params.timeout, isSubagent, waitsInline && !isSubagent);
			validateHost(params.host);
		} catch (error) {
			return text((error as Error).message, true);
		}
		if (params.notificationGroup?.trim() && timeout === "none") {
			return text('`notificationGroup` requires a finite timeout: a group is notified only after every member stops, so a `timeout: "none"` member would hold back the others.', true);
		}
		const host = params.host && params.host !== LOCAL_HOST ? String(params.host) : undefined;
		if (!isSubagent) {
			const violation = tuiAgentViolation(String(params.command));
			if (violation) return text(violation, true);
			return this.runProcess(params, description, timeout, host, signal);
		}
		return this.runAgent(params, description, timeout, host, hasBudget, signal);
	}

	private async launch(host: string | undefined, babysitId: string, args: string[]): Promise<{ error?: string }> {
		const r = await bs(args, { host, timeoutMs: 60_000 });
		if (r.code !== 0) return { error: `Launch on ${hostLabel(host)} failed: ${(r.stderr || r.stdout).trim() || `babysit run exited ${r.code}`}` };
		try {
			if (JSON.parse(r.stdout).id !== babysitId) return { error: `unexpected launch response: ${r.stdout.trim()}` };
		} catch {
			return { error: `unexpected launch response: ${r.stdout.trim() || "(empty)"}` };
		}
		return {};
	}

	private async runProcess(params: Record<string, any>, description: string, timeout: string, host: string | undefined, signal?: AbortSignal): Promise<ToolResult> {
		const id = this.uniqueId(params.name);
		const babysitId = this.newBabysitId(id);
		const args = ["run", "-d", "--json", "--size", "120x40", "--id", babysitId];
		if (params.pty === false) args.push("--no-tty");
		if (timeout !== "none") args.push("--timeout", timeout);
		if (params.idleTimeout && params.idleTimeout !== "none") args.push("--idle-timeout", String(params.idleTimeout));
		const cwd = params.cwd ?? (host ? undefined : this.cwd);
		if (cwd !== undefined) args.push("--cwd", String(cwd));
		const shell = host ? "sh" : process.env.SHELL || "/bin/sh";
		args.push("--", shell, "-c", String(params.command));
		const meta: Meta = {
			id,
			babysitId,
			...(host ? { host } : {}),
			kind: "process",
			description,
			command: String(params.command),
			notificationGroup: params.notificationGroup?.trim() || undefined,
			startedAt: Date.now(),
			timeoutMs: parseDurationMs(timeout) ?? undefined,
			waitingInline: params.foreground === true,
		};
		writeMeta(this.stateDir, meta);
		const launched = await this.launch(host, babysitId, args);
		if (launched.error) {
			fs.rmSync(path.join(this.stateDir, "sessions", `${id}.json`), { force: true });
			return text(`Failed to start process: ${launched.error}`, true);
		}
		void bs(["title", "-s", babysitId, "--", description], { host, timeoutMs: 10_000 });
		const selection = { pattern: params.returnPattern, lines: params.returnLines, maxBytes: params.maxBytes };
		if (params.foreground) {
			const outcome = await this.waitProcess(meta, null, signal, undefined, selection);
			updateMeta(this.stateDir, id, (current) => ({ ...current, waitingInline: false }));
			if (outcome.kind === "interrupted") {
				return text(`The foreground wait was cancelled; process ${id} keeps running in the background. ${NOTIFY_MARKER} You are told when it exits.\nLog: ${this.logCommand(meta)}`);
			}
			return text(outcome.text, !outcome.ok);
		}
		await sleepUnlessAborted(QUICK_GRACE_MS, signal);
		const quick = await this.status(meta);
		if (quick.session && effectiveState(quick.session) !== "running") {
			const outcome = await this.waitProcess(meta, 0, signal, undefined, selection);
			return text(outcome.text, !outcome.ok);
		}
		const nextStep = params.continueAfterStart
			? "Continue with specific non-polling work now; the exit notification will arrive on its own."
			: "End your turn now: you are woken by the automatic process-end notification. Do not call babysit_check just to see whether it is still running.";
		return text(
			`Process started (id: ${id}). ${NOTIFY_MARKER}\nDescription: ${oneLine(description, 200)}\nLog: ${this.logCommand(meta)}\n${nextStep}\n` +
				`Inspect: babysit_check { description: "Inspect session output", id: "${id}" } (screen: true for TUIs) · ` +
				`Wait: babysit_wait { description: "Wait for completion", id: "${id}" } · Kill: babysit_kill { description: "Stop this session", id: "${id}" }`,
		);
	}

	/** The `claude` arguments of an agent session. */
	agentArgs(opts: { model?: string; tools?: string[]; host?: string }): string[] {
		const args = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--replay-user-messages"];
		args.push("--permission-mode", process.env.BABYSIT_CLAUDE_PERMISSION_MODE || "bypassPermissions");
		if (opts.model) args.push("--model", opts.model);
		if (opts.tools && opts.tools.length > 0) args.push("--tools", opts.tools.join(","));
		const root = pluginRoot();
		// A development plugin (--plugin-dir) is handed to local agents the same way.
		if (!opts.host && !pluginInstalled(root) && fs.existsSync(path.join(root, ".claude-plugin", "plugin.json"))) args.push("--plugin-dir", root);
		args.push("--append-system-prompt", agentGuidance(!opts.tools || opts.tools.some((tool) => /babysit_run/.test(tool))));
		return args;
	}

	private async runAgent(params: Record<string, any>, description: string, timeout: string, host: string | undefined, hasBudget: boolean, signal?: AbortSignal): Promise<ToolResult> {
		const requestedReap = params.reapAfter?.trim() ?? DEFAULT_REAP_AFTER;
		if (params.reapAfter !== undefined && !["off", "none"].includes(requestedReap.toLowerCase()) && parseDurationMs(requestedReap) === null) {
			return text("Invalid reapAfter: use a duration such as 30s or 5m, or none/off/0 to disable.", true);
		}
		const reapAfter = reapGraceMs(requestedReap) === null ? "none" : requestedReap;
		const budget: SubagentBudget | undefined = hasBudget
			? { maxCost: params.maxCost, maxTurns: params.maxTurns, maxToolCalls: params.maxToolCalls, maxUsageTokens: params.maxUsageTokens }
			: undefined;
		const id = this.uniqueId(params.name);
		const babysitId = this.newBabysitId(id);
		const timeoutMs = parseDurationMs(timeout) ?? undefined;
		const deadlineAt = timeoutMs === undefined ? undefined : Date.now() + timeoutMs;
		const tools: string[] | undefined = Array.isArray(params.tools) ? params.tools.map(String) : undefined;
		const args = ["run", "-d", "--no-tty", "--json", "--id", babysitId];
		if (params.noParent === true) args.push("--no-parent");
		const cwd = params.cwd ?? (host ? undefined : this.cwd);
		if (cwd !== undefined) args.push("--cwd", String(cwd));
		for (const [name, value] of Object.entries(limitsEnv({ budget, timeoutMs, reapAfter }))) args.push("--env", `${name}=${value}`);
		// Tests only: the budget grace override reaches the agent.
		if (process.env[TEST_GRACE_ENV]) args.push("--env", `${TEST_GRACE_ENV}=${process.env[TEST_GRACE_ENV]}`);
		if (timeout !== "none") args.push("--timeout", timeout);
		if (params.idleTimeout && params.idleTimeout !== "none") args.push("--idle-timeout", String(params.idleTimeout));
		const claudeBin = host ? "claude" : process.env.BABYSIT_CLAUDE_AGENT_BIN || "claude";
		args.push("--", claudeBin, ...this.agentArgs({ model: params.model, tools, host }));
		const meta: Meta = {
			id,
			babysitId,
			...(host ? { host } : {}),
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
			promptOffset: 0,
		};
		writeMeta(this.stateDir, meta);
		const launched = await this.launch(host, babysitId, args);
		if (launched.error) {
			fs.rmSync(path.join(this.stateDir, "sessions", `${id}.json`), { force: true });
			const hint = host ? `\nA remote agent needs \`claude\` installed and logged in on ${host}, and the plugin there (\`babysit plugin install claude\`).` : "";
			return text(`Failed to start the agent: ${launched.error}${hint}`, true);
		}
		void bs(["title", "-s", babysitId, "--", description], { host, timeoutMs: 10_000 });
		const sender = senderLine(await this.senderIdentity());
		const note = timeNote(deadlineAt, timeoutMs, Date.now());
		const sent = await this.writeMessage(meta, `${sender}\n\n${params.task}${note ? `\n\n${note}` : ""}`);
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
		if (model) updateMeta(this.stateDir, id, (current) => ({ ...current, model }));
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
			...(hasBudget ? ["its budget"] : []),
		].join(", ");
		return text(
			`Agent started (id: ${id})${host ? ` on ${host}` : ""}${model ? ` [model: ${model}]` : ""}${params.noParent ? ", without a parent" : ""}.\n` +
				`Description: ${oneLine(description, 200)}\n` +
				`It works on its own and is bounded by ${bounds}; it is not stopped when you end. You are told when it settles (end your turn if you have nothing else to do); reading its answer is optional.\n` +
				`Progress: babysit_check { description: "Inspect agent progress", id: "${id}" } (only when inspection is needed)\n` +
				`Answer:   babysit_wait { description: "Read the agent's answer", id: "${id}" } · Message: babysit_send { description: "Message the agent", id: "${id}", text }`,
		);
	}

	/** Write one stream-json user line to an agent; the offset is the log end before it. */
	async writeMessage(meta: Meta, message: string): Promise<{ offset: number } | { error: string }> {
		const line = JSON.stringify({ type: "user", message: { role: "user", content: [{ type: "text", text: message }] } });
		const r = await bs(["send", "-s", meta.babysitId, "--json", "--", line], { host: meta.host, timeoutMs: 30_000 });
		if (r.code !== 0) return { error: (r.stderr || r.stdout).trim() || `babysit send exited ${r.code}` };
		try {
			const offset = (JSON.parse(r.stdout) as { offset?: number }).offset;
			return { offset: typeof offset === "number" ? offset : 0 };
		} catch {
			return { offset: 0 };
		}
	}

	/**
	 * The agent accepted its first task: its init and the replayed message are
	 * in its log, with the babysit plugin loaded. A session that ends first, or
	 * an agent without the plugin (it could not enforce its limits), fails.
	 */
	private async startupCheck(meta: Meta, signal?: AbortSignal): Promise<{ error?: string; model?: string }> {
		const deadline = Date.now() + STARTUP_WAIT_MS;
		while (Date.now() < deadline) {
			let log: AgentLog;
			try {
				log = await this.agentLog(meta, signal);
			} catch (error) {
				return { error: (error as Error).message };
			}
			if (log.initSeen) {
				const loaded = Object.keys(log.mcpServers).some((name) => /babysit/.test(name)) || log.plugins.some((name) => /babysit/.test(name));
				if (!loaded) {
					return { error: `the agent's Claude Code${meta.host ? ` on ${meta.host}` : ""} has no babysit plugin, so it cannot enforce its limits; run \`babysit plugin install claude\`${meta.host ? " there" : ""}.` };
				}
				if (log.lastMessageOffset !== undefined || log.results.length > 0) return { model: log.model };
			}
			const st = await this.status(meta, signal);
			if (st.session && effectiveState(st.session) !== "running") {
				const output = log.otherLines.slice(-8).join("\n") || log.lastText || "(no output)";
				return { error: `the agent session ended (${effectiveState(st.session)}${st.session.exit_code != null ? `, exit ${st.session.exit_code}` : ""}) before taking its task:\n${clip(output, 2_000)}${meta.host ? `\nA remote agent needs \`claude\` installed and logged in on ${meta.host}.` : ""}` };
			}
			if (await sleepUnlessAborted(POLL_MS, signal)) return { error: "cancelled" };
		}
		return {};
	}

	// -------------------------------------------------------------------------
	// waiting
	// -------------------------------------------------------------------------

	private async processOutput(meta: Meta, selection?: { pattern?: string; lines?: number; maxBytes?: number }): Promise<string> {
		const lines = Math.min(Math.max(1, selection?.lines ?? 30), 200);
		const args = ["log", "-s", meta.babysitId, "--tail", String(lines)];
		if (selection?.pattern) args.push("--grep", selection.pattern);
		const r = await bs(args, { host: meta.host, timeoutMs: 30_000, maxStdoutBytes: 200_000 });
		if (r.code !== 0) return `\n(output unavailable: ${(r.stderr || r.stdout).trim()})`;
		const body = clip(r.stdout.trimEnd(), selection?.maxBytes ?? INLINE_MAX_BYTES);
		return body ? `\n--- ${selection?.pattern ? `latest matches /${selection.pattern}/` : "output (tail)"} ---\n${body}` : "\n(no output)";
	}

	/** Mark a process's end as reported; true for the one reporter. */
	claimProcessEnd(meta: Meta): boolean {
		const claimed = claimOnce(this.stateDir, `exit-${meta.id}`);
		updateMeta(this.stateDir, meta.id, (current) => ({ ...current, notified: true }));
		return claimed;
	}

	processEndText(meta: Meta, session: BsSession, output: string): { ok: boolean; text: string } {
		const state = effectiveState(session);
		const ok = state === "exited" && session.exit_code === 0;
		const started = Date.parse(session.started_at ?? "");
		const ended = Date.parse(session.last_change ?? "");
		const runtime = Number.isFinite(started) && Number.isFinite(ended) ? ` after ${fmtDuration(ended - started)}` : "";
		const what = meta.description ? ` (${oneLine(meta.description, 80)})` : "";
		const how = state === "dead"
			? "worker-dead: the babysit supervisor disappeared without an exit status"
			: state === "killed"
				? "was killed"
				: ok
					? "completed successfully"
					: `exited with code ${session.exit_code ?? "?"}${session.note ? ` (${session.note})` : ""}`;
		return { ok, text: `Process ${meta.id}${what} ${how}${runtime}.\nLog: ${this.logCommand(meta)}${output}` };
	}

	async waitProcess(meta: Meta, limitMs: number | null, signal?: AbortSignal, expect?: string, selection?: { pattern?: string; lines?: number; maxBytes?: number }): Promise<WaitOutcome> {
		if (expect) {
			const r = await bs(["expect", "-s", meta.babysitId, "--timeout", limitMs === null ? "0" : `${Math.max(1, limitMs)}ms`, "--json", "--", expect], { host: meta.host, signal });
			if (signal?.aborted) return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
			if (r.code === 0) return { id: meta.id, kind: "matched", ok: true, text: `Process ${meta.id}: /${expect}/ appeared.\nLog: ${this.logCommand(meta)}${await this.processOutput(meta, { lines: 10 })}` };
			if (r.code === 124) return { id: meta.id, kind: "timeout", ok: false, text: `Process ${meta.id}: /${expect}/ did not appear within the timeout; it keeps running.` };
		}
		const deadline = limitMs === null ? Number.POSITIVE_INFINITY : Date.now() + limitMs;
		for (;;) {
			const st = await this.status(meta, signal);
			if (signal?.aborted) return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
			if (st.session && effectiveState(st.session) !== "running") {
				this.claimProcessEnd(meta);
				const end = this.processEndText(meta, st.session, await this.processOutput(meta, selection));
				return { id: meta.id, kind: "exited", ok: end.ok, text: `${end.text}${expect ? `\n(/${expect}/ did not appear before it ended.)` : ""}` };
			}
			if (Date.now() >= deadline) {
				return { id: meta.id, kind: "timeout", ok: false, text: `Process ${meta.id} is still running${st.error ? ` (status unknown: ${st.error})` : ""}.\nLog: ${this.logCommand(meta)}` };
			}
			if (await sleepUnlessAborted(Math.min(POLL_MS * 2, Math.max(50, deadline - Date.now())), signal)) {
				return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
			}
		}
	}

	/** Collect `task` for `meta` once: charge usage, clear the debt. */
	private collect(meta: Meta, log: AgentLog, task: TaskEnd): UsageTotals {
		claimOnce(this.stateDir, `settle-${meta.id}-${task.end}`);
		const charged = this.chargeUsage(meta, log);
		updateMeta(this.stateDir, meta.id, (current) => (current.promptOffset === meta.promptOffset ? { ...current, owed: false } : current));
		return charged;
	}

	async waitTask(meta: Meta, limitMs: number | null, signal?: AbortSignal): Promise<WaitOutcome> {
		const deadline = limitMs === null ? Number.POSITIVE_INFINITY : Date.now() + limitMs;
		const offset = meta.promptOffset ?? 0;
		for (;;) {
			let log: AgentLog;
			try {
				log = await this.agentLog(meta, signal);
			} catch (error) {
				if (signal?.aborted) return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
				return { id: meta.id, kind: "timeout", ok: false, text: `Cannot read ${meta.id}'s log: ${(error as Error).message}` };
			}
			const task = log.settledAfter(offset);
			if (task) {
				const charged = this.collect(meta, log, task);
				return { id: meta.id, kind: "done", ok: task.ok, text: this.answerText(meta, task, charged) };
			}
			const st = await this.status(meta, signal);
			if (signal?.aborted) return { id: meta.id, kind: "interrupted", ok: false, text: "cancelled" };
			if (st.session && effectiveState(st.session) !== "running") {
				const again = (await this.agentLog(meta)).settledAfter(offset);
				if (again) {
					const charged = this.collect(meta, log, again);
					return { id: meta.id, kind: "done", ok: again.ok, text: this.answerText(meta, again, charged) };
				}
				this.chargeUsage(meta, log);
				updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
				claimOnce(this.stateDir, `ended-${meta.id}`);
				const diag = log.lastText.trim() || log.otherLines.slice(-8).join("\n") || "(no output; inspect the full log)";
				return {
					id: meta.id,
					kind: "exited",
					ok: false,
					text: `Agent ${meta.id} ended (${effectiveState(st.session)}${st.session.exit_code != null ? `, exit ${st.session.exit_code}` : ""}) before answering.\n${clip(diag, ANSWER_MAX_BYTES)}\nLog: ${this.logCommand(meta)}`,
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

	async waitLatest(meta: Meta, limitMs: number | null, signal?: AbortSignal): Promise<WaitOutcome> {
		if (meta.owed) return this.waitTask(meta, limitMs, signal);
		const log = await this.agentLog(meta, signal);
		const latest = log.latestSettled();
		if (latest && !log.busy && !log.parked) {
			return { id: meta.id, kind: "done", ok: latest.ok, text: `--- latest answer (${this.latestLabel(latest)}) ---\n${this.answerText(meta, latest)}` };
		}
		const outcome = await this.waitTask({ ...meta, promptOffset: latest?.end ?? 0 }, limitMs, signal);
		if (outcome.kind !== "done") return outcome;
		const settled = (await this.agentLog(meta)).latestSettled();
		return settled ? { ...outcome, text: `--- latest answer (${this.latestLabel(settled)}) ---\n${outcome.text}` } : outcome;
	}

	// -------------------------------------------------------------------------
	// babysit_check
	// -------------------------------------------------------------------------

	async check(params: Record<string, any>, signal?: AbortSignal): Promise<ToolResult> {
		const maxBytes = params.maxBytes ?? TAIL_MAX_BYTES;
		if (params.scope === "agents" || params.scope === "hosts") {
			if (params.id !== undefined || params.host !== undefined) return text(`\`scope: "${params.scope}"\` lists every host; it takes no \`id\` or \`host\`.`, true);
			return params.scope === "agents" ? this.listAgents(maxBytes, signal) : this.listHosts(maxBytes, signal);
		}
		if (!params.id && params.host !== undefined) return text("`host` addresses one session: pass `id` with it.", true);
		if (!params.id) return this.listTracked(params, maxBytes, signal);
		const resolved = await this.resolve(String(params.id), params.host);
		if ("error" in resolved) return text(resolved.error, true);
		const meta = resolved;
		const st = await this.status(meta, signal);
		if (!st.session) return text(`Status unknown for ${meta.id}: ${st.error}`, true);
		const state = effectiveState(st.session);
		const lines = Math.min(Math.max(1, Math.floor(params.lines ?? 30)), 200);
		const header = `[${meta.kind}${meta.host ? ` host=${meta.host}` : ""}${meta.reference ? " reference" : ""}] state=${state}${st.session.exit_code != null ? ` exit_code=${st.session.exit_code}` : ""}${st.session.note ? ` ⚑ ${st.session.note}` : ""}` +
			(meta.description ? `\ndescription: ${oneLine(meta.description, 200)}` : "") +
			`\nlog: ${this.logCommand(meta)}`;
		if (params.pattern !== undefined) {
			if (params.screen) return text("`pattern` and `screen` are mutually exclusive.", true);
			if (!params.pattern) return text("`pattern` must not be empty.", true);
			const r = await bs(["log", "-s", meta.babysitId, "--grep", String(params.pattern), "--tail", String(lines)], { host: meta.host, signal, maxStdoutBytes: 200_000 });
			if (r.code !== 0) return text((r.stderr || r.stdout).trim() || "log search failed", true);
			const body = r.stdout.trim() ? `--- latest matches /${params.pattern}/ ---\n${r.stdout.trimEnd()}` : `(no output matching /${params.pattern}/)`;
			return text(clip(`${header}\n${body}`, maxBytes));
		}
		if (meta.kind === "process") {
			if (params.screen) {
				const r = await bs(["screenshot", "-s", meta.babysitId, "--trim"], { host: meta.host, signal });
				if (r.code !== 0) return text((r.stderr || r.stdout).trim() || "Screenshot unavailable", true);
				return text(clip(`${header}\n--- screen ---\n${r.stdout.trimEnd() || "(blank screen)"}`, maxBytes));
			}
			const r = await bs(["log", "-s", meta.babysitId, "--tail", String(lines)], { host: meta.host, signal, maxStdoutBytes: 200_000 });
			if (r.code !== 0) return text((r.stderr || r.stdout).trim() || "Log unavailable", true);
			return text(clip(`${header}\n${r.stdout.trim() ? `--- recent output ---\n${r.stdout.trimEnd()}` : "(no output yet)"}`, maxBytes));
		}
		const log = await this.agentLog(meta, signal);
		const windowStart = meta.reference && !meta.owed ? log.offset : (meta.promptOffset ?? 0);
		const calls = log.toolCallsSince(windowStart);
		const nTools = Math.min(Math.max(1, params.tools ?? 8), 50);
		const settled = log.settledAfter(windowStart);
		const activity = state !== "running" ? "" : log.busy ? " · working" : log.parked ? " · waiting-on-background-process" : " · idle (follow-up via babysit_send, or babysit_kill)";
		const usage = log.cumulativeUsage();
		const parts = [
			header.replace(`state=${state}`, `state=${state}${activity}`) + `\nmodel=${log.model ?? meta.model ?? "?"} tools=${calls.length} usage=${formatUsage(usage)}`,
		];
		if (calls.length > 0) {
			const shown = calls.slice(-nTools);
			parts.push(`--- recent tool calls${calls.length > shown.length ? ` (+${calls.length - shown.length} earlier)` : ""} ---\n${shown.map((call) => `  ${call.summary}`).join("\n")}`);
		}
		if (meta.owed && !settled) parts.push(log.lastText.trim() && log.busy ? `--- latest text ---\n${clip(log.lastText.trim(), 4_000)}` : "(working… no answer yet)");
		const latest = log.latestSettled();
		parts.push(latest ? `--- latest answer (${this.latestLabel(latest)}) ---\n${this.answerText(meta, latest)}` : "(no settled task in its log yet)");
		return text(clip(parts.join("\n"), maxBytes));
	}

	private async listTracked(params: Record<string, any>, maxBytes: number, signal?: AbortSignal): Promise<ToolResult> {
		const metas = allMeta(this.stateDir);
		const usage = usageTotals(this.stateDir);
		const usageLine = usage.cost > 0 || usage.input > 0 ? `\nUsage of agents charged to this session: ${formatUsage(usage)}` : "";
		if (metas.length === 0) return text(`No babysit sessions.${usageLine}`);
		const hosts = [...new Set(metas.map((meta) => meta.host ?? LOCAL_HOST))];
		const rows = new Map<string, BsSession>();
		const errors = new Map<string, string>();
		await Promise.all(hosts.map(async (host) => {
			const listed = await listSessions(host, signal);
			if (listed.error) errors.set(host, listed.error);
			for (const session of listed.sessions) rows.set(`${host}\n${session.id}`, session);
		}));
		const stateFilter = params.state ?? "running";
		const kindFilter = params.kind ?? "all";
		const lines: string[] = [];
		let hidden = 0;
		for (const meta of metas) {
			const host = meta.host ?? LOCAL_HOST;
			const row = rows.get(`${host}\n${meta.babysitId}`);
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
		const suffix = hidden > 0 ? `\n… ${hidden} session(s) hidden; use state: "all" or kind: "all" to widen the list.` : "";
		if (lines.length === 0) return text(`No ${stateFilter} babysit sessions.${suffix}${usageLine}`);
		return text(clip(lines.join("\n") + suffix + usageLine, maxBytes));
	}

	private async listAgents(maxBytes: number, signal?: AbortSignal): Promise<ToolResult> {
		const r = await bs(["list", "--json", "--all-hosts", "--recent", "1m", "--cmd-max", "300"], { signal, timeoutMs: 60_000, maxStdoutBytes: 50_000_000 });
		let rows: BsSession[] = [];
		try {
			rows = JSON.parse(r.stdout) as BsSession[];
		} catch {
			return text(`Cannot list agent sessions: ${(r.stderr || r.stdout).trim().slice(0, 500)}`, true);
		}
		const agents = rows.filter((row) => effectiveState(row) === "running" && (isClaudeAgentCommand(row.cmd) || isPiAgentCommand(row.cmd)));
		if (agents.length === 0) return text("No running agent sessions on any host.");
		const lines = agents.map((row) => {
			const kind = isClaudeAgentCommand(row.cmd) ? "claude" : "pi (read-only here)";
			return `${row.host ?? "local"}  ${row.id}  [${kind}] ${row.activity ?? "running"}${row.parent ? ` parent=${row.parent}` : ""}${row.title ? `  — ${oneLine(row.title, 80)}` : ""}`;
		});
		const offline = (r.stderr.match(/offline/g) ?? []).length;
		return text(clip(`${lines.join("\n")}${offline ? `\n(${offline} host(s) offline)` : ""}\nAddress one with babysit_check / babysit_send / babysit_wait { id: <babysit id>, host }.`, maxBytes));
	}

	private async listHosts(maxBytes: number, signal?: AbortSignal): Promise<ToolResult> {
		const r = await bs(["hosts", "--json", "--usage", "--include-self"], { signal, timeoutMs: 60_000 });
		let rows: Record<string, any>[];
		try {
			rows = JSON.parse(r.stdout);
		} catch {
			return text(`Cannot list hosts: ${(r.stderr || r.stdout).trim().slice(0, 500)}`, true);
		}
		const gib = (bytes: unknown) => (typeof bytes === "number" ? `${(bytes / 2 ** 30).toFixed(1)}G` : "?");
		const lines = rows.map((row) => {
			const usage = row.usage ?? {};
			const parts: string[] = [];
			if (usage.cpus || usage.cpu_count) parts.push(`cpus ${usage.cpus ?? usage.cpu_count}`);
			if (usage.load1 !== undefined || usage.load !== undefined) parts.push(`load ${usage.load1 ?? usage.load}`);
			if (usage.memory_available !== undefined || usage.mem_available !== undefined) parts.push(`mem free ${gib(usage.memory_available ?? usage.mem_available)}`);
			if (usage.disk_available !== undefined) parts.push(`disk free ${gib(usage.disk_available)}`);
			const status = row.self ? "this machine" : row.reachable ? "online" : "offline";
			return `${row.host}${row.label ? ` (${row.label})` : ""} [${status}]${row.description ? ` — ${row.description}` : ""}${parts.length ? `\n    ${parts.join(", ")}` : row.usage ? `\n    ${oneLine(JSON.stringify(row.usage), 300)}` : ""}`;
		});
		return text(clip(lines.join("\n"), maxBytes));
	}

	// -------------------------------------------------------------------------
	// babysit_send
	// -------------------------------------------------------------------------

	async send(params: Record<string, any>, signal?: AbortSignal): Promise<ToolResult> {
		const resolved = await this.resolve(String(params.id), params.host);
		if ("error" in resolved) return text(resolved.error, true);
		const meta = resolved;
		const st = await this.status(meta, signal);
		if (!st.session || effectiveState(st.session) !== "running") return text(`Session ${meta.id} is not running (${st.session ? effectiveState(st.session) : st.error}).`, true);
		if (meta.kind === "process") {
			if (!params.text && !params.keys?.length) return text("Provide `text` or `keys`.", true);
			if (params.keys?.length) {
				const r = await bs(["key", "-s", meta.babysitId, "--", ...params.keys.map(String)], { host: meta.host });
				if (r.code !== 0) return text(r.stderr || "key send failed", true);
			}
			if (params.text != null) {
				const args = ["send", "-s", meta.babysitId];
				if (params.noNewline) args.push("--no-newline");
				args.push("--", String(params.text));
				const r = await bs(args, { host: meta.host });
				if (r.code !== 0) return text(r.stderr || "send failed", true);
			}
			return text(`Sent to ${meta.id}. Read the reaction with babysit_check { description: "Inspect the response to input", id: "${meta.id}"${params.keys?.length ? ", screen: true" : ""} } — don't expect the echo of your own input.`);
		}
		if (params.keys?.length) {
			if (params.text || !params.keys.every((key: string) => key === "Esc" || key === "C-c")) {
				return text('For an agent, `keys` takes only ["Esc"] (interrupt its running turn), without `text`.', true);
			}
			const r = await this.interrupt(meta);
			return r.error ? text(`Interrupt failed: ${r.error}`, true) : text(`Interrupt sent to ${meta.id}: its running turn ends (the task is not finished; a message resumes it).`);
		}
		if (!params.text) return text("Provide `text` (steering or follow-up task).", true);
		const log = await this.agentLog(meta, signal);
		const resolvedMode = resolveSendMode(params.mode ?? "auto", log.busy, log.parked);
		if ("error" in resolvedMode) {
			return text(
				resolvedMode.error === "busy"
					? `Agent ${meta.id} is working on a task; use mode "steer" or wait for the current task to settle before starting another task.`
					: `Agent ${meta.id} has not settled its current task (it waits for a background process); wait for completion before starting another task.`,
				true,
			);
		}
		const mode = resolvedMode.mode;
		const sender = senderLine(await this.senderIdentity());
		const note = mode === "task" && !meta.reference ? timeNote(meta.deadlineAt, meta.timeoutMs, Date.now()) : null;
		const sent = await this.writeMessage(meta, `${sender}\n\n${params.text}${note ? `\n\n${note}` : ""}`);
		if ("error" in sent) return text(sent.error, true);
		const previousSettled = log.latestSettled();
		const ownTaskDone = !meta.owed || (previousSettled !== undefined && previousSettled.end > (meta.promptOffset ?? 0));
		if (mode === "task" || meta.reference || ownTaskDone) {
			updateMeta(this.stateDir, meta.id, (current) => ({ ...current, task: String(params.text), promptOffset: sent.offset, owed: true }));
		}
		return text(
			meta.reference
				? `Message ${mode === "steer" ? "sent as steering (the agent is busy)" : "sent"} to ${meta.id} — you are told when it settles; read its answer with babysit_wait if you need it.`
				: mode === "steer"
					? `Steering sent to ${meta.id} (it joins the running task).`
					: `New task started on ${meta.id} — you are told when it settles; read its answer with babysit_wait if you need it.`,
		);
	}

	/** Interrupt an agent's running turn (the stream-json control request). */
	async interrupt(meta: Meta): Promise<{ error?: string }> {
		const line = JSON.stringify({ type: "control_request", request_id: `interrupt-${Date.now()}`, request: { subtype: "interrupt" } });
		const r = await bs(["send", "-s", meta.babysitId, "--", line], { host: meta.host });
		return r.code === 0 ? {} : { error: (r.stderr || r.stdout).trim() };
	}

	// -------------------------------------------------------------------------
	// babysit_wait
	// -------------------------------------------------------------------------

	async wait(params: Record<string, any>, signal?: AbortSignal): Promise<ToolResult> {
		const requested: string[] = params.ids?.length ? params.ids.map(String) : params.id ? [String(params.id)] : [];
		if (requested.length === 0) return text("Provide `id` or a non-empty `ids` array.", true);
		if (requested.length > MAX_MULTI_WAIT) return text(`Multi-wait supports at most ${MAX_MULTI_WAIT} sessions.`, true);
		if (new Set(requested).size !== requested.length) return text("Multi-wait session ids must be unique.", true);
		let limitMs: number | null = null;
		if (params.timeout !== undefined && String(params.timeout).trim().toLowerCase() !== "none") {
			limitMs = parseDurationMs(String(params.timeout));
			if (limitMs === null) return text('Invalid timeout: use a duration such as "5m", "0s", or "none".', true);
		}
		const metas: Meta[] = [];
		for (const id of requested) {
			const resolved = await this.resolve(id, params.host);
			if ("error" in resolved) return text(resolved.error, true);
			metas.push(resolved);
		}
		if (params.expect && metas.some((meta) => meta.kind !== "process")) return text("`expect` applies to processes only.", true);
		if (params.latest && metas.some((meta) => meta.kind !== "subagent")) return text("`latest` applies to agents only.", true);
		const waitOne = (meta: Meta, s?: AbortSignal) =>
			meta.kind === "subagent"
				? params.latest
					? this.waitLatest(meta, limitMs, s)
					: this.waitTask(meta, limitMs, s)
				: this.waitProcess(meta, limitMs, s, params.expect);
		const cap = params.maxBytes ?? INLINE_MAX_BYTES;
		if (metas.length === 1) {
			const outcome = await waitOne(metas[0], signal);
			if (outcome.kind === "interrupted") return text(`The wait for ${metas[0].id} was cancelled; it keeps running.`);
			return text(outcome.text, !outcome.ok);
		}
		if ((params.mode ?? "all") === "all") {
			const outcomes = await Promise.all(metas.map((meta) => waitOne(meta, signal)));
			const body = outcomes.map((outcome) => `── ${outcome.id} [${outcome.kind}] ──\n${outcome.text}`).join("\n\n");
			return text(clip(body, cap), !outcomes.every((outcome) => outcome.ok));
		}
		const controller = new AbortController();
		const onAbort = () => controller.abort();
		signal?.addEventListener("abort", onAbort, { once: true });
		try {
			const waits = metas.map((meta) => waitOne(meta, controller.signal));
			const first = await Promise.race(waits);
			controller.abort();
			const outcomes = await Promise.all(waits);
			const also = outcomes.filter((outcome) => outcome.id !== first.id && (outcome.kind === "done" || outcome.kind === "exited"));
			const others = outcomes.filter((outcome) => outcome.id !== first.id && !also.includes(outcome)).map((outcome) => outcome.id);
			return text(
				clip(
					`First to finish: ${first.id} [${first.kind}]${also.length ? ` — also finished: ${also.map((o) => o.id).join(", ")}` : ""}${others.length ? ` — still waiting-able: ${others.join(", ")}` : ""}\n\n${first.text}` +
						also.map((outcome) => `\n\n── ${outcome.id} [${outcome.kind}] ──\n${outcome.text}`).join(""),
					cap,
				),
				![first, ...also].every((outcome) => outcome.ok),
			);
		} finally {
			signal?.removeEventListener("abort", onAbort);
		}
	}

	// -------------------------------------------------------------------------
	// babysit_kill
	// -------------------------------------------------------------------------

	async kill(params: Record<string, any>, signal?: AbortSignal): Promise<ToolResult> {
		const id = String(params.id ?? "");
		if (id === SELF_ID || (this.ownSessionId !== undefined && id === this.ownSessionId && (params.host === undefined || params.host === LOCAL_HOST))) {
			writeAtomic(path.join(this.stateDir, "shutdown-request"), String(Date.now()));
			return text(`Ending ${this.ownSessionId ? `babysit session ${this.ownSessionId}` : "this Claude Code session"} once this reply is delivered.`);
		}
		const resolved = await this.resolve(id, params.host);
		if ("error" in resolved) return text(resolved.error, true);
		const meta = resolved;
		updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: true }));
		const r = await bs(["kill", "-s", meta.babysitId, "--json"], { host: meta.host, signal });
		let status: BsSession | undefined;
		for (let i = 0; i < 20; i++) {
			status = (await this.status(meta)).session;
			if (status && effectiveState(status) !== "running") break;
			await sleepUnlessAborted(200);
		}
		if (!status || effectiveState(status) === "running") {
			updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: false }));
			return text(`Kill of ${meta.id} could not be confirmed: ${(r.stderr || r.stdout).trim() || "still running"}`, true);
		}
		if (meta.kind === "process") this.claimProcessEnd(meta);
		else {
			claimOnce(this.stateDir, `ended-${meta.id}`);
			const log = await this.agentLog(meta).catch(() => undefined);
			if (log) this.chargeUsage(meta, log);
			updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
		}
		const state = effectiveState(status);
		return text(
			state === "dead"
				? `${meta.id} has no live babysit worker (dead); nothing left to kill. It will not send a completion notification.`
				: `Killed ${meta.id} (confirmed ${state}).`,
		);
	}

	// -------------------------------------------------------------------------
	// notifications (the poller)
	// -------------------------------------------------------------------------

	/**
	 * One poll: queue a notification for each process that ended and each
	 * agent whose owed task settled (or that ended), each once. Processes of a
	 * notification group are reported together once every member stopped.
	 */
	async poll(): Promise<number> {
		const metas = allMeta(this.stateDir).filter((meta) =>
			meta.kind === "process" ? !meta.notified && !meta.suppressed && !meta.waitingInline : meta.owed === true,
		);
		if (metas.length === 0) return 0;
		const hosts = [...new Set(metas.map((meta) => meta.host ?? LOCAL_HOST))];
		const rows = new Map<string, BsSession>();
		const failed = new Set<string>();
		await Promise.all(hosts.map(async (host) => {
			const listed = await listSessions(host);
			if (listed.error) failed.add(host);
			for (const session of listed.sessions) rows.set(`${host}\n${session.id}`, session);
		}));
		let queued = 0;
		const ended = new Map<string, { meta: Meta; session: BsSession }>();
		for (const meta of metas) {
			const host = meta.host ?? LOCAL_HOST;
			if (failed.has(host)) continue;
			const session = rows.get(`${host}\n${meta.babysitId}`) ?? { id: meta.babysitId, state: "dead", note: "not in the babysit registry" };
			const state = effectiveState(session);
			if (meta.kind === "process") {
				if (state !== "running") ended.set(meta.id, { meta, session });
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
							content: `An agent you started or messaged has settled:\n- ${meta.id}${meta.description ? ` (${oneLine(meta.description, 80)})` : ""}: ${summary}${charged.cost > 0 ? `\n  [usage charged: ${formatUsage(charged)}]` : ""}\nRead its answer with babysit_wait { description, id: "${meta.id}" } if you need it.`,
						});
						queued++;
					}
					updateMeta(this.stateDir, meta.id, (current) => (current.promptOffset === meta.promptOffset ? { ...current, owed: false } : current));
				} else if (state !== "running") {
					if (claimOnce(this.stateDir, `ended-${meta.id}`)) {
						this.chargeUsage(meta, log);
						queueNotification(this.stateDir, {
							kind: "subagent",
							createdAt: Date.now(),
							content: `Agent ${meta.id}${meta.description ? ` (${oneLine(meta.description, 80)})` : ""} ended (${state}${session.exit_code != null ? `, exit ${session.exit_code}` : ""}) before answering. Inspect it with babysit_check { description, id: "${meta.id}" }.`,
						});
						queued++;
					}
					updateMeta(this.stateDir, meta.id, (current) => ({ ...current, owed: false }));
				}
			} catch {
				/* retried next poll */
			}
		}
		// Processes, grouped.
		const pendingGroups = new Set(
			allMeta(this.stateDir)
				.filter((meta) => meta.kind === "process" && meta.notificationGroup && !meta.notified && !ended.has(meta.id))
				.filter((meta) => {
					const row = rows.get(`${meta.host ?? LOCAL_HOST}\n${meta.babysitId}`);
					return !row || effectiveState(row) === "running";
				})
				.map((meta) => meta.notificationGroup as string),
		);
		const texts: string[] = [];
		for (const { meta, session } of ended.values()) {
			if (meta.notificationGroup && pendingGroups.has(meta.notificationGroup)) continue;
			if (!this.claimProcessEnd(meta)) continue;
			const output = await this.processOutput(meta, { lines: 15, maxBytes: 1_500 });
			texts.push(this.processEndText(meta, session, output).text);
		}
		if (texts.length > 0) {
			queueNotification(this.stateDir, { kind: "process", createdAt: Date.now(), content: clip(texts.join("\n\n"), 12_000) });
			queued++;
		}
		return queued;
	}

	// -------------------------------------------------------------------------
	// quit cleanup
	// -------------------------------------------------------------------------

	/**
	 * pi-babysit's quit rule: processes this session started with no timeout
	 * (they would never end on their own) are terminated, with the sessions
	 * their commands started. Agents are not: they are bounded by their own
	 * limits.
	 */
	async quitCleanup(): Promise<string[]> {
		const targets = allMeta(this.stateDir).filter((meta) => meta.kind === "process" && !meta.reference && meta.timeoutMs === undefined);
		const killed: string[] = [];
		await Promise.all(
			[...new Set(targets.map((meta) => meta.host ?? LOCAL_HOST))].map(async (host) => {
				const listed = await listSessions(host);
				const own = targets.filter((meta) => (meta.host ?? LOCAL_HOST) === host);
				const running = new Set(listed.sessions.filter((row) => effectiveState(row) === "running").map((row) => row.id));
				const ids = new Set(own.filter((meta) => running.has(meta.babysitId)).map((meta) => meta.babysitId));
				// Sessions started by their commands (babysit records them as children).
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
					const r = await bs(["kill", "-s", id, "--json"], { host, timeoutMs: 8_000 });
					if (r.code === 0) killed.push(id);
				}));
				for (const meta of own) updateMeta(this.stateDir, meta.id, (current) => ({ ...current, suppressed: true }));
			}),
		);
		return killed;
	}
}

export const AGENT_ENV_NAMES = Object.values(AGENT_ENV);
